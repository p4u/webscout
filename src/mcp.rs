//! The MCP server: webscout as a tool any AI client can call.
//!
//! Served by the `--api` process at `/mcp` over the Streamable HTTP transport,
//! answering every POST with a single JSON body. Server-initiated streams are
//! not offered (`GET` is 405), which the specification allows and which every
//! client handles; nothing here needs to push to a client.
//!
//! Three decisions shape the tools.
//!
//! **Searches are jobs, not calls.** A question takes fifteen seconds to two
//! minutes and a list can take half an hour, far past any client's tool
//! timeout. `start_search` returns a request id at once; the run lives in a
//! spawned task, independent of the connection that started it, and is read
//! back with `get_search_status` / `get_search_result`. The result call can
//! long-poll (`wait_seconds`), so a client that just wants the answer makes a
//! handful of calls instead of polling every second. This is the opposite of
//! the NDJSON endpoint, where a disconnect cancels the run: here disconnecting
//! is the normal way to use it, and `cancel_search` is the way to stop one.
//!
//! **A token is required, always.** One shared bearer token, from
//! `WEBSCOUT_MCP_TOKEN` (or `--mcp-token`). Unset means the endpoint refuses
//! every call with 503 — a missing guard is never an open door. The token is
//! compared in constant time and never logged.
//!
//! **Two levels of result.** `detail: "simple"` is the result text alone — the
//! answer prose, or the records table — for a client that only wants to read
//! it. `detail: "full"` is everything the web UI shows: sources with support
//! scores, notes, quarantined pages, per-actor tokens and cost, run stats, the
//! parsed mission and structured records. `format` returns one of the export
//! renderings (markdown, json, csv, jsonl) verbatim.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use crate::api::{
    AppState, FORMATS, OptionSpec, OptionType, ProgressEvent, RunOptions, UsageSnapshot, catalogue,
    llm_usage_json, new_run_id, now_rfc3339, render_all,
};
use crate::scout::Scout;
use crate::types::ScoutReport;

/// Protocol revisions this server speaks, newest first. The subset used here —
/// initialize, ping, tools/list, tools/call — is the same in all of them.
const PROTOCOL_VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// Searches remembered, running or finished. Oldest finished ones go first;
/// a running search is never evicted.
const MAX_JOBS: usize = 100;

/// Searches allowed to run at once across all MCP clients. Each one is a
/// research run with its own Jev, LLM and browser budget; a client that loops
/// on `start_search` must not be able to fan out without bound.
pub const DEFAULT_MAX_RUNNING: usize = 4;

/// Searches that may wait for a running slot. A CRM backfill of 500 rows
/// had to retry by hand when a full server refused (2026-12-12).
pub const MCP_QUEUE_MAX: usize = 1000;

/// Finished runs whose median duration sets `retry_after_seconds`.
const RECENT_DURATIONS: usize = 20;

/// Longest a single `get_search_result` call may block. Short on purpose: a
/// client checking every ten seconds or so is cheap for this server, and a
/// short call keeps well inside any client's tool timeout.
const MAX_WAIT_SECS: u64 = 15;

/// Default blocking time for `get_search_result`: a check about every ten
/// seconds while a search runs.
const DEFAULT_WAIT_SECS: u64 = 10;

/// How long `search` waits before handing back a request id. A quick
/// question can finish inside it; anything longer is picked up by
/// `get_search_result`, one short check at a time.
const SEARCH_WAIT_SECS: u64 = 10;

/// Items a list result returns when the caller sets no `limit` and the
/// request named no number. A 342-row harvest rendered whole was 52,789
/// characters — past Claude Code's tool-output limit, so the client spilled it
/// to a file (measured 2026-09-25). The export formats are never capped.
const DEFAULT_ROW_LIMIT: usize = 50;

/// Progress lines kept per search for `get_search_status`.
const RECENT_PROGRESS: usize = 12;

const INSTRUCTIONS: &str = "webscout searches the web, reads the pages it finds, and returns only \
facts it could verify against them: a direct answer with numbered sources for a question, or a \
table of items for a list request (\"Find 20 coworking spaces in Barcelona with a public email\"). \
To use it, call `search` with the request in plain language. It waits about 10 seconds; a \
quick question may be answered in that call. Otherwise the result has status \"running\" and a \
request_id: call `get_search_result` with it, and keep calling while the status is still \
\"running\" — each call waits about 10 seconds for the search, so call again straight away, \
without sleeping. Questions usually take 15 seconds to 2 minutes; lists can take many minutes. A search the \
server cannot start yet has status \"queued\": treat it as running and keep calling \
`get_search_result`. Never start the same search twice; an identical request while the first is \
queued or running returns that search, with `deduplicated` true. Use detail=\"full\" on \
get_search_result for sources, notes, cost and run statistics. An outcome of \"empty\" means \
nothing could be verified, not that the thing does not exist. `start_search` returns at once \
without waiting, for long searches you want to run in the background while doing other work. \
To ask a follow-up about a finished result (\"and since when?\", \"which of these are in \
Madrid?\"), call `search` with the new question and `follow_up_of` set to that result's \
request_id: the question is read in the context of the earlier ones and their sources are \
reused, so it is often answered without a new web search. Questions about research literature (a \
paper's result, the papers on a topic, whether a concept is known) are detected and answered from \
scholarly sources, each labelled where it applies (preprint, abstract only, retracted); set \
`academic` to \"on\" or \"off\" only to override the detection. For a program that reads fields \
by name, pass `fields` (\"official_website,general_contact_email\"): a finished answer then carries \
`answer_fields`, one entry per field with its value and status (found, estimated, not_found, \
unverified). Every finished result carries `cost_usd`. `urls` pins up to 10 pages to read instead \
of searching.";

// ------------------------------------------------------------------- state --

/// Searches waiting for a running slot, oldest first. Plain methods over
/// any item, so the queue rules are tested without a `Scout`.
#[derive(Debug)]
struct RunQueue<T> {
    items: VecDeque<(String, T)>,
}

impl<T> Default for RunQueue<T> {
    fn default() -> Self {
        Self {
            items: VecDeque::new(),
        }
    }
}

impl<T: Clone> RunQueue<T> {
    fn push(&mut self, id: &str, item: T) {
        self.items.push_back((id.to_string(), item));
    }

    /// 1-based place in the queue.
    fn position(&self, id: &str) -> Option<usize> {
        self.items.iter().position(|(i, _)| i == id).map(|p| p + 1)
    }

    fn remove(&mut self, id: &str) -> Option<T> {
        let at = self.items.iter().position(|(i, _)| i == id)?;
        self.items.remove(at).map(|(_, t)| t)
    }

    /// The items that may start with `running` of `max` slots taken.
    fn pop_ready(&mut self, running: usize, max: usize) -> Vec<T> {
        let free = max.saturating_sub(running).min(self.items.len());
        self.items.drain(..free).map(|(_, t)| t).collect()
    }

    fn find_duplicate(&self, same: impl Fn(&T) -> bool) -> Option<T> {
        self.items
            .iter()
            .find(|(_, t)| same(t))
            .map(|(_, t)| t.clone())
    }

    fn len(&self) -> usize {
        self.items.len()
    }
}

/// Everything the MCP endpoint keeps between calls.
pub struct McpState {
    /// `None` disables the endpoint entirely.
    token: Option<String>,
    max_running: usize,
    /// Most searches waiting; 0 refuses when every slot is taken.
    max_queued: usize,
    jobs: Mutex<VecDeque<Arc<Job>>>,
    /// Lock order: `pending`, then `jobs`, then a job's `state`. Settling
    /// never holds `pending`, and dispatch is serialized by it.
    pending: Mutex<RunQueue<Arc<Job>>>,
    /// Durations (ms) of the last finished runs, newest last.
    durations: Mutex<VecDeque<u64>>,
    /// When this process started, as the clock part of a run id.
    started_nanos: u128,
}

impl McpState {
    pub fn new(token: Option<String>, max_running: usize) -> Self {
        let token = token
            .map(|t| crate::config::unquote(&t).to_string())
            .filter(|t| !t.is_empty());
        Self {
            token,
            max_running: max_running.max(1),
            max_queued: MCP_QUEUE_MAX,
            jobs: Mutex::new(VecDeque::new()),
            pending: Mutex::new(RunQueue::default()),
            durations: Mutex::new(VecDeque::new()),
            started_nanos: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0),
        }
    }

    /// Most searches that may wait; 0 refuses whenever every slot is taken.
    pub(crate) fn set_max_queued(&mut self, max_queued: usize) {
        self.max_queued = max_queued;
    }

    /// The queue. A panic under the lock leaves it usable: its methods keep
    /// no invariant across a panic, and an unusable queue would refuse every
    /// later search until a restart.
    fn pending(&self) -> std::sync::MutexGuard<'_, RunQueue<Arc<Job>>> {
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// 1-based place of a queued search, recomputed on every read.
    fn position(&self, id: &str) -> Option<usize> {
        self.pending().position(id)
    }

    fn queued(&self) -> usize {
        self.pending().len()
    }

    fn note_duration(&self, ms: u64) {
        if let Ok(mut d) = self.durations.lock() {
            d.push_back(ms);
            while d.len() > RECENT_DURATIONS {
                d.pop_front();
            }
        }
    }

    /// How long a refused caller should wait: the queue's share of the
    /// running slots times the median recent run, 60 s when none finished.
    fn retry_after_seconds(&self, queued: usize) -> u64 {
        let median = self.durations.lock().ok().and_then(|d| {
            let mut v: Vec<u64> = d.iter().copied().collect();
            v.sort_unstable();
            v.get(v.len() / 2).copied()
        });
        match median {
            Some(ms) => {
                let per = ms.div_ceil(1000).max(1);
                (queued as u64 * per)
                    .div_ceil(self.max_running as u64)
                    .max(1)
            }
            None => 60,
        }
    }

    pub fn enabled(&self) -> bool {
        self.token.is_some()
    }

    fn find(&self, id: &str) -> Option<Arc<Job>> {
        let jobs = self.jobs.lock().ok()?;
        jobs.iter().find(|j| j.id == id).cloned()
    }

    /// The token, for showing to a logged-in UI user (`GET /api/mcp`).
    pub(crate) fn token(&self) -> Option<&str> {
        self.token.as_deref()
    }

    /// Why search `id` cannot be followed up, when it is an MCP search that
    /// has not finished; `None` for a finished or unknown one.
    pub(crate) fn parent_refusal(&self, id: &str) -> Option<crate::thread::ParentRefusal> {
        let job = self.find(id)?;
        let status = job.state.lock().ok()?.status;
        refusal_for(status)
    }

    pub(crate) fn running(&self) -> usize {
        self.jobs
            .lock()
            .map(|jobs| jobs.iter().filter(|j| j.is_running()).count())
            .unwrap_or(0)
    }

    /// A queued or running search identical to `key`. Takes the queue the
    /// caller holds, so the check and the enqueue are one step.
    fn duplicate_of(&self, pending: &RunQueue<Arc<Job>>, key: &str) -> Option<Arc<Job>> {
        pending.find_duplicate(|j| j.key == key).or_else(|| {
            self.jobs
                .lock()
                .ok()?
                .iter()
                .find(|j| j.key == key && j.is_running())
                .cloned()
        })
    }

    fn insert(&self, job: Arc<Job>) {
        let Ok(mut jobs) = self.jobs.lock() else {
            return;
        };
        while jobs.iter().filter(|j| !j.is_active()).count() >= MAX_JOBS {
            match jobs.iter().position(|j| !j.is_active()) {
                Some(i) => {
                    jobs.remove(i);
                }
                None => break,
            }
        }
        jobs.push_back(job);
    }

    fn snapshot(&self) -> Vec<Arc<Job>> {
        self.jobs
            .lock()
            .map(|jobs| jobs.iter().cloned().collect())
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    Queued,
    Running,
    Finished,
    Failed,
    Cancelled,
}

/// Only a finished search can be a follow-up's parent.
fn refusal_for(status: Status) -> Option<crate::thread::ParentRefusal> {
    use crate::thread::ParentRefusal;
    match status {
        Status::Queued | Status::Running => Some(ParentRefusal::Running),
        Status::Failed | Status::Cancelled => Some(ParentRefusal::DidNotFinish),
        Status::Finished => None,
    }
}

impl Status {
    fn as_str(self) -> &'static str {
        match self {
            Status::Queued => "queued",
            Status::Running => "running",
            Status::Finished => "finished",
            Status::Failed => "failed",
            Status::Cancelled => "cancelled",
        }
    }
}

struct JobState {
    status: Status,
    /// When the run started; `None` while queued.
    started: Option<Instant>,
    last: Option<ProgressEvent>,
    recent: VecDeque<(u64, String)>,
    report: Option<Arc<ScoutReport>>,
    formats: BTreeMap<&'static str, String>,
    error: Option<String>,
    elapsed_ms: Option<u64>,
    /// Usage frozen at the end of a failed or cancelled run.
    final_usage: Option<UsageSnapshot>,
}

/// One search, from `start_search` until it is evicted.
struct Job {
    id: String,
    query: String,
    options: Map<String, Value>,
    /// Query, options and `follow_up_of`: identical requests share a job.
    key: String,
    started_at: String,
    /// Validated at enqueue; the scout is built from them at dispatch.
    opts: RunOptions,
    thread: Mutex<Option<crate::thread::ThreadContext>>,
    scout: std::sync::OnceLock<Arc<Scout>>,
    state: Mutex<JobState>,
    done: tokio::sync::watch::Sender<bool>,
    /// Flips when the run starts, so a wait on a queued search wakes.
    begun: tokio::sync::watch::Sender<bool>,
    abort: Mutex<Option<tokio::task::AbortHandle>>,
    /// The run-log entry as known at the start, completed when it settles.
    record: crate::stats::RunRecord,
}

impl Job {
    fn new(
        id: &str,
        query: &str,
        options: Map<String, Value>,
        key: String,
        opts: RunOptions,
        thread: Option<crate::thread::ThreadContext>,
    ) -> Self {
        let record = crate::stats::RunRecord::begin(id, query, "mcp", opts.preset.as_str());
        Self {
            id: id.to_string(),
            query: query.to_string(),
            options,
            key,
            started_at: now_rfc3339(),
            opts,
            thread: Mutex::new(thread),
            scout: std::sync::OnceLock::new(),
            state: Mutex::new(JobState {
                status: Status::Queued,
                started: None,
                last: None,
                recent: VecDeque::new(),
                report: None,
                formats: BTreeMap::new(),
                error: None,
                elapsed_ms: None,
                final_usage: None,
            }),
            done: tokio::sync::watch::channel(false).0,
            begun: tokio::sync::watch::channel(false).0,
            abort: Mutex::new(None),
            record,
        }
    }

    fn status(&self) -> Option<Status> {
        self.state.lock().ok().map(|s| s.status)
    }

    fn is_running(&self) -> bool {
        self.status() == Some(Status::Running)
    }

    /// Queued or running: not settled yet.
    fn is_active(&self) -> bool {
        matches!(self.status(), Some(Status::Queued | Status::Running))
    }

    /// Mark the run started.
    fn begin(&self) {
        if let Ok(mut s) = self.state.lock() {
            s.status = Status::Running;
            s.started = Some(Instant::now());
        }
        self.begun.send_replace(true);
    }

    /// Time since the run started; 0 for one that never did.
    fn elapsed_ms(&self) -> u64 {
        self.state
            .lock()
            .ok()
            .and_then(|s| {
                s.elapsed_ms
                    .or_else(|| s.started.map(|t| t.elapsed().as_millis() as u64))
            })
            .unwrap_or(0)
    }

    fn record(&self, ev: ProgressEvent) {
        let at = self.elapsed_ms() / 1000;
        if let Ok(mut s) = self.state.lock() {
            let line = match ev.round {
                Some(r) => format!("[{}] round {r}: {}", ev.stage, ev.message),
                None => format!("[{}] {}", ev.stage, ev.message),
            };
            s.recent.push_back((at, line));
            while s.recent.len() > RECENT_PROGRESS {
                s.recent.pop_front();
            }
            s.last = Some(ev);
        }
    }

    /// Settle a run. Only the first settlement counts: a cancel that raced a
    /// finishing run keeps whichever landed first. `true` when this call was
    /// that first one — the caller then logs the run, so it is logged once.
    fn settle(&self, f: impl FnOnce(&mut JobState)) -> bool {
        let mut settled = false;
        if let Ok(mut s) = self.state.lock() {
            if !matches!(s.status, Status::Queued | Status::Running) {
                return false;
            }
            f(&mut s);
            s.elapsed_ms = Some(s.started.map_or(0, |t| t.elapsed().as_millis() as u64));
            settled = true;
        }
        self.done.send_replace(true);
        settled
    }

    /// What the run spent so far; nothing before it has a scout.
    fn usage(&self) -> UsageSnapshot {
        if let Ok(s) = self.state.lock() {
            if let Some(r) = &s.report {
                return UsageSnapshot::from_stats(&r.stats);
            }
            if let Some(u) = s.final_usage {
                return u;
            }
        }
        self.scout
            .get()
            .map(|sc| UsageSnapshot::sample(sc))
            .unwrap_or_default()
    }
}

/// Settles a run whose task ended without settling it (a panic, an abort)
/// and starts the next queued one, so a dead task cannot wedge the queue.
struct RunGuard {
    app: Arc<AppState>,
    job: Arc<Job>,
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        if self.job.is_running() {
            let usage = self.job.usage();
            let ms = self.job.elapsed_ms();
            let rec = self
                .job
                .record
                .clone()
                .failed("the run ended unexpectedly", ms, &usage);
            if self.job.settle(|s| {
                s.status = Status::Failed;
                s.error = Some("the run ended unexpectedly".into());
                s.final_usage = Some(usage);
            }) {
                tracing::warn!(run_id = %self.job.id, "mcp search ended without settling");
                self.app.stats.append(rec);
            }
        }
        dispatch(&self.app);
    }
}

/// Start queued searches while running slots are free. Scouts are built
/// under `pending` (which serializes dispatch); runs are spawned after it
/// is released.
fn dispatch(app: &Arc<AppState>) {
    let mut ready = Vec::new();
    {
        let mut pending = app.mcp.pending();
        loop {
            let batch = pending.pop_ready(app.mcp.running(), app.mcp.max_running);
            if batch.is_empty() {
                break;
            }
            for job in batch {
                let (tx, rx) = tokio::sync::mpsc::channel(crate::api::PROGRESS_BUFFER);
                let thread = job.thread.lock().ok().and_then(|mut t| t.take());
                match app.build_scout(&job.opts, tx) {
                    Ok(sc) => {
                        let _ = job.scout.set(Arc::new(sc.with_thread(thread)));
                        job.begin();
                        ready.push((job, rx));
                    }
                    Err(e) => {
                        let msg = format!("could not start the search: {e}");
                        tracing::warn!(run_id = %job.id, error = %e, "mcp search could not start");
                        let rec = job
                            .record
                            .clone()
                            .failed(&msg, 0, &UsageSnapshot::default());
                        if job.settle(|s| {
                            s.status = Status::Failed;
                            s.error = Some(msg);
                        }) {
                            app.stats.append(rec);
                        }
                    }
                }
            }
        }
    }
    for (job, rx) in ready {
        let Some(scout) = job.scout.get().cloned() else {
            continue;
        };
        let fut = {
            let query = job.query.clone();
            async move { scout.run(&query).await }
        };
        spawn_run(app, job, fut, rx);
    }
}

/// Run one search to its end and settle it; its guard settles it if the
/// task dies first, and starts the next queued search either way.
fn spawn_run(
    app: &Arc<AppState>,
    job: Arc<Job>,
    fut: impl std::future::Future<Output = anyhow::Result<ScoutReport>> + Send + 'static,
    mut rx: tokio::sync::mpsc::Receiver<ProgressEvent>,
) {
    tracing::info!(run_id = %job.id, query = %job.query, "mcp search starting");
    let task = {
        let job = job.clone();
        let app = app.clone();
        // Built here and moved in: a task aborted before its first poll
        // drops its captures, but never runs a line of its body.
        let guard = RunGuard {
            app: app.clone(),
            job: job.clone(),
        };
        tokio::spawn(async move {
            let _guard = guard;
            tokio::pin!(fut);
            let res = loop {
                tokio::select! {
                    biased;
                    Some(ev) = rx.recv() => job.record(ev),
                    res = &mut fut => break res,
                }
            };
            while let Ok(ev) = rx.try_recv() {
                job.record(ev);
            }
            match res {
                Ok(report) => {
                    let formats = render_all(&report);
                    // Downloadable from the UI's endpoint too, like a UI run.
                    app.store_run(job.id.clone(), formats.clone());
                    tracing::info!(run_id = %job.id, outcome = report.outcome.as_str(), "mcp search finished");
                    let rec = job.record.clone().finished(&report);
                    app.mcp.note_duration(job.elapsed_ms());
                    if job.settle(|s| {
                        s.status = Status::Finished;
                        s.report = Some(Arc::new(report));
                        s.formats = formats;
                    }) {
                        app.stats.append(rec);
                    }
                }
                Err(e) => {
                    tracing::warn!(run_id = %job.id, error = %e, "mcp search failed");
                    let usage = job.usage();
                    let ms = job.elapsed_ms();
                    let rec = job.record.clone().failed(&e.to_string(), ms, &usage);
                    if job.settle(|s| {
                        s.status = Status::Failed;
                        s.error = Some(e.to_string());
                        s.final_usage = Some(usage);
                    }) {
                        app.stats.append(rec);
                    }
                }
            }
        })
    };
    if let Ok(mut a) = job.abort.lock() {
        *a = Some(task.abort_handle());
    }
    // Cancelled between `begin` and here: `cancel` found no handle to abort.
    if !job.is_running() {
        task.abort();
    }
}

// ------------------------------------------------------------------- auth --

/// Compare without an early exit, so response timing says nothing about how
/// much of a guessed token was right.
pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// The bearer token a request carries, if any.
fn bearer(headers: &HeaderMap) -> Option<&str> {
    let v = headers.get(header::AUTHORIZATION)?.to_str().ok()?.trim();
    let (scheme, rest) = v.split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then(|| rest.trim())
        .filter(|t| !t.is_empty())
}

/// `None` when the request may proceed; otherwise the refusal to send.
fn check_auth(mcp: &McpState, headers: &HeaderMap) -> Option<Response> {
    let Some(expected) = &mcp.token else {
        return Some((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "error": "mcp_disabled",
                "message": "The MCP endpoint is disabled: set WEBSCOUT_MCP_TOKEN on the server to enable it."
            })),
        )
            .into_response());
    };
    match bearer(headers) {
        Some(got) if constant_time_eq(got.as_bytes(), expected.as_bytes()) => None,
        got => {
            let (code, message) = if got.is_none() {
                (
                    "invalid_request",
                    "Missing token. Send the header `Authorization: Bearer <token>`, where the token is WEBSCOUT_MCP_TOKEN from the server's .env.",
                )
            } else {
                ("invalid_token", "The bearer token is not valid.")
            };
            let mut res = (
                StatusCode::UNAUTHORIZED,
                Json(json!({"error": code, "message": message})),
            )
                .into_response();
            if let Ok(v) = format!("Bearer realm=\"webscout\", error=\"{code}\"").parse() {
                res.headers_mut().insert(header::WWW_AUTHENTICATE, v);
            }
            Some(res)
        }
    }
}

// --------------------------------------------------------------- endpoint --

/// `POST /mcp`: one JSON-RPC message, or a batch of them.
pub async fn handle(State(app): State<Arc<AppState>>, headers: HeaderMap, body: Bytes) -> Response {
    if let Some(res) = check_auth(&app.mcp, &headers) {
        return res;
    }
    let msg: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(rpc_error(Value::Null, -32700, &format!("parse error: {e}"))),
            )
                .into_response();
        }
    };

    match msg {
        Value::Array(batch) => {
            if batch.is_empty() {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(rpc_error(Value::Null, -32600, "empty batch")),
                )
                    .into_response();
            }
            let mut out = Vec::new();
            for m in batch {
                if let Some(r) = handle_message(&app, m).await {
                    out.push(r);
                }
            }
            if out.is_empty() {
                StatusCode::ACCEPTED.into_response()
            } else {
                Json(Value::Array(out)).into_response()
            }
        }
        m => match handle_message(&app, m).await {
            Some(r) => Json(r).into_response(),
            // Notifications and client responses get 202 and no body.
            None => StatusCode::ACCEPTED.into_response(),
        },
    }
}

/// `GET /mcp`: no server-initiated stream is offered.
pub async fn no_stream(State(app): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Some(res) = check_auth(&app.mcp, &headers) {
        return res;
    }
    (
        StatusCode::METHOD_NOT_ALLOWED,
        [(header::ALLOW, "POST")],
        "this server does not open server-initiated streams; POST JSON-RPC messages instead",
    )
        .into_response()
}

/// `GET /api/mcp`: what the UI needs to explain how to connect.
///
/// The token is included only for a logged-in user of a password-protected
/// server: that person could already run any search the token allows, so
/// showing it gives nothing away, while a server with no password would be
/// handing it to anyone who can reach the page.
pub async fn info(State(app): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let mut v = json!({
        "enabled": app.mcp.enabled(),
        "path": "/mcp",
        "transport": "streamable-http",
        "auth": "bearer",
        "protocol_versions": PROTOCOL_VERSIONS,
        "tools": tool_definitions()
            .into_iter()
            .map(|t| json!({"name": t["name"], "title": t["title"]}))
            .collect::<Vec<_>>(),
    });
    if app.auth.required()
        && app.auth.authenticated(&headers)
        && let Some(token) = app.mcp.token()
    {
        v["token"] = json!(token);
    }
    Json(v).into_response()
}

fn rpc_result(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

async fn handle_message(app: &Arc<AppState>, msg: Value) -> Option<Value> {
    let Value::Object(obj) = msg else {
        return Some(rpc_error(
            Value::Null,
            -32600,
            "a message must be a JSON object",
        ));
    };
    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        // A response to something we never send; nothing to answer.
        return None;
    };
    // No id: a notification. None of them needs an answer or an action here.
    let id = obj.get("id").cloned()?;
    let params = obj.get("params").cloned().unwrap_or(Value::Null);

    let result = match method {
        "initialize" => Ok(initialize(&params)),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({"tools": tool_definitions()})),
        "tools/call" => call_tool(app, &params).await,
        // Asked by some clients whatever the capabilities say; an empty list
        // is a better answer than an error that aborts their startup.
        "resources/list" => Ok(json!({"resources": []})),
        "resources/templates/list" => Ok(json!({"resourceTemplates": []})),
        "prompts/list" => Ok(json!({"prompts": []})),
        "logging/setLevel" => Ok(json!({})),
        other => Err((-32601, format!("method not found: {other}"))),
    };
    Some(match result {
        Ok(v) => rpc_result(id, v),
        Err((code, message)) => rpc_error(id, code, &message),
    })
}

fn initialize(params: &Value) -> Value {
    let asked = params
        .get("protocolVersion")
        .and_then(Value::as_str)
        .unwrap_or("");
    // Echo a version we speak; otherwise offer our newest and let the client decide.
    let version = PROTOCOL_VERSIONS
        .iter()
        .find(|v| **v == asked)
        .copied()
        .unwrap_or(PROTOCOL_VERSIONS[0]);
    json!({
        "protocolVersion": version,
        "capabilities": {"tools": {"listChanged": false}},
        "serverInfo": {
            "name": "webscout",
            "title": "webscout — verified web search",
            "version": env!("CARGO_PKG_VERSION"),
        },
        "instructions": INSTRUCTIONS,
    })
}

// ------------------------------------------------------------------ tools --

/// JSON Schema for one catalogue option, for a tool's input schema.
fn option_schema(spec: &OptionSpec) -> Value {
    let mut description = format!("{} {}", spec.label, spec.help);
    if let (Some(values), Some(labels)) = (&spec.values, &spec.value_labels) {
        let named: Vec<String> = values
            .iter()
            .zip(labels)
            .map(|(v, l)| format!("{v} = {l}"))
            .collect();
        description.push_str(&format!(" Values: {}.", named.join(", ")));
    }
    let mut s = match spec.kind {
        OptionType::Integer if spec.auto => json!({
            "anyOf": [
                {"type": "integer", "minimum": spec.min, "maximum": spec.max},
                {"type": "string", "enum": ["auto"]},
            ]
        }),
        OptionType::Integer => json!({"type": "integer", "minimum": spec.min, "maximum": spec.max}),
        OptionType::Number => json!({"type": "number", "minimum": spec.min, "maximum": spec.max}),
        OptionType::Boolean => json!({"type": "boolean"}),
        OptionType::Enum => json!({"type": "string", "enum": spec.values}),
        OptionType::String if LIST_OPTIONS.contains(&spec.name) => json!({
            "type": ["string", "array"],
            "items": {"type": "string"},
        }),
        OptionType::String => json!({"type": "string"}),
    };
    s["description"] = json!(description);
    s["default"] = spec.default.clone();
    s
}

/// String options that also take an array of strings (joined before the
/// catalogue validates them).
const LIST_OPTIONS: [&str; 2] = ["fields", "urls"];

/// The options a person would set, lifted to top-level tool arguments. The
/// rest of the catalogue goes through `options`; `format` is chosen when the
/// result is read, not when the search starts.
fn common_options() -> Vec<OptionSpec> {
    catalogue()
        .into_iter()
        .filter(|g| g.id == "basic" || g.id == "advanced")
        .flat_map(|g| g.options)
        .filter(|o| o.name != "format")
        .collect()
}

fn request_id_schema() -> Value {
    json!({"type": "string", "description": "The request_id returned by start_search."})
}

pub fn tool_definitions() -> Vec<Value> {
    let mut start_props = Map::new();
    start_props.insert(
        "query".into(),
        json!({
            "type": "string",
            "description": "What to find, in plain language. A question (\"Who is the CEO of GitLab?\") gets a direct, cited answer; a list request (\"Find 15 open-source CRM projects with a release in the last 12 months, with their website\") gets a table. For lists, say how many items and which details you want.",
        }),
    );
    start_props.insert(
        "follow_up_of".into(),
        json!({
            "type": "string",
            "description": "The request_id of an earlier finished search to continue. The query is then read as a follow-up to that conversation, and its sources are reused.",
        }),
    );
    for spec in common_options() {
        start_props.insert(spec.name.into(), option_schema(&spec));
    }
    start_props.insert(
        "options".into(),
        json!({
            "type": "object",
            "description": "Expert tuning: any other option by name (thresholds, batch sizes, models, search engines). See list_search_options. Rarely needed.",
            "additionalProperties": true,
        }),
    );

    let mut search_props = start_props.clone();
    search_props.insert("limit".into(), json!({
            "type": "integer",
            "minimum": 0,
            "description": "For a list result: most items to return, complete ones (every requested detail found) first. Default: as many as the request asked for, or 50. 0 returns all. Exports via format are never cut.",
        }));
    search_props.insert(
        "detail".into(),
        json!({
            "type": "string",
            "enum": ["simple", "full"],
            "default": "simple",
            "description": "simple: the result text only. full: also sources, notes, cost and run statistics, as JSON.",
        }),
    );

    vec![
        json!({
            "name": "search",
            "title": "Search the web (verified)",
            "description": "Search the web and get a verified answer: webscout reads the pages it finds and returns only what it could check against them — a cited answer for a question, or a table for a list request. Use this for any web lookup. It waits about 10 s; a quick question may be answered in this call. Otherwise the response has status \"running\" (or \"queued\" when the server is busy; treat it as running) and a request_id: call get_search_result with it, and call again straight away while the status is still \"running\" (each call waits about 10 s). Questions usually take 15 s to 2 min; lists can take many minutes. Do not start the same search again. To ask a follow-up about a finished result, pass its request_id as follow_up_of. Questions about research literature are detected and answered from scholarly sources (argument academic: auto, on, off).",
            "inputSchema": {
                "type": "object",
                "properties": search_props,
                "required": ["query"],
                "additionalProperties": false,
            },
            "annotations": {
                "title": "Search the web (verified)",
                "readOnlyHint": false,
                "destructiveHint": false,
                "idempotentHint": false,
                "openWorldHint": true,
            },
        }),
        json!({
            "name": "start_search",
            "title": "Start a web search",
            "description": "Like search, but returns a request_id immediately without waiting. Use it to run a long search (a big list) in the background while doing other work; read it later with get_search_result, which waits for the result. For an ordinary lookup, use search instead. follow_up_of continues an earlier finished search, and academic (auto, on, off) overrides the scholarly-question detection, as in search.",
            "inputSchema": {
                "type": "object",
                "properties": start_props,
                "required": ["query"],
                "additionalProperties": false,
            },
            "annotations": {
                "title": "Start a web search",
                "readOnlyHint": false,
                "destructiveHint": false,
                "idempotentHint": false,
                "openWorldHint": true,
            },
        }),
        json!({
            "name": "get_search_result",
            "title": "Get a search result",
            "description": "Return the result of a search started with search or start_search, waiting up to wait_seconds (default 10, max 15) for it to finish. If it is queued or still running, returns that status with its queue position or progress: call again with the same request_id — no need to sleep in between. detail=\"simple\" returns only the result text (the answer, or the table of items); detail=\"full\" adds sources with support scores (for scholarly questions also each source's paper: year, venue, citations, preprint and retraction labels), notes, pages ignored for prompt injection, tokens and cost, run statistics and structured records. format returns an export (markdown, json, csv, jsonl) verbatim instead. With detail=\"simple\" the same text is also in structuredContent, beside outcome, cost_usd and, for a question, answer_fields.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "request_id": request_id_schema(),
                    "detail": {
                        "type": "string",
                        "enum": ["simple", "full"],
                        "default": "simple",
                        "description": "simple: the result text only. full: everything, as JSON.",
                    },
                    "format": {
                        "type": "string",
                        "enum": FORMATS,
                        "description": "Only to save or hand over a file: returns that export document verbatim (large; json includes every passage read). Leave it out to read the result — detail covers that.",
                    },
                    "limit": json!({
                        "type": "integer",
                        "minimum": 0,
                        "description": "For a list result: most items to return, complete ones (every requested detail found) first. Default: as many as the request asked for, or 50. 0 returns all. Exports via format are never cut.",
                    }),
                    "wait_seconds": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": MAX_WAIT_SECS,
                        "default": DEFAULT_WAIT_SECS,
                        "description": "How long to wait for a running search to finish before returning a progress note. 0 returns at once.",
                    },
                },
                "required": ["request_id"],
                "additionalProperties": false,
            },
            "annotations": {"title": "Get a search result", "readOnlyHint": true, "idempotentHint": true, "openWorldHint": false},
        }),
        json!({
            "name": "get_search_status",
            "title": "Check a search's progress",
            "description": "Return a search's status without waiting: queued (with its position), running, finished, failed or cancelled, with elapsed time, the current stage, pages read, items found, cost so far and the latest progress messages.",
            "inputSchema": {
                "type": "object",
                "properties": {"request_id": request_id_schema()},
                "required": ["request_id"],
                "additionalProperties": false,
            },
            "annotations": {"title": "Check a search's progress", "readOnlyHint": true, "idempotentHint": true, "openWorldHint": false},
        }),
        json!({
            "name": "cancel_search",
            "title": "Cancel a search",
            "description": "Stop a queued or running search. A queued one leaves the queue at no cost; nothing a running one found so far is kept. Has no effect on a search that already finished.",
            "inputSchema": {
                "type": "object",
                "properties": {"request_id": request_id_schema()},
                "required": ["request_id"],
                "additionalProperties": false,
            },
            "annotations": {"title": "Cancel a search", "readOnlyHint": false, "destructiveHint": true, "idempotentHint": true, "openWorldHint": false},
        }),
        json!({
            "name": "list_searches",
            "title": "List recent searches",
            "description": "List the searches this server remembers (every queued or running one and the most recent 100 finished), newest first, with their request_id, status, queue position and query. Useful to find a request_id again.",
            "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false},
            "annotations": {"title": "List recent searches", "readOnlyHint": true, "idempotentHint": true, "openWorldHint": false},
        }),
        json!({
            "name": "list_search_options",
            "title": "List search options",
            "description": "Describe every option start_search accepts, including expert tuning passed through its `options` argument: name, type, default, allowed values or range, and what it does.",
            "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false},
            "annotations": {"title": "List search options", "readOnlyHint": true, "idempotentHint": true, "openWorldHint": false},
        }),
    ]
}

/// A tool-level failure: reported inside the result so the model can read it
/// and recover, as the protocol asks, rather than as a JSON-RPC error.
fn tool_error(message: impl Into<String>) -> Value {
    json!({"content": [{"type": "text", "text": message.into()}], "isError": true})
}

fn tool_text(text: impl Into<String>) -> Value {
    json!({"content": [{"type": "text", "text": text.into()}]})
}

/// A JSON result: serialised as text for every client, and as
/// `structuredContent` for clients that read it.
fn tool_json(v: Value) -> Value {
    let text = serde_json::to_string_pretty(&v).unwrap_or_default();
    json!({"content": [{"type": "text", "text": text}], "structuredContent": v})
}

async fn call_tool(app: &Arc<AppState>, params: &Value) -> Result<Value, (i64, String)> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or((-32602, "tools/call needs a tool name".to_string()))?;
    let args = match params.get("arguments") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(m)) => m.clone(),
        Some(_) => return Err((-32602, "arguments must be an object".into())),
    };
    tracing::info!(tool = name, "mcp tool call");
    Ok(match name {
        "search" => search(app, &args).await,
        "start_search" => start_search(app, &args),
        "get_search_result" => get_search_result(app, &args).await,
        "get_search_status" => with_job(app, &args, |job| tool_json(status_json(app, job))),
        "cancel_search" => with_job(app, &args, |job| cancel(app, job)),
        "list_searches" => list_searches(app),
        "list_search_options" => list_search_options(),
        other => return Err((-32602, format!("unknown tool: {other}"))),
    })
}

fn with_job(
    app: &Arc<AppState>,
    args: &Map<String, Value>,
    f: impl FnOnce(&Job) -> Value,
) -> Value {
    match lookup(app, args) {
        Ok(job) => f(&job),
        Err(e) => e,
    }
}

fn lookup(app: &Arc<AppState>, args: &Map<String, Value>) -> Result<Arc<Job>, Value> {
    let Some(id) = args
        .get("request_id")
        .and_then(Value::as_str)
        .map(str::trim)
    else {
        return Err(tool_error("request_id is required."));
    };
    app.mcp
        .find(id)
        .ok_or_else(|| tool_error(unknown_id_message(id, app.mcp.started_nanos)))
}

fn start_search(app: &Arc<AppState>, args: &Map<String, Value>) -> Value {
    match launch(app, args) {
        Ok((job, dup)) => {
            let mut v = match job.status() {
                Some(Status::Queued) => queued_json(app, &job),
                _ => json!({
                    "request_id": job.id,
                    "status": job.status().map_or("unknown", Status::as_str),
                    "query": job.query,
                    "next": "Call get_search_result with this request_id; it waits for the result. Repeat while status is running.",
                }),
            };
            if dup {
                v["deduplicated"] = json!(true);
            }
            tool_json(v)
        }
        Err(e) => e,
    }
}

/// A queued search as `start_search` and `get_search_result` report it.
fn queued_json(app: &AppState, job: &Job) -> Value {
    let position = app.mcp.position(&job.id).unwrap_or(1);
    let ahead = position - 1;
    let running = app.mcp.running();
    json!({
        "request_id": job.id,
        "status": "queued",
        "query": job.query,
        "position": position,
        "queued_ahead": ahead,
        "running": running,
        "max_running": app.mcp.max_running,
        "next": format!(
            "Queued behind {ahead} waiting and {running} running searches. Treat queued as running: call get_search_result with this request_id; it waits for the search to start or finish."
        ),
    })
}

/// `search`: start, then wait in the same call. Most questions finish inside
/// the wait, so a client gets its answer from one call without knowing the
/// search is a job; a longer one returns its request_id and the next step.
async fn search(app: &Arc<AppState>, args: &Map<String, Value>) -> Value {
    let mut run_args = args.clone();
    let mut read_args = Map::new();
    for key in ["detail", "limit"] {
        if let Some(v) = run_args.remove(key) {
            read_args.insert(key.into(), v);
        }
    }
    match launch(app, &run_args) {
        Ok((job, dup)) => {
            let mut v = result_for(app, job, &read_args, SEARCH_WAIT_SECS).await;
            if dup && let Some(sc) = v.get_mut("structuredContent") {
                sc["deduplicated"] = json!(true);
            }
            v
        }
        Err(e) => e,
    }
}

/// The identity of a request for deduplication.
fn dedupe_key(query: &str, options: &Map<String, Value>, follow_up_of: Option<&Value>) -> String {
    json!([query, options, follow_up_of]).to_string()
}

/// The `queue_full` refusal: how full, and when to try again.
fn queue_full(app: &AppState) -> Value {
    let queued = app.mcp.queued();
    tool_error(
        json!({
            "error": "queue_full",
            "queued": queued,
            "max_queued": app.mcp.max_queued,
            "retry_after_seconds": app.mcp.retry_after_seconds(queued),
        })
        .to_string(),
    )
}

/// An id this process does not know and the disk does not hold. One issued
/// before this process started may have been lost in the restart.
fn unknown_id_message(id: &str, started_nanos: u128) -> String {
    let issued = id
        .split('-')
        .next()
        .and_then(|h| u128::from_str_radix(h, 16).ok());
    match issued {
        Some(n) if n < started_nanos => "This id is not known to this server, which restarted after it was issued. If the search had not finished it was lost; start it again.".to_string(),
        _ => format!(
            "No search with request_id \"{id}\". The server remembers the last {MAX_JOBS} searches until it restarts; list_searches shows them."
        ),
    }
}

/// An array for a `LIST_OPTIONS` option becomes the comma-separated string
/// the catalogue takes; anything else is left for it to reject.
fn join_list_options(options: &mut Map<String, Value>) {
    for name in LIST_OPTIONS {
        if let Some(Value::Array(items)) = options.get(name)
            && items.iter().all(Value::is_string)
        {
            let joined: Vec<&str> = items.iter().filter_map(Value::as_str).collect();
            options.insert(name.into(), json!(joined.join(",")));
        }
    }
}

/// Validate a request and queue it; it starts at once when a slot is free.
/// `Ok` carries the job and whether it was an existing identical one.
fn launch(app: &Arc<AppState>, args: &Map<String, Value>) -> Result<(Arc<Job>, bool), Value> {
    let query = args
        .get("query")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if query.is_empty() {
        return Err(tool_error("query is required and must not be empty."));
    }

    // Top-level options and the `options` bag fold into one map, validated by
    // the same catalogue as the HTTP API: unknown names are an error, never
    // silently ignored.
    let mut options = match args.get("options") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(m)) => m.clone(),
        Some(_) => {
            return Err(tool_error(
                "options must be an object of option names to values.",
            ));
        }
    };
    for (k, v) in args {
        if k == "query" || k == "options" || k == "follow_up_of" || v.is_null() {
            continue;
        }
        options.insert(k.clone(), v.clone());
    }
    // A model may send "12" for a number; the catalogue wants 12.
    if let Some(Value::String(s)) = options.get("max_rounds")
        && let Ok(n) = s.trim().parse::<u64>()
    {
        options.insert("max_rounds".into(), json!(n));
    }
    join_list_options(&mut options);
    let opts = match RunOptions::from_map(&options) {
        Ok(o) => o,
        Err(msg) => {
            return Err(tool_error(format!(
                "{msg} Call list_search_options for the full list."
            )));
        }
    };

    // Refused before anything runs: only a finished search can be continued.
    // `launch` is synchronous, so the report reads leave the async worker here.
    let thread = match args.get("follow_up_of") {
        None | Some(Value::Null) => None,
        Some(Value::String(id)) => {
            let id = id.trim();
            match tokio::task::block_in_place(|| app.follow_up_context(id)) {
                Ok(ctx) => Some(ctx),
                Err(r) => return Err(tool_error(r.message(id))),
            }
        }
        Some(_) => {
            return Err(tool_error(
                "follow_up_of must be the request_id string of an earlier search.",
            ));
        }
    };

    // Identical to a search still queued or running: that search, not a
    // second paid run for a client that loops on start_search.
    let key = dedupe_key(query, &options, args.get("follow_up_of"));
    let job = {
        // Duplicate check, capacity check and enqueue under one `pending`
        // lock: two identical requests arriving together are one search, and
        // two launches cannot both take the last place.
        let mut pending = app.mcp.pending();
        if let Some(job) = app.mcp.duplicate_of(&pending, &key) {
            return Ok((job, true));
        }
        if app.mcp.running() + pending.len() >= app.mcp.max_running + app.mcp.max_queued {
            drop(pending);
            return Err(queue_full(app));
        }
        let id = new_run_id();
        let job = Arc::new(Job::new(&id, query, options, key, opts, thread));
        app.mcp.insert(job.clone());
        pending.push(&id, job.clone());
        job
    };
    dispatch(app);
    // A free slot whose scout could not be built: say so now, as before
    // there was a queue.
    if job.status() == Some(Status::Failed) && job.elapsed_ms() == 0 {
        let e = job.state.lock().ok().and_then(|s| s.error.clone());
        return Err(tool_error(
            e.unwrap_or_else(|| "could not start the search".into()),
        ));
    }
    Ok((job, false))
}

fn cancel(app: &Arc<AppState>, job: &Job) -> Value {
    // Never started: out of the queue, nothing spent, nothing to log.
    let removed = app.mcp.pending().remove(&job.id).is_some();
    if removed {
        job.settle(|s| s.status = Status::Cancelled);
        tracing::info!(run_id = %job.id, "queued mcp search cancelled");
        return tool_json(json!({"request_id": job.id, "status": "cancelled", "cost_usd": 0.0}));
    }
    if !job.is_running() {
        return tool_json(json!({
            "request_id": job.id,
            "status": job.status().map_or("unknown", Status::as_str),
            "message": "The search had already ended; nothing was cancelled.",
        }));
    }
    let usage = job.usage();
    let ms = job.elapsed_ms();
    // Settled before the abort, so the run's guard finds it cancelled.
    if job.settle(|s| {
        s.status = Status::Cancelled;
        s.final_usage = Some(usage);
    }) {
        app.stats.append(job.record.clone().cancelled(ms, &usage));
    }
    if let Ok(mut a) = job.abort.lock()
        && let Some(h) = a.take()
    {
        h.abort();
    }
    tracing::info!(run_id = %job.id, "mcp search cancelled");
    tool_json(json!({"request_id": job.id, "status": "cancelled"}))
}

fn list_searches(app: &Arc<AppState>) -> Value {
    let jobs: Vec<Value> = app
        .mcp
        .snapshot()
        .iter()
        .rev()
        .map(|j| {
            let (status, outcome) = j
                .state
                .lock()
                .map(|s| {
                    (
                        s.status.as_str(),
                        s.report.as_ref().map(|r| r.outcome.as_str()),
                    )
                })
                .unwrap_or(("unknown", None));
            let mut v = json!({
                "request_id": j.id,
                "status": status,
                "outcome": outcome,
                "query": j.query,
                "started_at": j.started_at,
                "elapsed_seconds": secs(j.elapsed_ms()),
            });
            if let Some(p) = app.mcp.position(&j.id) {
                v["position"] = json!(p);
            }
            v
        })
        .collect();
    tool_json(json!({"searches": jobs}))
}

fn list_search_options() -> Value {
    let groups: Vec<Value> = catalogue()
        .into_iter()
        .map(|g| {
            let options: Vec<Value> = g
                .options
                .iter()
                .filter(|o| o.name != "format")
                .map(|o| {
                    let mut v = json!({
                        "name": o.name,
                        "type": if o.auto { "integer or \"auto\"" } else { o.kind.noun() },
                        "default": o.default,
                        "description": format!("{}. {}", o.label, o.help),
                    });
                    if let Some(values) = &o.values {
                        v["values"] = json!(values);
                    }
                    if let Some(min) = &o.min {
                        v["min"] = min.clone();
                    }
                    if let Some(max) = &o.max {
                        v["max"] = max.clone();
                    }
                    v
                })
                .collect();
            json!({
                "group": g.id,
                "how_to_pass": if g.id == "expert" {
                    "inside start_search's `options` object"
                } else {
                    "as a top-level start_search argument"
                },
                "options": options,
            })
        })
        .collect();
    tool_json(json!({"groups": groups}))
}

fn secs(ms: u64) -> f64 {
    (ms as f64 / 100.0).round() / 10.0
}

/// Total spend, or `None` when a component that ran never reported a price:
/// a partial sum would be read as the total.
fn total_cost(u: &UsageSnapshot) -> Option<f64> {
    u.total_cost_usd().map(round_usd)
}

fn round_usd(usd: f64) -> f64 {
    (usd * 1e6).round() / 1e6
}

/// A finished run's metered cost; an old report without `cost_usd` is
/// recomputed from its stats.
fn report_cost(report: &ScoutReport) -> Option<f64> {
    report
        .stats
        .cost_usd
        .or_else(|| report.stats.total_cost_usd())
        .map(round_usd)
}

fn cost_json(u: &UsageSnapshot) -> Value {
    json!({
        "total_usd": total_cost(u),
        "jev": {
            "requests": u.jev_requests,
            "input_tokens": u.jev_input_tokens,
            "cost_usd": u.jev_cost_usd,
        },
        "writer": llm_usage_json(&u.llm),
        "planner": llm_usage_json(&u.planner),
    })
}

fn status_json(app: &AppState, job: &Job) -> Value {
    let usage = job.usage();
    let elapsed = job.elapsed_ms();
    let position = app.mcp.position(&job.id);
    let Ok(s) = job.state.lock() else {
        return json!({"request_id": job.id, "status": "unknown"});
    };
    let mut v = json!({
        "request_id": job.id,
        "status": s.status.as_str(),
        "query": job.query,
        "started_at": job.started_at,
        "elapsed_seconds": secs(elapsed),
        "cost_so_far_usd": total_cost(&usage),
    });
    if let Some(p) = position {
        v["position"] = json!(p);
    }
    if !job.options.is_empty() {
        v["options"] = Value::Object(job.options.clone());
    }
    if let Some(ev) = &s.last {
        v["stage"] = json!(ev.stage);
        v["round"] = json!(ev.round);
        v["message"] = json!(ev.message);
        v["pages_read"] = json!(ev.counts.pages);
        v["items_found"] = json!(ev.counts.records);
    }
    v["recent_progress"] = json!(
        s.recent
            .iter()
            .map(|(at, line)| format!("{at}s {line}"))
            .collect::<Vec<_>>()
    );
    match s.status {
        Status::Queued => {
            v["next"] = json!(
                "Queued. Call get_search_result with this request_id; it waits for the search to start or finish."
            )
        }
        Status::Running => {
            v["next"] =
                json!("Still running. Call get_search_result with this request_id to wait for it.")
        }
        Status::Finished => {
            if let Some(r) = &s.report {
                v["outcome"] = json!(r.outcome.as_str());
                v["summary"] = json!(crate::output::gloss(r));
            }
            v["next"] = json!(
                "Finished. Call get_search_result to read it. To ask a follow-up, call search with follow_up_of set to this request_id."
            );
        }
        Status::Failed => v["error"] = json!(s.error),
        Status::Cancelled => {}
    }
    v
}

fn parse_wait(args: &Map<String, Value>) -> u64 {
    let raw = match args.get("wait_seconds") {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(DEFAULT_WAIT_SECS as f64),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(DEFAULT_WAIT_SECS as f64),
        _ => DEFAULT_WAIT_SECS as f64,
    };
    raw.clamp(0.0, MAX_WAIT_SECS as f64) as u64
}

async fn get_search_result(app: &Arc<AppState>, args: &Map<String, Value>) -> Value {
    // Not among this process's jobs, but kept on disk from before a restart:
    // the full report, as the JSON download serves it.
    if let Some(id) = args
        .get("request_id")
        .and_then(Value::as_str)
        .map(str::trim)
        && app.mcp.find(id).is_none()
        && let Some(json) = app
            .load_run(id)
            .and_then(|r| r.formats.get("json").cloned())
    {
        // The documented simple shape, so a result this process no longer
        // holds (evicted, or from before a restart) reads like any other.
        let simple = args
            .get("detail")
            .and_then(Value::as_str)
            .unwrap_or("simple")
            == "simple"
            && args.get("format").is_none();
        if simple && let Ok(report) = serde_json::from_str::<ScoutReport>(&json) {
            let shown = shape(&report, row_limit(args, report.mission.target_count));
            return tool_simple(simple_json(id, &shown));
        }
        return match serde_json::from_str::<Value>(&json) {
            Ok(report) => tool_json(json!({
                "request_id": id,
                "status": "finished",
                "note": "Read from the server's stored reports: the full report.",
                "report": report,
            })),
            Err(_) => tool_error("The stored report could not be read."),
        };
    }
    match lookup(app, args) {
        Ok(job) => result_for(app, job, args, parse_wait(args)).await,
        Err(e) => e,
    }
}

/// Wait up to `wait` seconds for a search, then report its result or progress.
async fn result_for(
    app: &Arc<AppState>,
    job: Arc<Job>,
    args: &Map<String, Value>,
    wait: u64,
) -> Value {
    let detail = args
        .get("detail")
        .and_then(Value::as_str)
        .unwrap_or("simple");
    if detail != "simple" && detail != "full" {
        return tool_error("detail must be \"simple\" or \"full\".");
    }
    let format = args.get("format").and_then(Value::as_str);
    if let Some(f) = format
        && !FORMATS.contains(&f)
    {
        return tool_error(format!("format must be one of {}.", FORMATS.join(", ")));
    }

    if wait > 0 && job.status() == Some(Status::Queued) {
        // A queued search: wait for it to start (or end).
        let mut done = job.done.subscribe();
        let mut begun = job.begun.subscribe();
        let _ = tokio::time::timeout(Duration::from_secs(wait), async {
            tokio::select! {
                _ = done.wait_for(|d| *d) => {}
                _ = begun.wait_for(|b| *b) => {}
            }
        })
        .await;
    } else if wait > 0 && job.is_running() {
        let mut rx = job.done.subscribe();
        let _ = tokio::time::timeout(Duration::from_secs(wait), rx.wait_for(|d| *d)).await;
    }

    let (status, report, rendered, error) = {
        let Ok(s) = job.state.lock() else {
            return tool_error("internal error: search state is unavailable");
        };
        (
            s.status,
            s.report.clone(),
            format.and_then(|f| s.formats.get(f).cloned()),
            s.error.clone(),
        )
    };

    match status {
        Status::Queued => tool_json(queued_json(app, &job)),
        Status::Running => {
            let st = status_json(app, &job);
            let progress = st["message"].as_str().unwrap_or("starting");
            tool_json(json!({
                "request_id": job.id,
                "status": "running",
                "query": job.query,
                "elapsed_seconds": st["elapsed_seconds"],
                "progress": progress,
                "pages_read": st["pages_read"],
                "items_found": st["items_found"],
                "next": "Not finished yet. Call get_search_result again with the same request_id.",
            }))
        }
        Status::Failed => tool_error(format!(
            "The search failed: {}",
            error.unwrap_or_else(|| "unknown error".into())
        )),
        Status::Cancelled => tool_error("The search was cancelled; it has no result."),
        Status::Finished => {
            let Some(report) = report else {
                return tool_error("internal error: finished search has no report");
            };
            if let Some(f) = format {
                return match rendered {
                    Some(doc) => tool_text(doc),
                    None => tool_error(format!("this result could not be rendered as {f}")),
                };
            }
            let shown = shape(&report, row_limit(args, report.mission.target_count));
            if detail == "full" {
                tool_json(full_json(&job, &shown))
            } else {
                tool_simple(simple_json(&job.id, &shown))
            }
        }
    }
}

/// How many list items to return: `None` is all of them.
fn row_limit(args: &Map<String, Value>, target: Option<usize>) -> Option<usize> {
    match args.get("limit").and_then(|v| {
        v.as_u64()
            .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
    }) {
        Some(0) => None,
        Some(n) => Some(n as usize),
        None => Some(target.unwrap_or(DEFAULT_ROW_LIMIT).max(1)),
    }
}

/// A report cut to what a client should read.
struct Shown {
    report: ScoutReport,
    total: usize,
    complete: usize,
}

/// Complete records first (every requested field found, constraints
/// supported), in the run's own order within each group, then cut to `limit`.
fn shape(report: &ScoutReport, limit: Option<usize>) -> Shown {
    let mut r = report.clone();
    let total = r.records.len();
    let mission = r.mission.clone();
    let complete = r
        .records
        .iter()
        .filter(|x| crate::scout::is_complete(x, &mission))
        .count();
    crate::scout::rank_records(&mut r.records, &mission, crate::scout::list_order(&mission));
    if let Some(n) = limit {
        r.records.truncate(n);
    }
    Shown {
        report: r,
        total,
        complete,
    }
}

/// Appended to a finished result's plain text, which otherwise never shows
/// the request_id a follow-up needs.
fn follow_up_hint(id: &str) -> String {
    format!(
        "\n\n(request_id {id}: to ask a follow-up about this result, call search with follow_up_of set to it.)\n"
    )
}

/// The result text alone. An empty result says what it means rather than
/// returning nothing, which a model would read as a failure. A cut list says
/// so, and how to get the rest.
fn simple_text(shown: &Shown) -> String {
    let report = &shown.report;
    let mut body = crate::output::markdown_body(report);
    if report.records.len() < shown.total {
        body.push_str(&format!(
            "\nShowing {} of {} items found ({} complete, with every requested detail; complete ones first). \
             Call get_search_result with limit 0 for all of them, or format \"csv\" for a spreadsheet.\n",
            report.records.len(),
            shown.total,
            shown.complete
        ));
    }
    if body.trim().is_empty() {
        let g = crate::output::gloss(report);
        let mut c = g.chars();
        return match c.next() {
            Some(first) => format!("{}{}.", first.to_uppercase(), c.as_str()),
            None => String::new(),
        };
    }
    body
}

/// The footer of a simple result: outcome, time and metered cost.
fn simple_footer(report: &ScoutReport) -> String {
    let secs = report.stats.elapsed_secs.round() as u64;
    match report_cost(report) {
        Some(c) => format!("(outcome {} · {secs} s · ${c:.4})", report.outcome.as_str()),
        None => format!("(outcome {} · {secs} s)", report.outcome.as_str()),
    }
}

/// `detail: simple`. `text` is the whole simple result and is also the text
/// block: Claude Code forwards only `structuredContent`, other clients only
/// `content`, so each channel must be complete on its own.
fn simple_json(id: &str, shown: &Shown) -> Value {
    let report = &shown.report;
    let read_as = report
        .follow_up
        .as_ref()
        .map(|f| format!("(Asked as a follow-up; answered as: {})\n\n", f.standalone))
        .unwrap_or_default();
    let text = format!(
        "{read_as}{}\n\n{}{}",
        simple_text(shown).trim_end(),
        simple_footer(report),
        follow_up_hint(id)
    );
    let mut v = json!({
        "request_id": id,
        "status": "finished",
        "outcome": report.outcome.as_str(),
        "cost_usd": report_cost(report),
        "elapsed_seconds": secs((report.stats.elapsed_secs * 1000.0).round() as u64),
        "text": text,
    });
    if report.mission.kind == crate::types::MissionKind::Answer {
        v["answer_fields"] = json!(report.answer_fields);
    }
    v
}

/// A simple result: its `text` as the text block, the object as structured.
fn tool_simple(v: Value) -> Value {
    let text = v["text"].as_str().unwrap_or_default().to_string();
    json!({"content": [{"type": "text", "text": text}], "structuredContent": v})
}

fn full_json(job: &Job, shown: &Shown) -> Value {
    let report = &shown.report;
    let usage = UsageSnapshot::from_stats(&report.stats);
    let mut v = json!({
        "request_id": job.id,
        "status": "finished",
        "query": report.query,
        "kind": report.mission.kind,
        "outcome": report.outcome.as_str(),
        "summary": crate::output::gloss(report),
        "text": crate::output::markdown_body(report),
        "sources": report.evidence.iter().enumerate().map(|(i, p)| {
            let mut s = crate::api::source_json(report, p);
            s["n"] = json!(i + 1);
            s
        }).collect::<Vec<_>>(),
        "notes": report.notes,
        "quarantined_sources": report.quarantined_sources,
        "cost": cost_json(&usage),
        "cost_usd": report_cost(report),
        "elapsed_seconds": secs((report.stats.elapsed_secs * 1000.0).round() as u64),
        "stats": report.stats,
        "mission": report.mission,
        "downloads": FORMATS.iter().map(|f| (f.to_string(), json!(format!("/api/runs/{}/download?format={f}", job.id)))).collect::<Map<_, _>>(),
    });
    if let Some(answer) = &report.answer {
        v["answer"] = json!(answer);
    }
    if let Some(f) = &report.follow_up {
        v["follow_up"] = json!(f);
    }
    if !report.answer_fields.is_empty() {
        v["answer_fields"] = json!(report.answer_fields);
    }
    v["next"] = json!(format!(
        "To ask a follow-up about this result, call search with follow_up_of: \"{}\".",
        job.id
    ));
    if !report.records.is_empty() || report.mission.kind == crate::types::MissionKind::Harvest {
        v["records"] = json!(report.records);
        v["records_total"] = json!(shown.total);
        v["records_complete"] = json!(shown.complete);
        v["records_shown"] = json!(report.records.len());
    }
    v
}

// ------------------------------------------------------------------ tests --

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(auth: Option<&str>) -> HeaderMap {
        let mut h = HeaderMap::new();
        if let Some(a) = auth {
            h.insert(header::AUTHORIZATION, a.parse().unwrap());
        }
        h
    }

    #[test]
    fn constant_time_eq_compares_whole_values() {
        assert!(constant_time_eq(b"secret-token", b"secret-token"));
        assert!(!constant_time_eq(b"secret-token", b"secret-tokeN"));
        assert!(!constant_time_eq(b"secret", b"secret-token"));
    }

    #[test]
    fn bearer_is_read_case_insensitively_and_trimmed() {
        assert_eq!(bearer(&headers(Some("Bearer abc"))), Some("abc"));
        assert_eq!(bearer(&headers(Some("bearer  abc "))), Some("abc"));
        assert_eq!(bearer(&headers(Some("Basic abc"))), None);
        assert_eq!(bearer(&headers(Some("Bearer "))), None);
        assert_eq!(bearer(&headers(None)), None);
    }

    /// No token configured is a closed door, not an open one.
    #[test]
    fn an_unset_token_disables_the_endpoint() {
        let m = McpState::new(None, 4);
        assert!(!m.enabled());
        let err = check_auth(&m, &headers(Some("Bearer anything"))).unwrap();
        assert_eq!(err.status(), StatusCode::SERVICE_UNAVAILABLE);
        let m = McpState::new(Some("   ".into()), 4);
        assert!(!m.enabled(), "a blank token is no token");
    }

    #[test]
    fn a_wrong_or_missing_token_is_401_with_a_challenge() {
        let m = McpState::new(Some("right".into()), 4);
        for h in [headers(None), headers(Some("Bearer wrong"))] {
            let err = check_auth(&m, &h).unwrap();
            assert_eq!(err.status(), StatusCode::UNAUTHORIZED);
            assert!(err.headers().contains_key(header::WWW_AUTHENTICATE));
        }
        assert!(check_auth(&m, &headers(Some("Bearer right"))).is_none());
    }

    #[test]
    fn initialize_echoes_a_known_version_and_offers_the_newest_otherwise() {
        let r = initialize(&json!({"protocolVersion": "2025-03-26"}));
        assert_eq!(r["protocolVersion"], "2025-03-26");
        let r = initialize(&json!({"protocolVersion": "1999-01-01"}));
        assert_eq!(r["protocolVersion"], PROTOCOL_VERSIONS[0]);
        assert_eq!(r["serverInfo"]["name"], "webscout");
        assert!(r["capabilities"]["tools"].is_object());
    }

    #[test]
    fn every_tool_has_a_schema_description_and_annotations() {
        let tools = tool_definitions();
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(
            names,
            [
                "search",
                "start_search",
                "get_search_result",
                "get_search_status",
                "cancel_search",
                "list_searches",
                "list_search_options"
            ]
        );
        for t in &tools {
            assert_eq!(t["inputSchema"]["type"], "object", "{}", t["name"]);
            assert!(t["description"].as_str().unwrap().len() > 40);
            assert!(t["annotations"].is_object());
        }
    }

    /// The UI's options are start_search arguments; `format` is not (it is
    /// chosen when reading), and expert knobs go through `options`.
    #[test]
    fn start_search_lifts_the_ui_options_to_arguments() {
        let tools = tool_definitions();
        let props = &tools[1]["inputSchema"]["properties"];
        assert_eq!(tools[1]["name"], "start_search");
        // `search` takes the same arguments plus how much detail to return.
        let search = &tools[0]["inputSchema"]["properties"];
        assert!(search.get("detail").is_some());
        assert!(search.get("preset").is_some());
        for name in [
            "query",
            "preset",
            "max_rounds",
            "no_enrich",
            "no_follow",
            "no_search_cache",
            "options",
        ] {
            assert!(props.get(name).is_some(), "missing {name}");
        }
        assert!(props.get("format").is_none());
        assert!(props.get("grounding_floor").is_none());
        assert_eq!(
            props["preset"]["enum"],
            json!(["quick", "standard", "thorough"])
        );
        assert!(props["max_rounds"]["anyOf"].is_array());
    }

    #[test]
    fn only_a_finished_search_can_be_followed_up() {
        use crate::thread::ParentRefusal as R;
        assert_eq!(refusal_for(Status::Running), Some(R::Running));
        assert_eq!(refusal_for(Status::Failed), Some(R::DidNotFinish));
        assert_eq!(refusal_for(Status::Cancelled), Some(R::DidNotFinish));
        assert_eq!(refusal_for(Status::Finished), None);
        assert_eq!(McpState::new(None, 4).parent_refusal("nope"), None);
    }

    #[test]
    fn search_and_start_search_take_a_follow_up_of_argument() {
        let tools = tool_definitions();
        for t in &tools[..2] {
            let p = &t["inputSchema"]["properties"]["follow_up_of"];
            assert_eq!(p["type"], "string", "{}", t["name"]);
            assert!(t["description"].as_str().unwrap().contains("follow_up_of"));
            assert!(t["inputSchema"]["properties"].get("academic").is_some());
            assert!(t["description"].as_str().unwrap().contains("academic"));
        }
        assert!(INSTRUCTIONS.contains("follow_up_of"));
        assert!(INSTRUCTIONS.contains("academic"));
    }

    /// An app state whose credentials go nowhere and which has no obscura,
    /// so `build_scout` fails: every case here stops before a run.
    fn app() -> Arc<AppState> {
        Arc::new(AppState::new(
            crate::config::Credentials {
                typesafe_key: "test-key".into(),
                typesafe_endpoint: "https://api.example/v1/systemone".into(),
                judge_model: "jev-latest".into(),
                llm_key: "test-key".into(),
                llm_endpoint: "https://api.example/v1/chat/completions".into(),
                llm_model: "test-model".into(),
                planner_model: "test-model".into(),
                extract_model: "test-model".into(),
                planner_endpoint: "https://api.example/v1/chat/completions".into(),
                planner_key: "test-key".into(),
                parallel_key: None,
                parallel_mode: "fast".into(),
                llm_zdr: true,
                openalex_key: None,
            },
            None,
            crate::config::SearchEngines::Auto,
            crate::llm::ThinkingControl::Off,
            crate::llm::ThinkingControl::Off,
            4,
        ))
    }

    fn launch_error(app: &Arc<AppState>, args: Value) -> String {
        let args = args.as_object().unwrap().clone();
        match launch(app, &args) {
            Ok(_) => panic!("expected a refusal"),
            Err(e) => e["content"][0]["text"].as_str().unwrap().to_string(),
        }
    }

    #[test]
    fn follow_up_of_is_validated_not_folded_into_options() {
        let app = app();
        let e = launch_error(
            &app,
            json!({"query": "and since when?", "follow_up_of": "gone-1"}),
        );
        assert!(
            e.contains("previous run gone-1 is no longer available"),
            "{e}"
        );
        assert!(!e.contains("unknown option"), "{e}");
        let e = launch_error(&app, json!({"query": "q", "follow_up_of": 7}));
        assert!(e.contains("follow_up_of must be"), "{e}");
        // A stored parent passes validation; the next step, building the
        // scout, is what fails in a test state.
        let r = crate::types::ScoutReport {
            query: "who is the DG?".into(),
            mission: Default::default(),
            outcome: crate::types::Outcome::Complete,
            records: vec![],
            answer: Some("X.".into()),
            evidence: vec![],
            sources: vec![],
            quarantined_sources: vec![],
            notes: vec![],
            stats: Default::default(),
            follow_up: None,
            run_date: None,
            papers: Default::default(),
            answer_fields: Vec::new(),
        };
        app.store_run("p1".into(), render_all(&r));
        let e = launch_error(&app, json!({"query": "since when?", "follow_up_of": "p1"}));
        assert!(e.contains("could not start the search"), "{e}");
    }

    #[test]
    fn total_cost_is_unknown_when_a_component_that_ran_did_not_report() {
        let mut u = UsageSnapshot {
            jev_cost_usd: 0.002,
            ..Default::default()
        };
        u.llm.requests = 1;
        u.llm.cost_usd = Some(0.0005);
        assert_eq!(total_cost(&u), Some(0.0025));
        u.planner.requests = 1;
        assert_eq!(total_cost(&u), None);
    }

    /// Each channel of a simple result is complete on its own: Claude Code
    /// reads only `structuredContent`, other clients only the text block.
    #[test]
    fn a_simple_result_carries_the_text_and_cost_in_both_channels() {
        let mut r = ScoutReport {
            query: "q".into(),
            mission: Default::default(),
            outcome: crate::types::Outcome::Partial,
            records: vec![],
            answer: Some("1. The website is https://ceesg.gal/ [1].".into()),
            evidence: vec![],
            sources: vec![],
            quarantined_sources: vec![],
            notes: vec![],
            stats: Default::default(),
            follow_up: None,
            run_date: None,
            papers: Default::default(),
            answer_fields: Vec::new(),
        };
        r.stats.jev_cost_usd = 0.0089;
        r.stats.elapsed_secs = 34.2;
        r.stats.openalex_usd = 0.01;
        let shown = shape(&r, None);
        let out = tool_simple(simple_json("abc-1", &shown));
        let sc = &out["structuredContent"];
        for k in [
            "request_id",
            "status",
            "outcome",
            "cost_usd",
            "elapsed_seconds",
            "text",
        ] {
            assert!(sc.get(k).is_some(), "{k} missing: {sc}");
        }
        assert_eq!(sc["cost_usd"], json!(0.0189));
        assert!(
            sc["answer_fields"].is_array(),
            "an answer run carries its fields"
        );
        assert_eq!(sc["outcome"], "partial");
        let text = sc["text"].as_str().unwrap();
        assert_eq!(out["content"][0]["text"].as_str().unwrap(), text);
        assert!(text.contains("https://ceesg.gal/"), "{text}");
        assert!(
            text.contains("(outcome partial · 34 s · $0.0189)"),
            "{text}"
        );
        assert!(text.contains("follow_up_of"), "{text}");
        // An unpriced slot that ran: no cost, and the footer says nothing false.
        r.stats.llm_requests = 2;
        let sc = simple_json("abc-1", &shape(&r, None));
        assert!(sc["cost_usd"].is_null());
        assert!(
            sc["text"]
                .as_str()
                .unwrap()
                .contains("(outcome partial · 34 s)")
        );
    }

    #[test]
    fn list_options_take_a_string_or_an_array() {
        let spec = catalogue()
            .into_iter()
            .flat_map(|g| g.options)
            .find(|o| o.name == "fields")
            .unwrap();
        let s = option_schema(&spec);
        assert_eq!(s["type"], json!(["string", "array"]));
        assert_eq!(s["items"]["type"], "string");
        let mut o = Map::new();
        o.insert("fields".into(), json!(["official_website", "email"]));
        join_list_options(&mut o);
        assert_eq!(o["fields"], "official_website,email");
        let opts = RunOptions::from_map(&o).unwrap();
        assert_eq!(opts.fields.unwrap(), ["official_website", "email"]);
        o.insert(
            "urls".into(),
            json!(["https://a.example/", "https://b.example/"]),
        );
        join_list_options(&mut o);
        let opts = RunOptions::from_map(&o).unwrap();
        assert_eq!(opts.urls, ["https://a.example/", "https://b.example/"]);
    }

    #[test]
    fn the_run_queue_is_fifo_with_positions() {
        let mut q: RunQueue<u32> = RunQueue::default();
        for (i, id) in ["a", "b", "c", "d"].iter().enumerate() {
            q.push(id, i as u32);
        }
        assert_eq!(q.position("c"), Some(3));
        assert_eq!(q.remove("b"), Some(1));
        assert_eq!(q.position("c"), Some(2), "positions only move up");
        assert_eq!(q.find_duplicate(|v| *v == 3), Some(3));
        assert_eq!(q.find_duplicate(|v| *v == 9), None);
        assert_eq!(q.pop_ready(3, 4), vec![0]);
        assert_eq!(q.pop_ready(4, 4), Vec::<u32>::new());
        assert_eq!(q.pop_ready(0, 4), vec![2, 3]);
        assert_eq!(q.len(), 0);
    }

    fn queue_app(max_running: usize, max_queued: usize) -> Arc<AppState> {
        let st = Arc::try_unwrap(app())
            .ok()
            .expect("sole owner")
            .with_mcp(None, max_running)
            .with_mcp_max_queued(max_queued);
        Arc::new(st)
    }

    /// A search held by the server without a scout: queued or marked running.
    fn fake_job(app: &Arc<AppState>, id: &str, query: &str, status: Status) -> Arc<Job> {
        let key = dedupe_key(query, &Map::new(), None);
        let job = Arc::new(Job::new(
            id,
            query,
            Map::new(),
            key,
            RunOptions::default(),
            None,
        ));
        app.mcp.insert(job.clone());
        match status {
            Status::Running => job.begin(),
            Status::Queued => app.mcp.pending().push(id, job.clone()),
            _ => {}
        }
        job
    }

    fn refusal_text(app: &Arc<AppState>, query: &str) -> String {
        launch_error(app, json!({ "query": query }))
    }

    #[test]
    fn a_full_queue_refuses_with_a_retry_hint() {
        let app = queue_app(1, 1);
        fake_job(&app, "r-1", "running one", Status::Running);
        fake_job(&app, "q-1", "queued one", Status::Queued);
        let e: Value = serde_json::from_str(&refusal_text(&app, "a third")).unwrap();
        assert_eq!(e["error"], "queue_full");
        assert_eq!(
            (e["queued"].as_u64(), e["max_queued"].as_u64()),
            (Some(1), Some(1))
        );
        assert_eq!(e["retry_after_seconds"], 60, "no finished run yet");
        app.mcp.note_duration(100_000);
        let e: Value = serde_json::from_str(&refusal_text(&app, "a third")).unwrap();
        assert_eq!(e["retry_after_seconds"], 100);
    }

    #[test]
    fn with_no_queue_a_free_slot_starts_and_a_full_house_refuses() {
        let app = queue_app(1, 0);
        // The test server cannot build a scout: the attempt to start is the
        // error, not a queue refusal.
        let e = refusal_text(&app, "first");
        assert!(e.contains("could not start the search"), "{e}");
        fake_job(&app, "r-1", "running one", Status::Running);
        assert!(refusal_text(&app, "second").contains("queue_full"));
    }

    #[test]
    fn an_identical_request_returns_the_search_already_queued_or_running() {
        let app = queue_app(1, 5);
        fake_job(&app, "r-1", "busy", Status::Running);
        fake_job(&app, "q-1", "same question", Status::Queued);
        let v = start_search(&app, json!({"query": "same question"}).as_object().unwrap());
        let sc = &v["structuredContent"];
        assert_eq!(sc["request_id"], "q-1");
        assert_eq!(sc["deduplicated"], true);
        assert_eq!(sc["status"], "queued");
        assert_eq!(sc["position"], 1);
        assert_eq!(sc["running"], 1);
        let v = start_search(&app, json!({"query": "busy"}).as_object().unwrap());
        assert_eq!(v["structuredContent"]["request_id"], "r-1");
        assert_eq!(v["structuredContent"]["deduplicated"], true);
    }

    #[test]
    fn cancelling_a_queued_search_costs_nothing_and_moves_the_others_up() {
        let app = queue_app(1, 5);
        fake_job(&app, "r-1", "busy", Status::Running);
        let a = fake_job(&app, "q-1", "first", Status::Queued);
        let b = fake_job(&app, "q-2", "second", Status::Queued);
        assert_eq!(app.mcp.position("q-2"), Some(2));
        let v = cancel(&app, &a);
        assert_eq!(v["structuredContent"]["status"], "cancelled");
        assert_eq!(v["structuredContent"]["cost_usd"], 0.0);
        assert_eq!(a.status(), Some(Status::Cancelled));
        assert_eq!(a.elapsed_ms(), 0, "it never started");
        assert_eq!(app.mcp.position("q-2"), Some(1));
        assert_eq!(b.status(), Some(Status::Queued));
        assert_eq!(
            refusal_for(Status::Queued),
            Some(crate::thread::ParentRefusal::Running)
        );
        let listed = list_searches(&app);
        let rows = listed["structuredContent"]["searches"]
            .as_array()
            .unwrap()
            .clone();
        let q2 = rows.iter().find(|r| r["request_id"] == "q-2").unwrap();
        assert_eq!(
            (q2["status"].as_str(), q2["position"].as_u64()),
            (Some("queued"), Some(1))
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_run_that_panics_frees_its_slot_for_the_next_search() {
        let app = queue_app(1, 5);
        let dead = fake_job(&app, "r-1", "will panic", Status::Running);
        let next = fake_job(&app, "q-1", "waiting", Status::Queued);
        let (_tx, rx) = tokio::sync::mpsc::channel(4);
        spawn_run(&app, dead.clone(), async { panic!("run blew up") }, rx);
        // Generous: the whole suite shares the machine's threads.
        let mut done = dead.done.subscribe();
        tokio::time::timeout(Duration::from_secs(30), done.wait_for(|d| *d))
            .await
            .expect("settled")
            .unwrap();
        assert_eq!(dead.status(), Some(Status::Failed));
        let err = dead.state.lock().unwrap().error.clone();
        assert_eq!(err.as_deref(), Some("the run ended unexpectedly"));
        // The freed slot went to the queued search (whose scout the test
        // server cannot build, so it fails to start rather than wait).
        let mut done = next.done.subscribe();
        tokio::time::timeout(Duration::from_secs(30), done.wait_for(|d| *d))
            .await
            .expect("dispatched")
            .unwrap();
        assert_eq!(app.mcp.position("q-1"), None);
        assert_eq!(next.status(), Some(Status::Failed));
    }

    /// `watch::Sender::send` drops the value when nobody listens: a waiter
    /// that subscribed after the settle waited out its whole timeout.
    #[tokio::test]
    async fn a_waiter_that_subscribes_after_the_settle_does_not_wait() {
        let app = queue_app(1, 5);
        let job = fake_job(&app, "r-1", "settled before anyone waited", Status::Running);
        assert!(job.settle(|s| s.status = Status::Failed));
        let mut done = job.done.subscribe();
        tokio::time::timeout(Duration::from_millis(200), done.wait_for(|d| *d))
            .await
            .expect("seen at once")
            .unwrap();
        let queued = fake_job(&app, "q-1", "started before anyone waited", Status::Queued);
        queued.begin();
        let mut begun = queued.begun.subscribe();
        tokio::time::timeout(Duration::from_millis(200), begun.wait_for(|b| *b))
            .await
            .expect("seen at once")
            .unwrap();
    }

    #[test]
    fn a_finished_search_survives_a_long_queue() {
        let app = queue_app(1, 500);
        let done = fake_job(&app, "f-1", "finished", Status::Running);
        assert!(done.settle(|s| s.status = Status::Finished));
        for i in 0..MAX_JOBS + 5 {
            fake_job(
                &app,
                &format!("q-{i}"),
                &format!("waiting {i}"),
                Status::Queued,
            );
        }
        assert!(
            app.mcp.find("f-1").is_some(),
            "only finished searches count"
        );
        assert!(app.mcp.find("q-0").is_some());
    }

    #[tokio::test]
    async fn a_cancel_before_the_first_poll_still_frees_the_slot() {
        let app = queue_app(1, 5);
        let run = fake_job(&app, "r-1", "cancelled at once", Status::Running);
        let next = fake_job(&app, "q-1", "waiting", Status::Queued);
        let (_tx, rx) = tokio::sync::mpsc::channel(4);
        // Current-thread runtime: the task is spawned but not polled yet.
        spawn_run(&app, run.clone(), std::future::pending(), rx);
        let v = cancel(&app, &run);
        assert_eq!(v["structuredContent"]["status"], "cancelled");
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_ne!(
            next.status(),
            Some(Status::Queued),
            "the freed slot went to the queue"
        );
    }

    #[test]
    fn an_unknown_id_from_before_a_restart_may_have_been_lost() {
        let started = 0x1000u128;
        let m = unknown_id_message("ff-1", started);
        assert!(m.contains("restarted after it was issued"), "{m}");
        let m = unknown_id_message("2000-1", started);
        assert!(m.contains("No search with request_id"), "{m}");
        assert!(unknown_id_message("junk", started).contains("No search"));
    }

    /// A list returns what was asked for, 50 when nothing was, all on 0.
    #[test]
    fn row_limit_follows_the_request() {
        let with = |v: Value| {
            let mut a = Map::new();
            a.insert("limit".into(), v);
            a
        };
        assert_eq!(row_limit(&Map::new(), Some(8)), Some(8));
        assert_eq!(row_limit(&Map::new(), None), Some(DEFAULT_ROW_LIMIT));
        assert_eq!(row_limit(&with(json!(0)), Some(8)), None);
        assert_eq!(row_limit(&with(json!(3)), Some(8)), Some(3));
        assert_eq!(row_limit(&with(json!("20")), None), Some(20));
    }

    #[test]
    fn wait_is_clamped_and_defaults() {
        let m = |v: Value| {
            let mut a = Map::new();
            a.insert("wait_seconds".into(), v);
            parse_wait(&a)
        };
        assert_eq!(parse_wait(&Map::new()), DEFAULT_WAIT_SECS);
        assert_eq!(m(json!(500)), MAX_WAIT_SECS);
        assert_eq!(m(json!(-3)), 0);
        assert_eq!(m(json!("7")), 7);
    }

    #[test]
    fn a_finished_result_text_names_its_request_id() {
        let hint = follow_up_hint("abc-1");
        assert!(hint.contains("request_id abc-1"), "{hint}");
        assert!(hint.contains("follow_up_of"), "{hint}");
    }
}
