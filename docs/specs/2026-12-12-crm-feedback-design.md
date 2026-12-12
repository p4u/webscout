# CRM feedback (webscout as a lead-discovery companion): design

Status: audited (spec audit 2026-12-12: APPROVE WITH CHANGES, F1-F21 folded in)   Class: architectural
Owner decisions so far (2026-12-12): run in parallel with academic mode, using subagents. Controller
rulings A (answer path), B (lists) and C (edge) are binding and folded in below.
Controller rulings on the spec audit (2026-12-12; the owner may override any of them):
- Every finding F1-F21 is accepted and its Change text applied, kept as one design.
- F5: `allow_estimates` defaults to **true**. Labelled estimates keep counting toward the target as
  they do today (no regression); `false` is the strict mode for callers who want it.
- F12: the automatic type gate has an off switch, option `type_check` (Boolean, default true), and
  its three wiring errors are fixed as the audit says. It ships default-on only if the release
  measurement in AC2 shows no reference list losing ≥ 10% of its complete rows; otherwise it ships
  default-off with a note in `results.md`.
- F2: MCP `simple` keeps its prose usable for clients that forward only `structuredContent`: the
  full simple text is a field of `structuredContent` and also the text block.

Owner decisions pending: a Cloudflare WAF skip rule for non-browser user agents on the vocdoni.net
zone (outward change to a shared zone; see C). Not in scope here.

Inputs: `.delivery/2026-12-12-crm-feedback/diagnosis-answers.md` and `diagnosis-list.md` (root
causes), `progress.md`, the run reports in `runs/` and `local/`, and the audit
`.delivery/2026-12-12-crm-feedback/audit-spec.md`. Run ids are cited by suffix
(`-8` = `18f07b81324f2b9b-8`). Line numbers are against `main` at d22c827. Academic mode
(`docs/plans/2026-12-12-academic-mode-plan.md`) merges first and this branch is rebased on it; every
`src/scout.rs` line then shifts by 200-570, so **symbols, not line numbers, are authoritative**.

## Problem
A CRM agent used webscout over MCP for nine profile questions ("For X: official website, contact
email, members, how the board is elected, current mandate, next election, next assembly") and one
lead list ("10 col·legis professionals in Catalonia that will hold Junta de Govern elections in
2027"). Measured from the reports:

- **The website is never judged.** Every profile run has `mission.entity_field =
  "official_website"`: `pick_entity_field` (`src/types.rs:228-238`) falls back to the first field
  when none is in `Mission::ENTITY_NAMES` (`src/types.rs:214`), and `answer_parts`
  (`src/scout.rs:3416-3429`) removes the entity field from the parts. The website gets no
  `part{i}`/`derive{i}` noul in `assess` (`src/scout.rs:9846`), no reserved slot in
  `select_evidence` (`src/scout.rs:4335`), never counts toward stopping and never reaches the
  planner as missing.
- **Answers are prose only, in a random shape.** `ScoutReport.answer` (`src/types.rs:978`) is the
  only output; per-part verdicts become notes (`src/scout.rs:9242-9264`). The writer chose a table
  (-8, -a), a numbered list (-4…-7) or bullets (-9). Field names drift between identical requests
  (`contact_email` in -5/-7/-c vs `general_contact_email`; `member_count` in -c vs
  `number_of_members`), so a CRM keyed on `mission.fields` breaks.
- **Broken tables.** -8 opens `| Requested information | Answer | [unsupported]` above `|---|---|`:
  `split_claims` (`src/scout.rs:3956`) checks the header row as a claim, `is_meta_claim`
  (`src/scout.rs:3940-3954`) exempts gap statements only when uncited ("**Not found in the
  sources.** [8][10][11]" is cited), and `mark_unsupported` (`src/scout.rs:4188`) appends after the
  closing `|`. -a's "Not found in the supplied sources" matches no `GAP_MARKERS` entry
  (`src/scout.rs:3923`).
- **Process commentary.** -4 opens "Using the supplied latest dated statement, the AIPC listing was
  modified on 11 December 2026": the recency note (`src/scout.rs:9163-9174`) tells the writer to
  "date the answer with what passage [1] establishes".
- **Website on another brand's domain (-7).** sistarcohabitatge.com for "Vacaciones Permanentes
  S.Coop.V": probably right (the site says the cooperative was created in 2020), but nothing checked
  it and nothing told the reader. Entity binding exists only on enrichment.
- **Slow quick run (-f 150 s, -9 156 s).** -f spent 140,025 ms in one "5 fetch pages" call
  (`stats.stage_ms`). A `.pdf` URL whose plain-HTTP read failed (client timeout 20 s,
  `src/api.rs:1433`) goes to `Obscura::fetch_many`, which fetches PDFs **sequentially before
  anything else** (`src/browser.rs:317-321`) through `fetch_pdf_bytes`: 2 attempts × (45 s page
  timeout, `src/config.rs:675`, + 15 s) (`src/browser.rs:428-466`). `pdf_text`
  (`src/browser.rs:165`), `html_to_text` (`:1244`) and `decode_html` (`:1756`) run on tokio
  workers; there is no `spawn_blocking` in `browser.rs`.
- **Legal text not reached.** Answer pages are screened through `head_and_tail`
  (`src/scout.rs:952`) with a cap of 7 chunks (`src/config.rs:671`); a statute in the middle of a
  long PDF is never screened. `site_link_candidates` drops off-site links (`src/scout.rs:2923`,
  `same_site` at `:2911`), so a bocm.es/BOE link on the organisation's site is never offered. The
  HTTP API cannot pin URLs (`src/api.rs:1450-1452`).
- **Unknown organisations end empty (-c/-d/-e).** Answer triage uses the whole multi-part question
  as its goal (`src/scout.rs:10075`); -c read 0 pages in 3 rounds and ended at the
  `evidence.is_empty()` branch (`src/scout.rs:9195`). -f, asking "What is Voliaks?", found 4 pages.
- **No total cost in the simple result.** The total exists only in MCP `cost_json().total_usd`
  (`src/mcp.rs:1063-1085`, `full` only); `simple` is plain text (`tool_text`, `src/mcp.rs:715`).
  A second copy of the rule lives in `total_cost_usd` (`src/main.rs:822`).
- **No queue.** `launch` refuses when `running >= max_running` (`src/mcp.rs:866-871`;
  `DEFAULT_MAX_RUNNING = 4`, `:61`), so a 500-row backfill must retry by hand.
- **The lead list (-11)**: partial, 21 rounds, 844 s, $0.83, 419 records, **0 complete**, 1,215
  enrichment searches. The local baseline without the election criterion (`lead_simple.json`):
  complete, 3 rounds, 184 s, $0.35, 16 complete. In -11:
  - 207 rows came from an *associations* directory and 44 from the register of *societats
    professionals* (SLP/SCP companies, whose registration dates were extracted as
    `election_year`). Nothing asks whether a record *is* the entity type: `ground_records`
    (`src/scout.rs:8368`) asks presence, association and the mission constraints only. In the
    baseline, ≥ 245 of 608 rows are person names (petition signatories).
  - `enrich_order` (`src/scout.rs:264`) sorts by fewest missing fields, so the SLP rows (two
    fields short) captured the queue; pairs are emitted in `mission.fields` order
    (`src/scout.rs:13266-13322`), so contact data was bought before the fact that decides whether
    a row qualifies. No row got an enriched `election_year`.
  - The constraint "will hold elections in 2027" stayed `not_addressed` on every row; the harvest
    has no record-level derivation (the answer path's `derive{i}` has no harvest analogue).
  - `plateau_stop` (`src/scout.rs:2176`) needs `untried == 0`; with 419 rows × 4 value fields it
    never fired. Discovery dried up at round 7, enrichment-only rounds ran to 21.
  - Ties in the final sort (`src/scout.rs:7233-7248`, complete-first then grounding) fall back to
    `BTreeMap` key order, so name-only associations precede col·legis one field short of complete.
  - 412 of 420 rows ended with no website, and all 23 rows that had one got it from enrichment, so
    the own-site read (`own_site_pages`, which needs `record_homepage`) almost never fired.
- **Edge**: Cloudflare in front of the deployment returns 403 to the user agent `Python-urllib/3.12`
  on `/api/health` and `/mcp` (reproduced 2026-12-12; python-requests, curl and browsers pass).

## Goals
1. Every requested answer field has a Jev verdict, the website included.
2. Answer runs return structured, stably named fields (`answer_fields`) whose status is Jev's,
   in the NDJSON result, MCP `full` and MCP `simple` (`structuredContent`, which also carries the
   full simple text, so a client reading either channel alone gets the whole result).
3. MCP accepts work beyond its running capacity into a bounded FIFO queue and reports it.
4. Answer prose is a clean numbered list with no process commentary and no broken tables.
5. A website on a domain that does not carry the subject's name is checked and explained, never
   silently dropped.
6. No plain-HTTP or PDF fetch on the answer path outlives a fixed deadline, and no browser page
   outlives its page timeout; slow URLs are named in the log.
7. Open parts of legal questions can reach documents past the chunk cap and off the subject's site;
   callers can pin URLs over the API and MCP.
8. A run that would end empty on a known subject says at least what the subject is (`partial`).
9. The metered cost of a run (Jev + LLM + OpenAlex; search and page-reader API charges are not
   metered) is in `Stats` and at the top level of MCP `simple`.
10. List runs keep only items of the requested type (switchable, `type_check`), enrich the fact
    that decides each hard criterion first, return labelled estimates for time criteria (counted
    by default, strict on request), warn early when a criterion is unverifiable, and order rows by
    one shared ranking.
11. The design composes with academic mode, which merges first (shared functions named, additive
    serde, no option clash); academic's tests and battery pass unchanged after the rebase (AC6).

## Non-goals
- Per-token MCP fairness, per-token limits and `WEBSCOUT_MCP_TOKENS` (deferred, YAGNI). One shared
  semaphore for UI and MCP runs (UI runs keep `ui_in_flight`, `src/api.rs:1264`). Persisting the
  queue across restarts.
- A per-hit "about the subject" triage noul on the answer path (diagnosis #8 "later option").
- A `criterion_unreachable` steer noul or any code-side stop: the stop stays Jev's `steer` verdict
  (controller ruling B).
- Teaching discovery extraction each field's meaning (diagnosis-list §3e): the type gate removes
  the SLP rows that carried the bogus dates; revisit only if bogus values survive it.
- UI panels for `answer_fields` (the UI keeps rendering `body`; the field table is in JSON/CSV).
- The Cloudflare WAF rule (owner decision, see C).
- Metering the search and page-reader APIs (Parallel, Jina) in `cost_usd`.

## Current state
Answer path. `parse_mission` sets `entity_field = Mission::pick_entity_field(&fields)`
(`src/scout.rs:5560`, again in `reparse_mission` at `:5990`) and passes it to `guard_fields`
(`:5566`, `:5993`), which always keeps that field (`:3308`). `answer_parts` drops the entity field,
or the first field when `entity_field` is empty (`:3417-3421`). `assess` asks `part{i}`,
`derive{i}`, `answered`, `conflict` in one request (`:9846-9886`); `answer_verdict`
(`:9897-9935`) keeps only names (`missing`, `derived`) in `AnswerVerdict` (`:3598`). The final
verdict is computed at `:9205` (re-asked at `:9227` after the equivalent-term step). Per-claim
marking runs at `:9436-9474`; outcome rules follow to `:9590`; `report.answer` is set at `:9599`.
`synthesize` (`:9966`) carries no format instruction. `pick_most_recent` is at `:9760`.
`verify_claims` sends the whole evidence as state (`:9660-9662, 9706-9711`) with the yes-criterion
`CLAIM_SUPPORTED` (`:4150-4154`). Entity binding: `typesafe::entity_binding(entity, topic,
subject_ref)` (`src/typesafe.rs:155`), `binding_gate` (`src/scout.rs:1844`), page head
`PAGE_HEAD_CHARS = 1_200` (`:2828`), `registrable_domain` (`:2048`). Pinned URLs:
`Scout.seed_urls` (`:4807`), validated by `validate_seed_urls` (a prefix check, `:8748`), read as
the whole evidence base at `:8866-8897`; CLI only (`src/main.rs:702`). Site walk:
`walk_official_site` (`:10696`), `MAX_SITE_WALKS = 2` (`:2840`); `site_link_candidates` is shared
with `own_site_pages` (`:10559`). Query planner: `plan_queries` (`:11706`, `STILL MISSING` at
`:11756`).

Fetch. `Fetcher::fetch_many` (`src/browser.rs:1092`) tries plain HTTP with `buffer_unordered`, then
hands misses to `backend.fetch_many`; `Obscura::fetch_many` (`:308`) partitions PDFs (`is_pdf_url`,
`:531`) and awaits them one by one; HTTP PDFs over `MAX_HTTP_PDF_BYTES` (40 MiB, `:1238`) miss.
`Obscura::scrape` is one subprocess whose JSON is parsed only when it exits (`:468-521`). The
plain-HTTP client is built without a redirect policy (`:892-900`).

MCP. `McpState { token, max_running, jobs }` (`src/mcp.rs:105`); `Status::{Running, Finished,
Failed, Cancelled}` (`:177`); `Job.scout: Arc<Scout>` built in `launch` before insert (`:874-878`);
`insert` evicts only non-running jobs past `MAX_JOBS = 100` (`:153-166`); `settle` (`:266`,
accepts only `Running`); `refusal_for` (`:186`); `get_search_result` falls back to
`<data dir>/reports` for unknown ids (`:1145-1167`); `shape` re-sorts records complete-first
(`:1276-1295`); `full_json` (`:1332`); `tool_json` puts the same JSON in both channels
(`:715-723`). Options come from `catalogue()` (`src/api.rs:458`), parsed by
`RunOptions::from_map` (`:882`) into `RunOptions` (`:745`); kinds are
Integer/Number/Boolean/Enum/String (`:278`). The NDJSON `result` object is `result_json`
(`:1535-1563`).

Lists. `run()` enters the harvest branch at `src/scout.rs:4964`; `judge_listability` (`:5778`)
asks `l{i}`, `s{i}` and `core` built by `listability_questions` (`:1060`). `ground_records`
(`:8368`) asks `c{i}_{j}` five-way choices (`:8570-8580`, `constraint_evidence_question` at
`:1596`) and page-level `p{j}` rescue nouls (`:8591`), capped at `GROUNDING_MAX_QUESTIONS = 100`
(`:978`). `count_enrichable`/`count_untried` (`:680`, `:697`) share `count_pairs_below`, which
re-states `enrich_round`'s three pair rules (`:13266-13322`) by hand. `own_site_pages` (`:10509`)
fires only after an empty first attempt and skips a pair with no homepage (`record_homepage`,
`:425-441`). `recheck_constraints_after_enrich` (`:14387`) asks `r{n}` choices over inlined facts
in batches of `RECHECK_MAX_QUESTIONS = 48` (`:2831`) and applies `apply_enrich_recheck` (`:1652`).
The final re-check runs at `:7201-7225`. `ConstraintVerdict` (`src/types.rs:402`) has six values,
`is_satisfied` = `Supports` only; `merge_constraint_status` (`:529`). `is_complete`
(`src/scout.rs:12198`) and `record_status` (`:12232`) are mirrors. Record ordering exists three
times: `src/scout.rs:7239`, `src/mcp.rs:1287`, `src/thread.rs:359`. `AUTO_MIN_ROUNDS = 4`
(`src/scout.rs:2160`); `steer` (`:11296`); `steer_stop_overridden` (`:14576`). `Stats`
(`src/types.rs:796`), `ScoutReport` (`:964`); `elapsed_secs` is set at `src/scout.rs:5059`.

Academic mode (merged first; symbols from its plan and `patches/task-1..9`). `judge_paper_list` is
its own Jev request before the enrich templates, and `fold_paper_fields` rewrites `mission.fields`
(task 7); the final sort's comparator gains a citations branch in place (task 7); `is_complete`
also refuses unresolved or retraction-unknown papers (task 7); `Record.paper: Option<PaperMeta>`,
`Mission.academic`, `Mission.paper_list`, `Stats.openalex_usd` (task 1, set in task 4);
`citations_in(text) -> Vec<usize>` (task 6); option `academic`.

## Design

### A0. The website is a judged part (prerequisite)
- `answer_parts` drops a field only when it equals a non-empty `mission.entity_field` **and** that
  field is in `Mission::ENTITY_NAMES`; it never falls back to the first field. This is the
  load-bearing change and also fixes carried missions (follow-ups).
- `parse_mission` and `reparse_mission`, for `MissionKind::Answer`: `mission.entity_field` is the
  picked field only when it is in `ENTITY_NAMES`, else `""`. `guard_fields` still receives the
  picked field (so the first field stays protected exactly as today). Harvests are unchanged.
- A mission with exactly one field keeps zero parts (the question is that field and the holistic
  `answered` noul judges it, as today); `structure_answer` reports that field with `p` =
  `answered`. Missions with two or more fields follow the rule above, so
  `[predecessor, headquarters_address]` gains `predecessor` as a judged part.
- The ElGamal shape `[name, publication_date, url]` keeps two parts. Every profile question gains
  one part (the website): loops may run one more round when the website is not yet found. That is
  intended.

### A1. Structured answer fields
Types (`src/types.rs`):
```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldStatus { Found, Estimated, NotFound, Unverified }

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnswerField {
    pub field: String,              // exactly as in mission.fields
    pub value: Option<String>,      // null unless status is found/estimated/unverified
    pub status: FieldStatus,
    pub estimated: bool,            // status == Estimated
    pub source_url: Option<String>, // evidence[sources[0]-1].url (URL fields: see below)
    pub sources: Vec<usize>,        // 1-based indices into evidence, the [n] on the value
    pub support: Option<f64>,       // Jev value check fv{i}; None when not asked or failed
}
```
`ScoutReport.answer_fields: Vec<AnswerField>` with `#[serde(default, skip_serializing_if =
"Vec::is_empty")]`. `records` is not reused (it means harvest rows).

Production, `Scout::structure_answer(mission, answer, evidence, verdict) -> Vec<AnswerField>`,
called in `run_answer` after per-claim marking and the outcome rules, before `report.answer` is
set (`src/scout.rs:9599`):
1. **LLM writes** (the extract model, one schema call, `Ask::timeout(SMALL_CALL_TIMEOUT)`): "From
   ANSWER, for each FIELD copy the value exactly as written; null when the answer says it was not
   found; `absent: true` when the answer states that the thing does not exist." Input: our own
   final prose with the ` [unsupported]` markers removed, plus `answer_parts` (the website now
   included), never web text. An estimate's label comes through verbatim. Code then keeps a value
   only if it occurs verbatim in that answer (markdown emphasis and citations stripped); otherwise
   the field is treated as having no value. Values are capped at `EXTRACT_VALUE_MAX`. `sources`
   are parsed in code from the citations that follow the value (or the absence sentence) in the
   answer, with academic's `citations_in` extended to ranges ("[1–4]"), and dropped when outside
   `1..=evidence.len()`.
2. **Jev decides**: one batched request, one noul `fv{i}` per kept value; state = the whole
   evidence, exactly as `verify_claims` builds it. Question: "Does the evidence state that the
   {field words} of the subject is {value}?", with the yes-criterion `CLAIM_SUPPORTED` (an item's
   own `source` counts as proof of its own address; a labelled estimate whose inputs are in the
   evidence counts). For a field in `derived` the wording adds "…or give the facts it is worked out
   from by simple date or arithmetic reasoning", as `answer_derivable_question`
   (`src/scout.rs:3511`) does.
3. **Status is a pure function** `field_status(p, derived, missing, value_present, absent,
   in_unsupported_claim, s, claim_floor) -> FieldStatus`, where `p`/`d` come from the last
   `assess` (`AnswerVerdict` gains `parts: Vec<PartVerdict { field, stated: Option<f64>,
   derivable: Option<f64> }>` beside the name lists; a single-field mission uses `answered`) and
   `s = fv{i}`:
   | Condition (first match wins) | Status | Value |
   |---|---|---|
   | field in `missing` | `not_found` | null (forced) |
   | answer states the field's absence (`absent`), `p ≥ 0.7` | `not_found` | null; `sources` kept |
   | no value written and field not in `missing` | `unverified` | null |
   | the value sits in a claim marked unsupported | `unverified` | as written |
   | field in `derived`, `s ≥ claim_floor` | `estimated` | as written |
   | `p ≥ 0.7`, `s ≥ claim_floor` | `found` | as written |
   | anything else (s low, NaN, ask failed, verdict missing) | `unverified` | as written |
   Clients treat `unverified` as `not_found`; it is kept separate so a failed guard neither reads
   as an answer nor silently erases one. A stated absence reported `not_found` gets the note "the
   source states that {field words} does not exist".
4. `source_url` = `evidence[sources[0]-1].url`; for a URL-kind field (`cands::kind_for_field`) the
   cited passage whose `url` equals the value, when one is cited.
- A `Complete` outcome with any field `unverified` becomes `Partial` with a note naming the fields.
- An LLM failure yields every part as `unverified` with null values and a note; never an error.
- Surfaces: JSON export (automatic); NDJSON `result` gains `"answer_fields"` (`result_json`,
  `src/api.rs:1535`); MCP `full_json` gains `"answer_fields"`; MCP `simple` carries them in
  `structuredContent` (A9); CSV for an answer run is `field,value,status,estimated,source_url,
  support` (today it is an empty header). Key name `answer_fields` everywhere, distinct from
  `mission.fields` and from the `fields` option.
- **Field pinning**: catalogue option `fields` (String kind, basic group): comma-separated
  snake_case names, ≤ 20 names, each `^[a-z][a-z0-9_]{0,63}$`, else a 400 / tool error. Carried in
  `RunOptions.fields: Option<Vec<String>>` into `Scout.pinned_fields`. When set, the parse prompt
  is given "FIELDS (fixed by the caller; use exactly these names, in this order)". The Jev parse
  audit runs on the parse **before** pinning (its yes-criterion is "fields match what the request
  asks for", so pinned names the request does not use must not trigger a re-parse). Code then sets
  `mission.fields` to the pinned list, in both parse paths, without `guard_fields` (the caller
  asked for them). The harvest identity rule (`needs_identity_field`) still prepends `name`; on a
  harvest, a field the parse created for a hard criterion is kept after the pinned ones; academic
  mode's paper-list rewrite (`fold_paper_fields`) runs after and wins for paper lists. A follow-up
  inherits the parent's pinned list unless it sets its own. `option_schema` declares `fields` and
  `urls` as `{"type":["string","array"],"items":{"type":"string"}}`; MCP `launch` joins an array,
  as it coerces `max_rounds` today.

### A3. MCP queue
- `Status::Queued` (`"queued"`). `McpState` gains `pending: Mutex<VecDeque<Arc<Job>>>` and
  `max_queued` (`WEBSCOUT_MCP_MAX_QUEUED` / `--mcp-max-queued`, default `MCP_QUEUE_MAX = 1000`).
- `Job.scout` becomes `OnceLock<Arc<Scout>>`; `Job` keeps the validated `RunOptions` and the
  `ThreadContext` until dispatch; `JobState` gains `queued_at: Instant` and `started:
  Option<Instant>`. `usage()` and `cancel` read zero usage while no scout exists; a never-started
  job reports `elapsed_seconds: 0`. Options and `follow_up_of` are validated at enqueue, so a bad
  request fails immediately.
- `launch` inserts the job, enqueues it and calls `dispatch`. `queue_full` is returned only when no
  running slot is free and `pending.len() >= max_queued`; `max_queued = 0` therefore means today's
  behaviour (a free slot starts the run; a full house refuses). The tool error is
  `{"error":"queue_full","queued":N,"max_queued":M,"retry_after_seconds":S}` with
  `S = queued ÷ max_running × the median duration of the last 20 finished runs` (60 s when
  unknown), and nothing is inserted.
- **Deduplication**: a `start_search`/`search` whose query, options and `follow_up_of` equal those
  of a queued or running job returns that job with `deduplicated: true` and starts nothing. A
  client looping on `start_search` therefore cannot fan out into hundreds of paid runs.
- `McpState::dispatch(app)`: takes `pending` (lock order `pending` → `jobs` → `job.state`), and
  while `running() < max_running` pops the front, builds its scout (`build_scout`; a failure
  settles the job `failed`), marks it `Running`, begins its `RunRecord`; releases the lock; spawns
  the runs outside it. Called after every enqueue and after every settle (finished, failed,
  cancelled) by the code that settled. Settling never holds `pending`.
- **Run guard**: the spawned run holds a guard whose `Drop` settles a still-running job as `failed`
  (`the run ended unexpectedly`) and calls `dispatch`, so a panic or abort frees the slot and the
  queue keeps draining.
- `settle` accepts `Queued` and `Running`. `insert` never evicts a queued or running job; only
  finished ones count against `MAX_JOBS`.
- Reporting: `start_search`/`search` on a queued job return `{request_id, status:"queued",
  position, queued_ahead, running, max_running, next:"Queued behind N searches. Treat queued as
  running: call get_search_result with this request_id; it waits for the search to start or
  finish."}`. `position` is the 1-based index in `pending`, recomputed on every read.
  `get_search_result` on a queued job waits up to `wait_seconds` on `done` or a new `started`
  watch and returns the same object. `get_search_status` and `list_searches` show `queued` and
  `position`. `cancel_search` on a queued job removes it from `pending`, settles it `cancelled`
  with zero cost and logs nothing to `runs.jsonl` (it never ran). `refusal_for(Queued)` is
  `ParentRefusal::Running`. `INSTRUCTIONS` (`src/mcp.rs:86`) gains "status queued: treat as
  running".
- Restart: an unknown id that is not on disk and whose clock prefix (`format_run_id`,
  `src/api.rs:195`) predates this process's start returns "This id is not known to this server,
  which restarted after it was issued. If the search had not finished it was lost; start it
  again." Other unknown ids keep today's message.
- The queue logic is a plain struct (`RunQueue`) with pure methods (`push`, `position`,
  `remove`, `pop_ready(running, max)`, `find_duplicate`) so it is unit-tested without a `Scout`.

### A4. Answer hygiene
- `split_claims`: skip a table row followed by a delimiter row (`|---|…`) and skip delimiter rows.
- `is_meta_claim`: strip citations first (one shared function, the `answer_admits_a_gap` regex
  widened to the citation grammar of academic's `citations_in`, ranges included), then apply the
  same rule (a gap marker, no digit, no `@`). `GAP_MARKERS` gains `not found in the supplied
  sources`, `not found in the provided sources`, `not stated in the supplied sources`, `not stated
  in the provided sources`. A marker must name the sources: "Acme is not found in the member list
  [1]" is a resolved negative, a claim about the world, and stays checked.
- `mark_unsupported`: when the claim's line starts with `|`, insert the marker before the line's
  last `|`.
- `synthesize`: for missions with ≥ 2 parts, "Answer as a numbered list, one item per requested
  part, in the order asked; no tables." For all: "Begin with the answer itself; never describe how
  the sources were chosen or weighed."
- Recency note reworded: "Passage [1] is the most recent statement about the subject: use it for
  what is current, and follow it where the passages disagree. Do not mention this ranking, and do
  not report a page's publication or modification date unless the question asks for it."

### A5. Website binding on the answer path
- **Code nominates**: for each answer field that names the subject's own site (URL-kind and its
  name contains `website`, `web`, `homepage`, `site` or `domain`) with a value, take
  `registrable_domain(host)` and compare its label with the subject's distinctive tokens (the
  mission anchors and the subject name: `normalize_entity` tokens, accents folded, stopwords and
  legal or type words such as "s.coop.v", "colegio", "col·legi", "associació", "asociación",
  "ilustre", "oficial" removed). Match = any token of ≥ 4 chars contained in the label, or the
  initials of the subject name (≥ 3 letters) equal to the label or contained in it (CEESG ↔
  ceesg.gal, COMB ↔ comb.cat, AIPC ↔ aipc.cat). Initials are taken over the full subject name with
  only stopwords removed, before type and legal words are dropped. No match = nominated mismatch
  (`{vacaciones, permanentes}` vs `sistarcohabitatge`). Pure function `domain_names_subject`.
  Other URL fields (`url`, `statutes_url`, `linkedin_url`, a paper `link`) are never nominated:
  they point at someone else's site by design.
- **Jev decides**: only for a nominated mismatch, one `typesafe::entity_binding` choice over the
  head (`PAGE_HEAD_CHARS`) of the cited passage's page for that URL (fetched only if no passage
  from it is in the evidence), with the subject as entity.
- **Consequence** (never a silent drop): `same` → status unchanged, note "The website's domain
  ({d}) does not contain the organisation's name; the site's own pages identify it as the
  organisation's site." `related`/`different` → status `unverified` (value kept), note "The website
  {d} appears to belong to a {related|different} organisation, not to {subject} itself", and a
  `Complete` outcome becomes `Partial`. `unresolved` or a failed ask → status unchanged, note "The
  website's domain ({d}) does not contain the organisation's name and its pages did not settle
  whose site it is."

### A6. Bounded fetches
- `fetch_pdf_bytes`: one attempt, capped at `PDF_FETCH_TIMEOUT = 30 s`. `Obscura::fetch_many`
  fetches its PDFs concurrently (at most `PDF_CONCURRENCY = 2` `obscura fetch` subprocesses) and
  joins them with the HTML scrape. These are separate processes, not concurrent jobs in one V8;
  the live re-runs (AC) check that rendering is unaffected. The fallback if not is
  `PDF_CONCURRENCY = 1` **and** the dumps run after the scrape.
- `try_http` reports why it missed (`HttpMiss::{Status, Challenge, Timeout, TooLarge, NotText}`).
  A PDF that missed with `Timeout` after its headers arrived or `TooLarge` is not sent to the
  browser (it would download the same slow file again); it is counted in `pages_timed_out`.
- **Deadlines on the answer path**: `Tunables::answer_fetch_deadline` (30 s) bounds the plain-HTTP
  stage and each PDF dump. The browser stage is not cancelled (`Obscura::scrape` parses its JSON
  only when the subprocess exits, so cancelling it loses every page already rendered): on the
  answer path it is called with a per-page timeout of 20 s and one URL per `scrape` call for
  batches of up to 3 URLs (larger batches as today), so a slow page costs itself only. Pages
  unread at the HTTP deadline go to the browser stage; pages the browser gives up on are logged and
  counted in `stats.pages_timed_out`. Harvest calls are unchanged.
- `pdf_text`, `html_to_text` and `decode_html` run under `tokio::task::spawn_blocking`; a join
  error (a panic in the parser) is a miss for that page.
- Every page that takes over 10 s is logged at `info` with its url, path (`http`, `render`,
  `pdf-dump`) and ms.

### A7. Reaching legal text
- **Deep read**: after round 1, while a part is open, up to 2 pages per run whose text exceeds the
  page's chunk cap and that are a document (a PDF, or text with ≥ 3 lines starting "Artículo",
  "Article" or "Art.") are re-screened, up to `harvest_max_chunks_per_page` chunks per page. Deep
  read screens every chunk of the page not yet screened (`head_and_tail` screens `0..cap-1` plus
  the last, so chunk `cap-1` is included). Candidate pages are the documents read this run,
  highest kept-passage support first, then longest; their text is kept in memory for this purpose
  (at most 2 pages). Each extra chunk gets the injection question plus only the open parts'
  literal `screen_part_question` nouls; failed injection = withheld, as everywhere. Added coverage,
  not a drop gate. Counted in `stats.deep_read_chunks`. It reads whatever `chunk_cap` returns for
  the page, so it composes with academic mode's per-mission cap.
- **Off-site documents in the site walk**: a new `offsite_document_candidates(pages, base, seen,
  cap = 5)` offers `walk_official_site` off-site links that end in `.pdf` or whose host is a
  gazette or register (`boe.es`, `bocm.es`, `dogc.gencat.cat`, `portaldogc.gencat.cat`,
  `boib.caib.es`, `bop.*`, `*.boletinoficial.*`, constant `GAZETTE_HOSTS`), judged by the same Jev
  link nouls against the open parts. `site_link_candidates` is unchanged (`own_site_pages` keeps
  it). These links are fetched through the host check below like every URL.
- **Gazette hint**: `plan_queries` gains "for statutes, bylaws or other legal text, include one
  query for the official gazette or register that publishes them". The LLM writes the query; the
  Jev query gate screens it.
- **Pinned URLs over API/MCP**: catalogue option `urls` (String kind, advanced group): up to 10
  http(s) URLs separated by whitespace or commas (MCP also accepts an array). Validated by
  `validate_seed_urls`. Behaviour is the CLI's: an answer's evidence base, a harvest's depth-1
  seeds.
- **Host check at fetch time**: `reject_internal_host(url)` parses with `url::Url` and refuses: no
  dot in the host, `localhost`, `*.local`, `*.internal`, `*.localhost`, and any IP (after the
  parser's normalisation, IPv4-mapped IPv6 included) that is loopback, private, link-local, CGNAT
  100.64.0.0/10, unique-local, multicast or unspecified. It is applied in `Fetcher::fetch_many` and
  `render_many` to every URL whatever its origin (pinned, searched, walked, off-site), and the
  plain-HTTP client uses a redirect policy that applies it to every hop. Refused URLs are counted
  in `stats.urls_refused` and named in a note.

### A8. Identity fallback
- When the answer loop ends with no evidence (just before `src/scout.rs:9195`), the mission has an
  anchor and two or more fields, no `seed_urls` were pinned, the run is not a follow-up answered
  from carried evidence and not `mission.academic`, run **one** identity round: a derived
  `Mission { kind: Answer, fields: [], simple: false, anchors, scope, query }` whose query is built
  in code: `What is {anchor}{ (scope)}? What kind of {entity_type or 'thing'} is it and what does
  it do?`, where `anchor` is the first anchor that is not a token of `scope`. The round searches
  that one string through `gather_passages`, screening and `assess` as usual.
- Evidence found → synthesize with the writer note "None of the requested details were found; say
  so in one line, then state only what the sources say the subject is." Report note: "Identity
  only: none of the requested profile fields were found." Every `answer_fields` entry is
  `not_found`. Outcome `partial` (a supported claim makes it at worst partial).
  `stats.identity_fallback = true`. No evidence → `empty` as today.

### A9. Cost
- One function `Stats::total_cost_usd(&self) -> Option<f64>` in `src/types.rs` (the rule of
  `src/main.rs:822`: `None` when a component that made requests reported no price), which also
  adds academic's `openalex_usd`; `main.rs` and MCP use it. MCP keeps a `UsageSnapshot` twin for
  running jobs, implemented by the same rule.
- `Stats.cost_usd: Option<f64>` (`#[serde(default)]`), set once beside `elapsed_secs`
  (`src/scout.rs:5059`). It reaches the JSON report and NDJSON `result.stats` unchanged.
  `cost_usd` is Jev + LLM (+ OpenAlex) spend; search and page-reader API charges (Parallel, Jina)
  are not metered, and README and the option text say so.
- MCP `full_json` adds top-level `"cost_usd"` (keeps `cost.total_usd`).
- MCP `simple`: `structuredContent` is `{request_id, status, outcome, cost_usd, elapsed_seconds,
  text, answer_fields}` where `text` is the complete simple text (answer prose or the cut table,
  with the footer `(outcome partial · 34 s · $0.0189)` and the follow-up hint) and `answer_fields`
  is omitted on list runs. The text block stays that same text. Each channel is complete on its
  own; neither is a summary of the other (Claude Code forwards only `structuredContent` when both
  are present; LangChain and the OpenAI Responses API forward only `content`).

### B1. Type constraint
- `Mission.type_constraint: Option<usize>` (`#[serde(default, skip_serializing_if =
  "Option::is_none")]`). In the harvest branch of `run()` (before `judge_listability`), when
  `Tunables::type_check` is on and `entity_type` is non-empty: if an existing constraint already
  states the type (code check: its stemmed content words ⊇ the entity type's stemmed content
  words, so "is a professional college" matches "professional colleges"), its index is recorded as
  `type_constraint`; otherwise code appends the constraint `is one of the {entity_type}` with the
  code-built gloss `the item is itself one of the {entity_type} the request asks for, not a
  different kind of thing that appears on the same page (a signatory, a sponsor, a parent or
  member body of another kind, a section heading)` and records its index. The gloss names no fixed
  kinds, so lists of researchers or companies are not told their items are "not a person" or "not
  a company". Carried missions (follow-ups) keep `type_constraint` as stored. Constraint order is
  otherwise unchanged, so `c{i}_{j}` ids keep their meaning.
- It is checked by the existing five-way `c{i}_{j}` choice in `ground_records` and by the `p{j}`
  page rescue only. The type index is **not** asked in `recheck_constraints_after_enrich`: there
  the facts are a name and a website, weaker evidence of type than the listing page, and in the
  fact re-check `contradicts` always wins. Consequences: `contradicts` excludes the row, counted in
  `stats.type_excluded` (in addition to `excluded_contradicted`); `not_addressed` and kin keep it
  unverified and not complete. This is not entity binding (a listing answers "is item X a
  col·legi?" well; it cannot answer "is this page's organisation X?").
- `listability_questions` skips the type index (no `l`, `s` or `decide` question); code sets
  `unlistable_constraints[t] = false` and `set_defining[t] = Some(false)`, so the type stays in
  every goal and never arms `other_set_exclusions` (with `None` the anchor-token rule would decide,
  and an entity type carrying an anchor, "Decidim integrators", would become set-defining).
- Enrichment: rows whose type verdict is not `Supports` are enriched only when no type-supported
  row has an eligible pair, and are not counted by `count_untried` (so hundreds of unverified
  person names cannot hold `untried > 0` and block the plateau as in -11).
- Academic mode: any record with `record.paper.is_some()` gets `Supports` written on the type index
  by code at resolution (a page record that later resolves included); unresolved page records keep
  the check.
- **Off switch**: `Tunables::type_check` (option `type_check`, Boolean, advanced group, default
  true; see the release measurement in AC2 for the shipped default). Off: no constraint is appended
  or recorded and lists behave as today on type.

### B2. Criterion-first enrichment
- **Jev picks the deciding field.** The harvest-start request gains, per non-type constraint, one
  `decide{i}` choice over `mission.fields` (entity field excluded) plus `none`: "Which field's
  value settles whether an item meets `{constraint}`?" A missing or failed answer is `none`.
  Stored as `Mission.deciding_field: Vec<Option<String>>` (serde default). Used only for
  constraints judged unlistable (hard criteria). On academic runs it is asked after
  `judge_paper_list` and `fold_paper_fields`, on the folded fields.
- **One pair predicate** `pair_eligible(mission, rec, key, field, attempts, templates, cap) ->
  bool` replaces the hand-copied rules in `enrich_round` and `count_pairs_below`. New rule: while
  a hard criterion with a deciding field is not `Supports` or `Estimated` on the row, only two
  kinds of field are eligible: the deciding field and the field `record_homepage` reads (the row's
  first URL-kind field), because the own-site read needs it. Email, phone and every other field
  wait. The website pair is emitted before the deciding pair when the row has no homepage yet.
  With several unverified hard criteria, the deciding fields of all of them are eligible. A
  `contradicts` from the re-check excludes the row before any contact search is spent. Since
  `count_enrichable`/`count_untried` call the same predicate, only pairs enrichment would really
  pick count as untried.
- **Failed re-check**: the per-round re-check also takes every row whose deciding field is filled
  and whose criterion is still `unchecked`, `not_addressed`, `ambiguous` or `mixed` after a failed
  batch, so a lost batch cannot park a row until the final re-check.
- **Starved rounds**: a deciding-field attempt made in a round whose search batch was lost on every
  lane does not count toward the two-attempt cap.
- **Order** (`enrich_order`): type-supported rows first (B1); then the number of constraints at
  `Supports`/`Estimated` descending; then fewest missing fields; then grounding. Within a row the
  website pair (when missing) and the deciding field's pair are emitted first.
- **Queries for the deciding field**: `build_query_candidates`-style code candidates from the
  constraint's own wording (`{entity} {constraint content words}`, e.g. "{entity} eleccions Junta
  de Govern 2027", and `{entity} {constraint words minus the year}`), offered beside the field's
  templates to the existing `select_enrich_queries` Jev choice.
- **Own site first** for the deciding field: `own_site_pages` runs on the first attempt (not only
  after an empty search) when the row has a website, with link scoring keyed on the constraint's
  words; the per-round cap of 10 is unchanged.
- **No deciding field**: for an unlistable constraint with `decide = none`, code adds no field; the
  early note (B3) still fires, counting rows with any enriched field as tried.

### B3. Labelled estimates for time criteria
- `ConstraintVerdict::Estimated` (serde `"estimated"`). `is_satisfied` stays `Supports` only.
  `merge_constraint_status`: `Supports` > `Estimated` > the rest. `apply_enrich_recheck`:
  `Estimated` upgrades `not_addressed`/`ambiguous`/`mixed`/`unchecked`, never demotes `Supports`,
  and a later `Supports` replaces it.
- **One estimate semantics**: enrichment already returns labelled estimates as values ("2027
  (estimated: elected 2023, four-year term)"). A `supports` from `r{n}` is stored as `Estimated`
  when the deciding field's value carries the `(estimated:` label. An estimate is either that value
  label or a `d{n}` verdict; there is no third channel.
- A **time criterion** is nominated in code: its text holds a year (`\b(19|20)\d{2}\b`) or a
  month name, or its deciding field is a measure field naming a year or date. In
  `recheck_constraints_after_enrich`, each `r{n}` on a time criterion gets a sibling noul `d{n}`:
  "No fact needs to state it outright. Do `facts` show that `{entity}` meets `{constraint}` by
  simple date or arithmetic reasoning (a mandate's start plus its term, the end of a stated
  period), as an estimate a careful reader would accept?" When `r{n}` is not `supports` or
  `contradicts` and `d{n} ≥ DERIVABLE_FLOOR` (0.7), the verdict is `Estimated`. The batch cap
  counts both questions. Academic paper lists skip `d{n}` (a publication year is stated, not
  derived).
- `is_complete` is unchanged (an estimate is never complete). `is_complete_or_estimated` is
  `is_complete` with `Estimated` accepted where `Supports` is required: one body with one flag, so
  it inherits every other refusal (`EntityBinding::Related`, academic's unresolved or
  retraction-unknown papers). `record_status` says `estimated: {constraint}`;
  `stats.records_estimated` counts those rows.
- Option `allow_estimates` (Boolean, advanced group, **default true**; `Tunables::allow_estimates`;
  controller ruling F5). On (default, today's behaviour on the Aragón runs and the answer path's
  rule for derived parts): estimated rows count toward the target and toward steer's counts, and
  the report notes "{k} of the rows meet '{constraint}' by estimate, not by a stated fact". Off
  (strict mode): estimated rows are shown and ranked right after complete ones but never count
  toward the target. Rows counted by estimate are labelled in value, status and note either way.
- **Early note** (code measurement, not a stop): from round `AUTO_MIN_ROUNDS` on, once per hard
  criterion, when ≥ `CRITERION_NOTE_MIN_TRIED` (20) rows have had their deciding field attempted
  (for `decide = none`: any enriched field) and at most 1 row is `Supports` or `Estimated`: note
  and progress event "criterion '{c}' verified for {v} of {n} rows tried ({e} estimated); consider
  dropping it" (with "allowing estimates or" before "dropping" when `allow_estimates` is off). For
  `decide = none` the text is "criterion '{c}' verified for {v} of {n} rows tried; no requested
  field states it; ask for it as a field (for example the year) or drop the criterion". Only
  attempts from rounds that searched count, and the note is withheld while the last
  `PLATEAU_CLEAN_WINDOW` rounds include a starved one (a search batch lost on every lane). The same
  counts ride in the steer state as `criteria`, so the exhausted verdict can see them. The stop
  remains Jev's steer verdict.

### B4. One record ranking (shared with academic mode)
- `pub(crate) fn rank_records(records: &mut [Record], mission: &Mission, tune: &Tunables)` in
  `src/scout.rs`, a stable sort by: (1) `is_complete` first; (2) no `contradicts` and type
  `Supports`; (3) constraints at `Supports` + `Estimated`, descending; (4) filled value fields,
  descending; (5) the mode tiebreak `record_order(mission) -> RecordOrder`; (6) grounding,
  descending; (7) entity name, ascending.
- `enum RecordOrder { General, Papers }`. `record_order` returns `Papers` when
  `mission.paper_list`, else `General` (no tiebreak). This delivery moves academic's citations
  comparator (merged first, edited in place in the final sort) into step 5 as the `Papers`
  tiebreak (`citations` descending, academic's "complete first, then citations") and deletes the
  inline branch.
- Used by the final harvest sort (`src/scout.rs:7239`), MCP `shape` (`src/mcp.rs:1287`) and
  `list_passages` (`src/thread.rs:359`); the three hand-written sorts are removed.

### Composition with academic mode
Academic mode merges first; this branch is rebased on it.

| Touchpoint | This delivery | Academic mode | Rule |
|---|---|---|---|
| Harvest-start Jev requests | `decide{i}` in `listability_questions`; skips the type index | `paper`/`wants_retracted` in `judge_paper_list`, its own request, before templates | separate requests, no shared ids; the type constraint is appended and `decide{i}` asked after `judge_paper_list`, on the fields `fold_paper_fields` produced |
| `count_enrichable`/`count_untried` | `pair_eligible` predicate | skips the seven paper fields | academic's skip is one more clause in `pair_eligible` |
| Ordering | `rank_records` + `record_order` | citations branch in the final sort's comparator | the branch moves to step 5 as `RecordOrder::Papers`; the inline branch is deleted |
| `recheck_constraints_after_enrich` | `d{n}` for time criteria; type index not asked | inlines works' facts | paper lists skip `d{n}` |
| Type constraint | B1 | OpenAlex works | any record with `record.paper.is_some()` gets `Supports` by code at resolution |
| Completeness | `is_complete_or_estimated` | `is_complete` refuses unresolved / retraction-unknown papers | one body, one flag; academic's refusals apply to both |
| Citations | A1 `sources`, A4 stripping | `citations_in` | one parser: `citations_in`, extended to ranges |
| `ScoutReport` | `answer_fields` | `papers` | additive, serde default |
| `Stats` | `cost_usd`, `pages_timed_out`, `deep_read_chunks`, `identity_fallback`, `records_estimated`, `type_excluded`, `urls_refused` | its ten fields incl. `openalex_usd` | additive, serde default; `total_cost_usd` adds `openalex_usd` |
| `Passage` | no change | `origin` | none |
| Options | `fields`, `urls`, `allow_estimates`, `type_check` | `academic` | no clash |
| `chunk_cap` | deep read reads the page's cap | cap per mission | deep read reads `chunk_cap`'s result, any signature |
| Site walk | off-site documents | walk off on academic answer runs | no interaction |
| Identity fallback (A8) | one identity round | source policy, concept questions | skipped when `mission.academic` |
| Website binding (A5) | own-site fields only | paper `link` fields | a `link` is never nominated |

### Alternatives considered
| Option | Why not |
|---|---|
| Fill `records` with one row for answer runs | Consumers branch on `kind`; `records` means harvest rows. |
| Let the writer LLM set each field's status | Jev decides; the LLM writes. Status comes from `part`/`derive`/`fv`. |
| Ask Jev for the values directly | Jev returns probabilities, never text. |
| MCP `simple` with a short `structuredContent` beside the prose | Claude Code forwards only `structuredContent`, other clients only `content`; each channel must be complete. |
| Per-token MCP fairness now | YAGNI (ruling); one shared token today. |
| Entity binding at discovery instead of a type constraint | Ill-posed on a listing of forty items; measured collapse from ~38 entities to 4 (CLAUDE.md invariant). |
| A page-level type noul that excludes a whole page's rows | The existing `p{j}` is a rescue, never an exclusion; a page title does not settle every row. |
| LLM-written type gloss at parse | One more call for a sentence code can template. |
| A type gloss naming excluded kinds (person, company, association) | Contradicts itself for lists of people or companies and deletes correct rows. |
| A code-side stop when a criterion is unverifiable | The stop is always a Jev verdict; the counts go to notes and the steer state. |
| Counting estimates only on opt-in (default false) | Reverses today: labelled estimates already complete rows (the Aragón run's 6) and the answer path counts derived parts. Default true, `false` is strict (ruling F5). |
| Cancelling the browser stage at the fetch deadline | `Obscura::scrape` loses every rendered page of the batch; the bot-protected pages need the browser. |
| Dropping the PDF browser fallback entirely | It is the only path for PDFs behind a challenge the browser session has solved. |

## Compatibility and rollout
- Additive serde fields: `ScoutReport.answer_fields`, `Stats.{cost_usd, pages_timed_out,
  deep_read_chunks, identity_fallback, records_estimated, type_excluded, urls_refused}`,
  `Mission.{type_constraint, deciding_field}`; none of these types has `deny_unknown_fields`. Old
  reports deserialize.
- New enum values: `ConstraintVerdict::Estimated` (`"estimated"` in `constraint_status`) and MCP
  status `"queued"`. A consumer matching the old value sets sees a new string. A report holding
  `"estimated"` cannot be parsed by a binary from before this change, so after a rollback a
  follow-up to such a run fails (download of the stored text still works).
- Behaviour changes for all callers: answer missions with two or more fields whose fields hold no
  `ENTITY_NAMES` entry gain a judged part for their first field (profile answers gain a website
  part; one more round possible; single-field missions unchanged); prose becomes a numbered list;
  list runs gain the type constraint when `type_check` is on (rows of the wrong type are excluded;
  the type must be supported for a row to be complete); rows whose criterion is met only by a
  labelled estimate are reported `estimated`, not `complete`, though they still count toward the
  target by default; MCP `start_search` queues instead of erroring when full, and deduplicates
  identical concurrent requests; URLs to internal hosts are refused at every fetch.
- Rollout order (each step independently shippable): A0 + A4 + A9 → A6 → A1 (+ pinning) → A3 →
  A8 → A5 → A7 → B4 → B1 → B2 → B3. This branch is rebased on merged academic mode before B4;
  symbols, not line numbers, are authoritative.
- Rollback: revert the branch. Without a revert: `WEBSCOUT_MCP_MAX_QUEUED=0` disables queueing
  (today's behaviour: a free slot starts, a full house refuses); `type_check: false` turns the type
  gate off; `allow_estimates: false` stops estimates counting toward the target.

### C. Edge (out of repo)
Document in `README.md` (the "From an AI assistant (MCP)" section), `ui/public/skills/webscout/SKILL.md`
and the "Connect AI tools" dialog copy (`ui/src/connect.js`): clients must send a browser-like or
library user agent; the Cloudflare zone in front of the public deployment blocks
`Python-urllib/*` with 403 (use `requests`/`httpx`, or set `User-Agent`). A WAF skip rule for
`/api/*` and `/mcp` is an owner decision (header).

## Failure modes and security
- `structure_answer`: the LLM sees only our own verified prose, markers removed; a value is kept
  only if it occurs verbatim in that prose, is capped at `EXTRACT_VALUE_MAX`, and its sources are
  parsed in code and bounds-checked. A failed call or Jev ask yields `unverified` entries, never
  `found`; the LLM's null alone never sets `not_found` (only Jev's `missing`, or an absence Jev
  judged answered). A value from a sentence marked unsupported is `unverified`.
- `fields` option: strict name pattern and count; it changes field names, never accept/reject.
- `urls` option and every other fetch target: SSRF surface. `reject_internal_host` runs in
  `fetch_many`/`render_many` on every URL and on every redirect hop, over the parsed host
  (single-label names such as the compose services `api` and `ui`, internal suffixes, and every
  internal IP form after normalisation, including `2130706433`, `0x7f.1`, `[::ffff:127.0.0.1]` and
  a trailing dot). Pinned content is returned to the caller as evidence, so this guards a read, not
  a blind request. Residual risk: a public name that resolves to an internal address (DNS
  rebinding) is not caught, because obscura resolves on its own; the API is behind the login only
  when `--password` is set, and MCP is behind its token. Every pinned page is still
  injection-screened.
- Queue: bounded (`max_queued`, `MCP_QUEUE_MAX = 1000`); identical concurrent requests are
  deduplicated, so a looping client cannot fan out into paid runs; lock order `pending` → `jobs` →
  `job.state`, and settling never holds `pending`, so dispatch cannot deadlock with settle;
  dispatch is serialized by `pending`, so two settles cannot over-dispatch. A scout build failure
  at dispatch fails that job and dispatches the next. A panicking or aborted run is settled
  `failed` by its guard, which dispatches the next. Queued jobs are lost on restart; an unknown id
  from before the restart is reported as possibly lost, without claiming it was running.
- Fetch deadline: bounds plain HTTP and PDF dumps; the browser stage is never cancelled mid-batch,
  and small answer batches render one URL per call. A page the deadline or page timeout cuts is
  counted and logged, never silently dropped. `spawn_blocking` keeps large PDFs and pages off the
  async workers; a parser panic is a miss for that page.
- Deep read: more Jev spend on long documents, bounded at 2 pages × 40 chunks per run and only
  while parts are open; every chunk is injection-screened first.
- Binding: only own-site fields are nominated; a misjudged `different` keeps the value
  (`unverified`) and says so; nothing is erased.
- Type constraint: a broad type ("companies", "platforms") or a list whose pages never say what the
  items are (q62 municipalities, q102 cooperatives) may read `not_addressed` and block completion;
  measured before release (AC2), with `type_check: false` as the switch and default-off as the
  fallback. A failed check reads `not_addressed`, never `supports`. The type is not re-asked over
  enriched facts.
- Estimates: a value-level `(estimated:` label caps `r{n}` at `Estimated`, so an estimate is never
  stored as `Supports` and never `is_complete`; counted toward the target by default
  (`allow_estimates: false` is strict); labelled in value, status and note either way.

## Acceptance criteria
- [ ] AC1 (`cargo fmt --check && cargo test`): unit tests for
  - A0: `answer_parts` on `[official_website, general_contact_email]` keeps both; ElGamal
    `[name, publication_date, url]` unchanged; a single-field mission keeps zero parts; parse sets
    `entity_field = ""` for such answers.
  - A1: `field_status` table (all rows, NaN and `None`); a value not occurring verbatim in the
    answer is dropped; citations parsed with ranges and out-of-range indices dropped; `Complete`
    with an `unverified` field becomes `Partial`; a stated absence judged answered is `not_found`
    with sources; `AnswerField` serde round-trip; `answer_fields` absent from JSON when empty; CSV
    for an answer; field pinning (pattern, count, replaces classifier fields, audit before pinning,
    follow-up inheritance, identity rule and criterion field on harvest, array form in the
    schema); `PartVerdict` read from `assess`.
  - A3: `RunQueue` push/position/remove/pop_ready/find_duplicate; `queue_full` at a small max with
    `retry_after_seconds`; `max_queued = 0` with a free slot starts the run; a panicking run frees
    its slot and the next job starts; a duplicate start returns the same id with
    `deduplicated: true`; cancel of a queued job (`settle` from `Queued`); `refusal_for(Queued)`;
    lost-id message by clock prefix.
  - A4: `split_claims` on the -8 and -a answers skips header and delimiter rows; cited "Not found in
    the supplied sources. [2], [4]" is meta; `X is not found in the member list. [1]` is a claim and
    is not a gap; `mark_unsupported` inserts before the last `|`; the synthesize prompt carries the
    list and "begin with the answer" lines.
  - A5: `domain_names_subject` (CEESG/ceesg.gal, COMB/comb.cat, AIPC/aipc.cat match; `Col·legi
    Oficial de Metges de Barcelona` matches comb.cat without the anchor; Vacaciones
    Permanentes/sistarcohabitatge.com mismatch); `url` and `statutes_url` are never nominated;
    binding consequence mapping.
  - A6: `HttpMiss` routing (no browser for `Timeout`/`TooLarge` PDFs); the HTTP deadline keeps
    partial results and hands the rest to the browser stage (fake backend); a batch of ≤ 3 URLs
    renders one URL per `scrape` call; a `spawn_blocking` join error is a miss.
  - A7: `offsite_document_candidates`; deep read covers chunk `cap-1`; `reject_internal_host` on
    single-label hosts, internal suffixes, `2130706433`, `0x7f.1`, `[::ffff:127.0.0.1]`, a
    trailing dot and CGNAT; a redirect to loopback refused against a local listener; `urls`
    parsing; document detection.
  - A8: identity question template (anchor not a scope token, entity type or "thing"); fallback
    skipped with `seed_urls`, with no anchor, with one field and when `mission.academic`.
  - A9: `Stats::total_cost_usd` (the cases of `src/main.rs:1141-1160` and `src/mcp.rs:1584`, plus
    `openalex_usd`); simple `structuredContent` keys, `text` equal to the text block, footer.
  - B1: type constraint appended once, not duplicated (an existing "is a professional college"
    against `professional colleges` is recorded, not re-appended), listable, `set_defining =
    Some(false)`, skipped by `listability_questions` and by the enrich re-check; the gloss for
    entity types `researchers`, `companies` and `professional colleges` contains neither `person`
    nor `company`; `contradicts` excludes and counts `type_excluded`; non-`Supports` rows are not
    counted by `count_untried`; `type_check: false` appends nothing; a record with `paper` set gets
    `Supports`.
  - B2: `pair_eligible` used by both enrichment and counting; a row with an unverified hard
    criterion and no website offers exactly the website and the deciding field; several hard
    criteria make all their deciding fields eligible; a starved-round attempt does not count;
    failed-batch rows are re-checked; `enrich_order` keys; `decide{i}` parse incl. `none`/failure.
  - B3: `apply_enrich_recheck` and `merge_constraint_status` with `Estimated`; a `supports` over a
    `(estimated:`-labelled value is stored as `Estimated`; time-criterion nomination;
    `is_complete_or_estimated` shares `is_complete`'s body; `record_status` wording; early-note
    counts (starved rounds excluded, `decide = none` text); `allow_estimates` default true.
  - B4: `rank_records` order on a fixture covering every key; `RecordOrder::General` is a no-op;
    `Papers` orders by citations at step 5.
- [ ] AC2 live re-runs (release build, `source env`, standard preset unless stated, results in
  `.delivery/2026-12-12-crm-feedback/results.md` with run ids):
  - -6: `complete`; `answer_fields` has all nine requested fields with `official_website`
    `found`; ≤ 30 s.
  - -7: a note names sistarcohabitatge.com and the binding verdict; `official_website` is present
    in `answer_fields` (not silently dropped).
  - -8 and -a: no `[unsupported]` on a header row or after a row's closing `|`; any table parses
    (header cells = delimiter cells); answer is a numbered list.
  - -4 and -5: the answer's first line is item 1 of the list and no sentence reports a page's
    modification date.
  - -c: outcome `partial`, `stats.identity_fallback = true`, the answer says what Voliaks d'Oliana
    is with citations, every `answer_fields` entry `not_found`.
  - -f with `preset: quick`: ≤ 40 s; any page over 10 s appears in the info log.
  - Answer re-runs above: `pages_timed_out` is reported and the cited-source count is not lower
    than the originals.
  - A0 regression: ten single-fact and ten two-part reference questions from `test-queries.txt`
    (chosen and recorded before implementation): outcome not worse than the parent commit, Jev
    input tokens within +10%.
  - Legal text: one legal question with a known gazette answer (chosen and recorded before
    implementation): the cited passage comes from the statute and `stats.deep_read_chunks > 0` or
    the gazette page was reached off-site; the same question with `urls` set over the API cites
    only the pinned page.
  - -11 (the original request, default options): every row in the first 20 is a col·legi; ≥ 15
    col·legi rows had `election_year` attempted before any email search; `election_year` was
    enriched from the row's own site on at least 5 rows (provenance host = the row's website host);
    rows `complete` or `estimated` ≥ 10, **or** the early note fired and each such row is confirmed
    by hand against its source; ≤ 6 min, ≤ $0.45. Rerun with `allow_estimates: false`: estimated
    rows are shown after complete ones and do not count toward the target; ≤ 6 min, ≤ $0.45.
  - Q3 (Aragón): complete + estimated ≥ the parent commit's complete count.
  - Lead-list simple variant (`lead_simple`'s request): `complete`, ≥ 10 complete col·legis, the
    first 10 rows all col·legis, ≥ 70% of rows name a col·legi/colegio/consell (baseline 29%),
    ≤ 240 s, ≤ $0.45, median of 3 runs.
  - Type gate, step 1 (before B1 gates completion): the type verdict is measured on stored pages
    for q62, q81, q101, q102 and Q3: ≥ 90% of the parent run's complete rows read `supports`
    (directly or by rescue) and no row of the right type reads `contradicts`. If q62 or q102 fail,
    the type verdict stops gating completion (`contradicts` still excludes) and the spec says so.
  - Type gate, step 2 (release measurement, run by the controller): q62, q81, q101, q102 and Q3
    each run with `type_check: true` and with `type_check: false` on the same commit and day. The
    gate ships default-on only if no list loses ≥ 10% of its complete rows; otherwise `type_check`
    ships default-off and `results.md` notes why. q81 still yields ≥ 60 of the 62 NEOTEC grantees
    with the gate on.
- [ ] AC3 MCP queue, local server with `WEBSCOUT_MCP_MAX_RUNNING=4`: 10 concurrent distinct
  `start_search` calls are all accepted (no tool error); 4 report `running` and 6 `queued` with
  positions 1-6; positions only decrease; all 10 end `finished`; cancelling a queued one returns
  `cancelled` with zero cost and moves the others up; `list_searches` shows `queued`; repeating one
  call returns its id with `deduplicated: true`.
- [ ] AC4 the MCP `simple` result of a finished run carries `structuredContent.cost_usd` equal to
  `stats.cost_usd` and `structuredContent.text` equal to the text block, and NDJSON `result`
  carries `answer_fields`. With `detail: simple`, Claude Code, opencode and pi each report the
  answer prose (answer run) and at least one row (list run); recorded in `results.md`.
- [ ] AC5 README, SKILL.md and the connect dialog state the user-agent requirement (grep); README
  and the option text state that `cost_usd` excludes search and page-reader API charges.
- [ ] AC6 after the rebase on academic mode, academic's unit tests pass unchanged and its battery
  lists L1-L5 grade not lower than its own gate run.

## Constraints
- Jev decides, the LLM writes: statuses, binding, type, deciding field, estimates and stops are
  Jev verdicts; the LLM only copies values and writes prose and queries.
- A failed guard is never an open door: failed asks read `unverified`, `not_addressed` or `none`.
- No time limits on runs (the fetch deadline bounds one fetch stage, not a run); no hardcoded
  secrets; today's date stays in every date-sensitive state (the `d{n}` state carries it).
- Comments 1-3 lines with measured reasons; CLAUDE.md and README updated in the same change for
  every behaviour above; conventional commits, no AI attribution; no push or deploy without the
  owner's OK.
- Coordinate with `docs/specs/2026-12-12-academic-mode-design.md` through the functions named in
  "Composition with academic mode"; do not edit the same comparator, predicate or request twice.

## Open questions
- none (controller rulings F5, F12 and F2 above stand unless the owner overrides them)
