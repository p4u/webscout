# CRM feedback (webscout as a lead-discovery companion): design

Status: draft   Class: architectural
Owner decisions so far (2026-12-12): run in parallel with academic mode, using subagents. Controller
rulings A (answer path), B (lists) and C (edge) are binding and folded in below.
Owner decisions pending: a Cloudflare WAF skip rule for non-browser user agents on the vocdoni.net
zone (outward change to a shared zone; see C). Not in scope here.

Inputs: `.delivery/2026-12-12-crm-feedback/diagnosis-answers.md` and `diagnosis-list.md` (root
causes), `progress.md`, the run reports in `runs/` and `local/`. Run ids are cited by suffix
(`-8` = `18f07b81324f2b9b-8`). Line numbers are against `main` at d22c827.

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
- **Edge**: Cloudflare in front of the deployment returns 403 to the user agent `Python-urllib/3.12`
  on `/api/health` and `/mcp` (reproduced 2026-12-12; python-requests, curl and browsers pass).

## Goals
1. Every requested answer field has a Jev verdict, the website included.
2. Answer runs return structured, stably named fields (`answer_fields`) whose status is Jev's,
   in the NDJSON result, MCP `full` and MCP `simple` (`structuredContent`).
3. MCP accepts work beyond its running capacity into a bounded FIFO queue and reports it.
4. Answer prose is a clean numbered list with no process commentary and no broken tables.
5. A website on a domain that does not carry the subject's name is checked and explained, never
   silently dropped.
6. No answer fetch call takes longer than a fixed deadline; slow URLs are named in the log.
7. Open parts of legal questions can reach documents past the chunk cap and off the subject's site;
   callers can pin URLs over the API and MCP.
8. A run that would end empty on a known subject says at least what the subject is (`partial`).
9. The total cost of a run is in `Stats` and at the top level of MCP `simple`.
10. List runs keep only items of the requested type, enrich the fact that decides each hard
    criterion first, return labelled estimates for time criteria, warn early when a criterion is
    unverifiable, and order rows by one shared ranking.
11. The design composes with academic mode (shared functions named, additive serde, no option
    clash).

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
Entity binding: `typesafe::entity_binding(entity, topic, subject_ref)` (`src/typesafe.rs:155`),
`binding_gate` (`src/scout.rs:1844`), page head `PAGE_HEAD_CHARS = 1_200` (`:2828`),
`registrable_domain` (`:2048`). Pinned URLs: `Scout.seed_urls` (`:4807`), validated by
`validate_seed_urls` (`:8748`), read as the whole evidence base at `:8866-8897`; CLI only
(`src/main.rs:702`). Site walk: `walk_official_site` (`:10696`), `MAX_SITE_WALKS = 2` (`:2840`);
`site_link_candidates` is shared with `own_site_pages` (`:10559`). Query planner: `plan_queries`
(`:11706`, `STILL MISSING` at `:11756`).

Fetch. `Fetcher::fetch_many` (`src/browser.rs:1092`) tries plain HTTP with `buffer_unordered`, then
hands misses to `backend.fetch_many`; `Obscura::fetch_many` (`:308`) partitions PDFs (`is_pdf_url`,
`:531`) and awaits them one by one; HTTP PDFs over `MAX_HTTP_PDF_BYTES` (40 MiB, `:1238`) miss.

MCP. `McpState { token, max_running, jobs }` (`src/mcp.rs:105`); `Status::{Running, Finished,
Failed, Cancelled}` (`:177`); `Job.scout: Arc<Scout>` built in `launch` before insert (`:874-878`);
`insert` evicts only non-running jobs past `MAX_JOBS = 100` (`:153-166`); `settle` (`:266`);
`refusal_for` (`:186`); `get_search_result` falls back to `<data dir>/reports` for unknown ids
(`:1145-1167`); `shape` re-sorts records complete-first (`:1276-1295`); `full_json` (`:1332`).
Options come from `catalogue()` (`src/api.rs:458`), parsed by `RunOptions::from_map` (`:882`) into
`RunOptions` (`:745`); kinds are Integer/Number/Boolean/Enum/String (`:278`). The NDJSON `result`
object is `result_json` (`:1535-1563`).

Lists. `run()` enters the harvest branch at `src/scout.rs:4964`; `judge_listability` (`:5778`)
asks `l{i}`, `s{i}` and `core` built by `listability_questions` (`:1060`). `ground_records`
(`:8368`) asks `c{i}_{j}` five-way choices (`:8570-8580`, `constraint_evidence_question` at
`:1596`) and page-level `p{j}` rescue nouls (`:8591`), capped at `GROUNDING_MAX_QUESTIONS = 100`
(`:978`). `count_enrichable`/`count_untried` (`:680`, `:697`) share `count_pairs_below`, which
re-states `enrich_round`'s three pair rules (`:13266-13322`) by hand. `own_site_pages` (`:10509`)
fires only after an empty first attempt. `recheck_constraints_after_enrich` (`:14387`) asks
`r{n}` choices over inlined facts in batches of `RECHECK_MAX_QUESTIONS = 48` (`:2831`) and applies
`apply_enrich_recheck` (`:1652`). The final re-check runs at `:7201-7225`. `ConstraintVerdict`
(`src/types.rs:402`) has six values, `is_satisfied` = `Supports` only; `merge_constraint_status`
(`:529`). `is_complete` (`src/scout.rs:12198`) and `record_status` (`:12232`) are mirrors.
Record ordering exists three times: `src/scout.rs:7239`, `src/mcp.rs:1287`, `src/thread.rs:359`.
`AUTO_MIN_ROUNDS = 4` (`src/scout.rs:2160`); `steer` (`:11296`); `steer_stop_overridden`
(`:14576`). `Stats` (`src/types.rs:796`), `ScoutReport` (`:964`); `elapsed_secs` is set at
`src/scout.rs:5059`.

## Design

### A0. The website is a judged part (prerequisite)
- `answer_parts` drops a field only when it equals a non-empty `mission.entity_field` **and** that
  field is in `Mission::ENTITY_NAMES`; it never falls back to the first field. This is the
  load-bearing change and also fixes carried missions (follow-ups).
- `parse_mission` and `reparse_mission`, for `MissionKind::Answer`: `mission.entity_field` is the
  picked field only when it is in `ENTITY_NAMES`, else `""`. `guard_fields` still receives the
  picked field (so the first field stays protected exactly as today). Harvests are unchanged.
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
   ANSWER, for each FIELD copy the value exactly as written and the `[n]` citations on it; null
   when the answer says it was not found." Input: our own final prose plus `answer_parts` (the
   website now included), never web text. An estimate's label comes through verbatim.
2. **Jev decides**: one batched request, one noul `fv{i}` per non-null value, state = the cited
   passages (as `verify_claims` builds it, `src/scout.rs:9649`). Question: "Do the cited passages
   state that the {field words} of the subject is {value}?" For a field in `derived` the wording
   adds "…or give the facts it is worked out from by simple date or arithmetic reasoning", as
   `answer_derivable_question` (`src/scout.rs:3511`) does.
3. **Status is a pure function** `field_status(p, derived, missing, value_present, s,
   claim_floor) -> FieldStatus`, where `p`/`d` come from the last `assess` (`AnswerVerdict` gains
   `parts: Vec<PartVerdict { field, stated: Option<f64>, derivable: Option<f64> }>` beside the
   name lists) and `s = fv{i}`:
   | Condition (first match wins) | Status | Value |
   |---|---|---|
   | field in `missing`, or no value written | `not_found` | null (forced) |
   | field in `derived`, `s ≥ claim_floor` | `estimated` | as written |
   | `p ≥ 0.7`, `s ≥ claim_floor` | `found` | as written |
   | anything else (s low, NaN, ask failed, verdict missing) | `unverified` | as written |
   Clients treat `unverified` as `not_found`; it is kept separate so a failed guard neither reads
   as an answer nor silently erases one.
4. `source_url` = `evidence[sources[0]-1].url`; for a URL-kind field (`cands::kind_for_field`) the
   cited passage whose `url` equals the value, when one is cited.
- An LLM failure yields every part as `unverified` with null values and a note; never an error.
- Surfaces: JSON export (automatic); NDJSON `result` gains `"answer_fields"` (`result_json`,
  `src/api.rs:1535`); MCP `full_json` gains `"answer_fields"`; MCP `simple` gains
  `structuredContent` (A9); CSV for an answer run is `field,value,status,estimated,source_url,
  support` (today it is an empty header). Key name `answer_fields` everywhere, distinct from
  `mission.fields` and from the `fields` option.
- **Field pinning**: catalogue option `fields` (String kind, basic group): comma-separated
  snake_case names, ≤ 20 names, each `^[a-z][a-z0-9_]{0,63}$`, else a 400 / tool error. Carried in
  `RunOptions.fields: Option<Vec<String>>` into `Scout.pinned_fields`. When set, the parse prompt
  is given "FIELDS (fixed by the caller; use exactly these names, in this order)" and code then
  sets `mission.fields` to the pinned list after the parse, in both parse paths, without
  `guard_fields` (the caller asked for them). The harvest identity rule
  (`needs_identity_field`) still prepends `name`; academic mode's paper-list rewrite runs after and
  wins for paper lists. The Jev parse audit runs unchanged. MCP `launch` also accepts an array of
  strings and joins it, as it coerces `max_rounds` today.

### A3. MCP queue
- `Status::Queued` (`"queued"`). `McpState` gains `pending: Mutex<VecDeque<Arc<Job>>>` and
  `max_queued` (`WEBSCOUT_MCP_MAX_QUEUED` / `--mcp-max-queued`, default `MCP_QUEUE_MAX = 200`).
- `Job.scout` becomes `OnceLock<Arc<Scout>>`; `Job` keeps the validated `RunOptions` and the
  `ThreadContext` until dispatch; `JobState` gains `queued_at: Instant` and `started:
  Option<Instant>`. `usage()` and `cancel` read zero usage while no scout exists. Options and
  `follow_up_of` are validated at enqueue, so a bad request fails immediately.
- `launch` always inserts the job and enqueues it, then calls `dispatch`. A full queue returns the
  tool error `{"error":"queue_full","queued":N,"max_queued":M}` and inserts nothing.
- `McpState::dispatch(app)`: takes `pending` (lock order `pending` → `jobs` → `job.state`), and
  while `running() < max_running` pops the front, builds its scout (`build_scout`; a failure
  settles the job `failed`), marks it `Running`, begins its `RunRecord`; releases the lock; spawns
  the runs outside it. Called after every enqueue and after every settle (finished, failed,
  cancelled) by the code that settled. Settling never holds `pending`.
- `insert` never evicts a queued or running job; only finished ones count against `MAX_JOBS`.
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
  `src/api.rs:195`) predates this process's start returns "This search was queued or running when
  the server restarted and was lost; start it again." Other unknown ids keep today's message.
- The queue logic is a plain struct (`RunQueue`) with pure methods (`push`, `position`,
  `remove`, `pop_ready(running, max)`) so it is unit-tested without a `Scout`.

### A4. Answer hygiene
- `split_claims`: skip a table row followed by a delimiter row (`|---|…`) and skip delimiter rows.
- `is_meta_claim`: strip citations first (the `answer_admits_a_gap` regex, shared as one
  function), then apply the same rule (a gap marker, no digit, no `@`). `GAP_MARKERS` gains
  `"not found in the"` and `"not stated in the"`.
- `mark_unsupported`: when the claim's line starts with `|`, insert the marker before the line's
  last `|`.
- `synthesize`: for missions with ≥ 2 parts, "Answer as a numbered list, one item per requested
  part, in the order asked; no tables." For all: "Begin with the answer itself; never describe how
  the sources were chosen or weighed."
- Recency note reworded: "Passage [1] is the most recent statement about the subject: use it for
  what is current, and follow it where the passages disagree. Do not mention this ranking, and do
  not report a page's publication or modification date unless the question asks for it."

### A5. Website binding on the answer path
- **Code nominates**: for each URL-kind answer field with a value, take
  `registrable_domain(host)` and compare its label with the subject's distinctive tokens (the
  mission anchors and the subject name: `normalize_entity` tokens, accents folded, stopwords and
  legal or type words such as "s.coop.v", "colegio", "col·legi", "associació", "asociación",
  "ilustre", "oficial" removed). Match = any token of ≥ 4 chars contained in the label, or the
  initials of the subject name (≥ 3 letters) equal to the label or contained in it (CEESG ↔
  ceesg.gal, COMB ↔ comb.cat, AIPC ↔ aipc.cat). No match = nominated mismatch
  (`{vacaciones, permanentes}` vs `sistarcohabitatge`). Pure function `domain_names_subject`.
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
  the live re-runs (AC) check that rendering is unaffected, and `PDF_CONCURRENCY = 1` is the
  fallback if not.
- `try_http` reports why it missed (`HttpMiss::{Status, Challenge, Timeout, TooLarge, NotText}`).
  A PDF that missed with `Timeout` after its headers arrived or `TooLarge` is not sent to the
  browser (it would download the same slow file again); it is counted in `pages_timed_out`.
- Per-fetch-call deadline on the answer path: `Tunables::answer_fetch_deadline` (30 s). Every
  `fetch_many`/`render_many` call `run_answer` and its helpers make passes it; the HTTP stage
  collects what finished by the deadline, the backend stage gets the remainder, and whatever is
  unread is logged and counted in `stats.pages_timed_out`. Harvest calls pass no deadline.
- `pdf_text`, `html_to_text` and `decode_html` run under `tokio::task::spawn_blocking`.
- Every page that takes over 10 s is logged at `info` with its url, path (`http`, `render`,
  `pdf-dump`) and ms.

### A7. Reaching legal text
- **Deep read**: after round 1, while a part is open, up to 2 pages per run whose text exceeds the
  page's chunk cap and that are a document (a PDF, or text with ≥ 3 lines starting "Artículo",
  "Article" or "Art.") are re-screened past the cap, up to `harvest_max_chunks_per_page` chunks.
  Each extra chunk gets the injection question plus only the open parts' literal
  `screen_part_question` nouls; failed injection = withheld, as everywhere. Added coverage, not a
  drop gate. Counted in `stats.deep_read_chunks`. It starts after whatever `chunk_cap` returns
  for the page, so it composes with academic mode's per-mission cap.
- **Off-site documents in the site walk**: a new `offsite_document_candidates(pages, base, seen,
  cap = 5)` offers `walk_official_site` off-site links that end in `.pdf` or whose host is a
  gazette or register (`boe.es`, `bocm.es`, `dogc.gencat.cat`, `portaldogc.gencat.cat`,
  `boib.caib.es`, `bop.*`, `*.boletinoficial.*`, constant `GAZETTE_HOSTS`), judged by the same Jev
  link nouls against the open parts. `site_link_candidates` is unchanged (`own_site_pages` keeps
  it).
- **Gazette hint**: `plan_queries` gains "for statutes, bylaws or other legal text, include one
  query for the official gazette or register that publishes them". The LLM writes the query; the
  Jev query gate screens it.
- **Pinned URLs over API/MCP**: catalogue option `urls` (String kind, advanced group): up to 10
  http(s) URLs separated by whitespace or commas (MCP also accepts an array). Validated by
  `validate_seed_urls` plus a host check (`reject_internal_host`: `localhost`, `*.local`,
  `*.internal`, IP literals in loopback, private, link-local, unique-local or unspecified ranges
  are refused). Behaviour is the CLI's: an answer's evidence base, a harvest's depth-1 seeds.

### A8. Identity fallback
- When the answer loop ends with no evidence (just before `src/scout.rs:9195`), the mission has an
  anchor, no `seed_urls` were pinned and the run is not a follow-up answered from carried
  evidence, run **one** identity round: a derived `Mission { kind: Answer, fields: [], simple:
  false, anchors, scope, query }` whose query is built in code: `What is {anchors[0]}{ (scope)}:
  what kind of organisation is it and what does it do?`. It goes through `gather_passages`,
  screening and `assess` as usual.
- Evidence found → synthesize with the writer note "None of the requested details were found; say
  so in one line, then state only what the sources say the organisation is." Report note:
  "Identity only: none of the requested profile fields were found." Every `answer_fields` entry is
  `not_found`. Outcome `partial` (a supported claim makes it at worst partial).
  `stats.identity_fallback = true`. No evidence → `empty` as today.

### A9. Cost
- One function `Stats::total_cost_usd(&self) -> Option<f64>` in `src/types.rs` (the rule of
  `src/main.rs:822`: `None` when a component that made requests reported no price); `main.rs` and
  MCP use it. MCP keeps a `UsageSnapshot` twin for running jobs, implemented by the same rule.
- `Stats.cost_usd: Option<f64>` (`#[serde(default)]`), set once beside `elapsed_secs`
  (`src/scout.rs:5059`). It reaches the JSON report and NDJSON `result.stats` unchanged.
- MCP `full_json` adds top-level `"cost_usd"` (keeps `cost.total_usd`). MCP `simple` keeps its
  text, appends the footer `(outcome partial · 34 s · $0.0189)`, and adds `structuredContent:
  {request_id, status, outcome, cost_usd, elapsed_seconds, answer_fields}` (`answer_fields`
  omitted on list runs).

### B1. Type constraint
- `Mission.type_constraint: Option<usize>` (`#[serde(default, skip_serializing_if =
  "Option::is_none")]`). In the harvest branch of `run()` (before `judge_listability`), when
  `entity_type` is non-empty and no existing constraint already states the type (code check: the
  constraint's content words ⊇ the entity type's content words), code appends the constraint
  `is a {entity_type}` with the code-built gloss "the item is itself a {entity_type}, not a person,
  a company, association or federation of another kind, or a page about them", and records its
  index. Constraint order is otherwise unchanged, so `c{i}_{j}` ids keep their meaning.
- It is checked by the existing five-way `c{i}_{j}` choice in `ground_records` and by every
  re-check, with the existing consequences: `contradicts` excludes the row, counted in
  `stats.type_excluded` (in addition to `excluded_contradicted`); `not_addressed` and kin keep it
  unverified and not complete; the existing `p{j}` rescue applies. This is not entity binding (a
  listing answers "is item X a col·legi?" well; it cannot answer "is this page's organisation X?").
- `listability_questions` skips the type index (no `l`, `s` or `decide` question); code sets
  `unlistable_constraints[t] = false` and `set_defining[t] = None`, so the type stays in every goal.
- Academic mode: a record resolved from OpenAlex gets `Supports` written for the type index by
  code and is not asked (the resolution types it); page records keep the check.

### B2. Criterion-first enrichment
- **Jev picks the deciding field.** The harvest-start request gains, per non-type constraint, one
  `decide{i}` choice over `mission.fields` (entity field excluded) plus `none`: "Which field's
  value settles whether an item meets `{constraint}`?" A missing or failed answer is `none`.
  Stored as `Mission.deciding_field: Vec<Option<String>>` (serde default). Used only for
  constraints judged unlistable (hard criteria).
- **One pair predicate** `pair_eligible(mission, rec, key, field, attempts, templates, cap) ->
  bool` replaces the hand-copied rules in `enrich_round` and `count_pairs_below`. New rule: while
  a hard criterion with a deciding field is not `Supports` or `Estimated` on the row, only the
  deciding field is eligible; contact and other fields wait. A `contradicts` from the re-check
  excludes the row before any contact search is spent. Since `count_enrichable`/`count_untried`
  call the same predicate, only pairs enrichment would really pick count as untried.
- **Order** (`enrich_order`): rows with a type verdict other than `Supports` last; then the number
  of constraints at `Supports`/`Estimated` descending; then fewest missing fields; then grounding.
  Within a row the deciding field's pair is emitted first.
- **Queries for the deciding field**: `build_query_candidates`-style code candidates from the
  constraint's own wording (`{entity} {constraint content words}`, e.g. "{entity} eleccions Junta
  de Govern 2027", and `{entity} {constraint words minus the year}`), offered beside the field's
  templates to the existing `select_enrich_queries` Jev choice.
- **Own site first** for the deciding field: `own_site_pages` runs on the first attempt (not only
  after an empty search) when the row has a website, with link scoring keyed on the constraint's
  words; the per-round cap of 10 is unchanged.

### B3. Labelled estimates for time criteria
- `ConstraintVerdict::Estimated` (serde `"estimated"`). `is_satisfied` stays `Supports` only.
  `merge_constraint_status`: `Supports` > `Estimated` > the rest. `apply_enrich_recheck`:
  `Estimated` upgrades `not_addressed`/`ambiguous`/`mixed`/`unchecked`, never demotes `Supports`,
  and a later `Supports` replaces it.
- A **time criterion** is nominated in code: its text holds a year (`\b(19|20)\d{2}\b`) or a
  month name, or its deciding field is a measure field naming a year or date. In
  `recheck_constraints_after_enrich`, each `r{n}` on a time criterion gets a sibling noul `d{n}`:
  "No fact needs to state it outright. Do `facts` show that `{entity}` meets `{constraint}` by
  simple date or arithmetic reasoning (a mandate's start plus its term, the end of a stated
  period), as an estimate a careful reader would accept?" When `r{n}` is not `supports` or
  `contradicts` and `d{n} ≥ DERIVABLE_FLOOR` (0.7), the verdict is `Estimated`. The batch cap
  counts both questions. Academic paper lists skip `d{n}` (a publication year is stated, not
  derived).
- `is_complete` is unchanged (an estimate is never complete). New `is_complete_or_estimated`:
  every field filled, no `contradicts`, every constraint `Supports` or `Estimated`.
  `record_status` says `estimated: {constraint}`; `stats.records_estimated` counts those rows.
- Option `allow_estimates` (Boolean, advanced group, default false; `Tunables::allow_estimates`).
  Off: estimated rows are shown and ranked right after complete ones but never count toward the
  target. On: they count toward the target and toward steer's counts; the report notes "{k} of the
  rows meet '{constraint}' by estimate, not by a stated fact".
- **Early note** (code measurement, not a stop): from round `AUTO_MIN_ROUNDS` on, once per hard
  criterion with a deciding field, when ≥ `CRITERION_NOTE_MIN_TRIED` (20) rows have had their
  deciding field attempted and at most 1 row is `Supports` or `Estimated`: note and progress event
  "criterion '{c}' verified for {v} of {n} rows tried ({e} estimated); consider allowing
  estimates or dropping it" (without the estimates clause when `allow_estimates` is on). The same
  counts ride in the steer state as `criteria`, so the exhausted verdict can see them. The stop
  remains Jev's steer verdict.

### B4. One record ranking (shared with academic mode)
- `pub(crate) fn rank_records(records: &mut [Record], mission: &Mission, tune: &Tunables)` in
  `src/scout.rs`, a stable sort by: (1) `is_complete` first; (2) no `contradicts` and type
  `Supports`; (3) constraints at `Supports` + `Estimated`, descending; (4) filled value fields,
  descending; (5) the mode tiebreak `record_order(mission) -> RecordOrder`; (6) grounding,
  descending; (7) entity name, ascending.
- `enum RecordOrder { General, Papers }`. This delivery always returns `General` (no tiebreak).
  Academic mode returns `Papers` for a paper list, whose tiebreak is `citations` descending (its
  "complete first, then citations"), inserted at step 5 without touching the other keys.
- Used by the final harvest sort (`src/scout.rs:7239`), MCP `shape` (`src/mcp.rs:1287`) and
  `list_passages` (`src/thread.rs:359`); the three hand-written sorts are removed.

### Composition with academic mode
| Touchpoint | This delivery | Academic mode | Rule |
|---|---|---|---|
| `judge_listability` request | `decide{i}`; skips the type index | `paper_list`, `wants_retracted` nouls; runs for every academic harvest | one request; ids distinct; whichever lands second adds its ids to `listability_questions` |
| `count_enrichable`/`count_untried` | `pair_eligible` predicate | skips the seven paper fields | academic's skip is one more clause in `pair_eligible` |
| Ordering | `rank_records` + `record_order` | citations tiebreak | `RecordOrder::Papers` at step 5 |
| `recheck_constraints_after_enrich` | `d{n}` for time criteria | inlines works' facts | paper lists skip `d{n}` |
| Type constraint | B1 | OpenAlex works | resolved works get `Supports` by code |
| `ScoutReport` | `answer_fields` | `papers` | additive, serde default |
| `Stats` | `cost_usd`, `pages_timed_out`, `deep_read_chunks`, `identity_fallback`, `records_estimated`, `type_excluded` | its ten fields | additive, serde default; `total_cost_usd` is the one place an academic cost (e.g. `openalex_usd`) would be added |
| `Passage` | no change | `origin` | none |
| Options | `fields`, `urls`, `allow_estimates` | `academic` | no clash |
| `chunk_cap` | deep read starts after the page's cap | cap per mission | deep read reads `chunk_cap`'s result, any signature |
| Site walk | off-site documents | walk off on academic answer runs | no interaction |

### Alternatives considered
| Option | Why not |
|---|---|
| Fill `records` with one row for answer runs | Consumers branch on `kind`; `records` means harvest rows. |
| Let the writer LLM set each field's status | Jev decides; the LLM writes. Status comes from `part`/`derive`/`fv`. |
| Ask Jev for the values directly | Jev returns probabilities, never text. |
| Per-token MCP fairness now | YAGNI (ruling); one shared token today. |
| Entity binding at discovery instead of a type constraint | Ill-posed on a listing of forty items; measured collapse from ~38 entities to 4 (CLAUDE.md invariant). |
| A page-level type noul that excludes a whole page's rows | The existing `p{j}` is a rescue, never an exclusion; a page title does not settle every row. |
| LLM-written type gloss at parse | One more call for a sentence code can template. |
| A code-side stop when a criterion is unverifiable | The stop is always a Jev verdict; the counts go to notes and the steer state. |
| Counting estimates toward the target by default | An estimate must never satisfy a strict criterion silently; the caller opts in. |
| Dropping the PDF browser fallback entirely | It is the only path for PDFs behind a challenge the browser session has solved. |

## Compatibility and rollout
- Additive serde fields: `ScoutReport.answer_fields`, `Stats.{cost_usd, pages_timed_out,
  deep_read_chunks, identity_fallback, records_estimated, type_excluded}`, `Mission.{type_constraint,
  deciding_field}`; none of these types has `deny_unknown_fields`. Old reports deserialize.
- New enum values: `ConstraintVerdict::Estimated` (`"estimated"` in `constraint_status`) and MCP
  status `"queued"`. A consumer matching the old value sets sees a new string. A report holding
  `"estimated"` cannot be parsed by a binary from before this change, so after a rollback a
  follow-up to such a run fails (download of the stored text still works).
- Behaviour changes for all callers: profile answers gain a website part (one more round
  possible); prose becomes a numbered list; list runs gain the type constraint (rows of the wrong
  type are excluded; the type must be supported for a row to be complete); MCP `start_search`
  queues instead of erroring when full.
- Rollout order (each step independently shippable): A0 + A4 + A9 → A6 → A1 (+ pinning) → A3 →
  A8 → A5 → A7 → B4 → B1 → B2 → B3. B4 lands first among the list changes so academic mode can
  rebase onto `rank_records`.
- Rollback: revert the branch; `WEBSCOUT_MCP_MAX_QUEUED=0` disables queueing (immediate
  `queue_full`, today's behaviour when the running slots are full).

### C. Edge (out of repo)
Document in `README.md` (the "From an AI assistant (MCP)" section), `ui/public/skills/webscout/SKILL.md`
and the "Connect AI tools" dialog copy (`ui/src/connect.js`): clients must send a browser-like or
library user agent; the Cloudflare zone in front of the public deployment blocks
`Python-urllib/*` with 403 (use `requests`/`httpx`, or set `User-Agent`). A WAF skip rule for
`/api/*` and `/mcp` is an owner decision (header).

## Failure modes and security
- `structure_answer`: the LLM sees only our own verified prose; a failed call or Jev ask yields
  `unverified` entries, never `found`. A value the writer invented in a marked sentence fails `fv`.
- `fields` option: strict name pattern and count; it changes field names, never accept/reject.
- `urls` option: caller-controlled fetch targets are an SSRF surface. Internal host names and IP
  literals in internal ranges are refused at validation. Residual risk: a public name that
  resolves to an internal address (DNS rebinding) is not caught, because obscura resolves on its
  own; the API and MCP are behind the login and the MCP token. Every pinned page is still
  injection-screened.
- Queue: bounded (`max_queued`); lock order `pending` → `jobs` → `job.state`, and settling never
  holds `pending`, so dispatch cannot deadlock with settle; dispatch is serialized by `pending`, so
  two settles cannot over-dispatch. A scout build failure at dispatch fails that job and
  dispatches the next. Queued jobs are lost on restart and said to be lost.
- Fetch deadline: a page cut by the deadline is counted and logged, never silently dropped.
  `spawn_blocking` keeps large PDFs and pages off the async workers.
- Deep read: more Jev spend on long documents, bounded at 2 pages × 40 chunks per run and only
  while parts are open; every chunk is injection-screened first.
- Binding: a misjudged `different` keeps the value (`unverified`) and says so; nothing is erased.
- Type constraint: a broad type ("companies", "platforms") may read `not_addressed` and block
  completion; measured by AC (q81, q101) before rollout. A failed check reads `not_addressed`,
  never `supports`.
- Estimates: never `Supports`, never complete, opt-in to count; labelled in value, status and note.

## Acceptance criteria
- [ ] AC1 (`cargo fmt --check && cargo test`): unit tests for
  - A0: `answer_parts` on `[official_website, general_contact_email]` keeps both; ElGamal
    `[name, publication_date, url]` unchanged; parse sets `entity_field = ""` for such answers.
  - A1: `field_status` table (all rows, NaN and `None`); `AnswerField` serde round-trip;
    `answer_fields` absent from JSON when empty; CSV for an answer; field pinning (pattern,
    count, replaces classifier fields, identity rule on harvest); `PartVerdict` read from
    `assess`.
  - A3: `RunQueue` push/position/remove/pop_ready; `queue_full` at a small max; cancel of a queued
    job; `refusal_for(Queued)`; lost-id message by clock prefix.
  - A4: `split_claims` on the -8 and -a answers skips header and delimiter rows; cited "Not found in
    the supplied sources. [2], [4]" is meta; `mark_unsupported` inserts before the last `|`; the
    synthesize prompt carries the list and "begin with the answer" lines.
  - A5: `domain_names_subject` (CEESG/ceesg.gal, COMB/comb.cat, AIPC/aipc.cat match; Vacaciones
    Permanentes/sistarcohabitatge.com mismatch); binding consequence mapping.
  - A6: `HttpMiss` routing (no browser for `Timeout`/`TooLarge` PDFs); deadline keeps partial
    results (fake backend).
  - A7: `offsite_document_candidates`; `reject_internal_host`; `urls` parsing; document detection.
  - A8: identity question template; fallback skipped with `seed_urls` and with no anchor.
  - A9: `Stats::total_cost_usd` (the cases of `src/main.rs:1141-1160` and `src/mcp.rs:1584`);
    simple `structuredContent` keys and footer.
  - B1: type constraint appended once, not duplicated, listable, skipped by
    `listability_questions`; `contradicts` excludes and counts `type_excluded`.
  - B2: `pair_eligible` used by both enrichment and counting (deciding field only until the
    criterion verifies); `enrich_order` keys; `decide{i}` parse incl. `none`/failure.
  - B3: `apply_enrich_recheck` and `merge_constraint_status` with `Estimated`; time-criterion
    nomination; `is_complete_or_estimated`; `record_status` wording; early-note counts.
  - B4: `rank_records` order on a fixture covering every key; `RecordOrder::General` is a no-op.
- [ ] AC2 live re-runs (release build, `source env`, standard preset unless stated, results in
  `.delivery/2026-12-12-crm-feedback/results.md` with run ids):
  - -6: `complete`; `answer_fields` has all nine requested fields with `official_website`
    `found`; ≤ 30 s.
  - -7: a note names sistarcohabitatge.com and the binding verdict; `official_website` is present
    in `answer_fields` (not silently dropped).
  - -8 and -a: no `[unsupported]` on a header row or after a row's closing `|`; any table parses
    (header cells = delimiter cells); answer is a numbered list.
  - -c: outcome `partial`, `stats.identity_fallback = true`, the answer says what Voliaks d'Oliana
    is with citations, every `answer_fields` entry `not_found`.
  - -f with `preset: quick`: ≤ 40 s; any page over 10 s appears in the info log.
  - -11 (the original request): ≥ 10 rows that are col·legis (checked by hand) with status
    `complete` or `estimated: …`, ≤ 6 min, ≤ $0.40; no SLP/SCP row and no association among the
    first 20 rows. Rerun with `allow_estimates: true`: target met, note states how many rows meet
    the criterion by estimate, ≤ 6 min, ≤ $0.40.
  - Lead-list simple variant (`lead_simple`'s request): `complete`, ≥ 10 complete col·legis, the
    first 10 rows all col·legis, ≥ 70% of rows name a col·legi/colegio/consell (baseline 29%),
    ≤ 200 s, ≤ $0.35.
  - Type-gate regression: q81 still yields ≥ 60 of the 62 NEOTEC grantees; q101's complete count
    is not lower than a run of the parent commit on the same day.
- [ ] AC3 MCP queue, local server with `WEBSCOUT_MCP_MAX_RUNNING=4`: 10 concurrent
  `start_search` calls are all accepted (no tool error); 4 report `running` and 6 `queued` with
  positions 1-6; positions only decrease; all 10 end `finished`; cancelling a queued one returns
  `cancelled` with zero cost and moves the others up; `list_searches` shows `queued`.
- [ ] AC4 the MCP `simple` result of a finished run carries `structuredContent.cost_usd` equal to
  `stats.cost_usd`, and NDJSON `result` carries `answer_fields`.
- [ ] AC5 README, SKILL.md and the connect dialog state the user-agent requirement (grep).

## Constraints
- Jev decides, the LLM writes: statuses, binding, type, deciding field, estimates and stops are
  Jev verdicts; the LLM only copies values and writes prose and queries.
- A failed guard is never an open door: failed asks read `unverified`, `not_addressed` or `none`.
- No time limits on runs (the fetch deadline bounds one fetch call, not a run); no hardcoded
  secrets; today's date stays in every date-sensitive state (the `d{n}` state carries it).
- Comments 1-3 lines with measured reasons; CLAUDE.md and README updated in the same change for
  every behaviour above; conventional commits, no AI attribution; no push or deploy without the
  owner's OK.
- Coordinate with `docs/specs/2026-12-12-academic-mode-design.md` through the functions named in
  "Composition with academic mode"; do not edit the same comparator, predicate or request twice.

## Open questions
- none
