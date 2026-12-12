# Follow-up questions: design

Status: draft   Class: architectural
Owner decisions so far (2026-12-12): follow-ups on answer **and** list runs; evidence first (search
only when Jev judges the carried evidence insufficient); the web UI restores a thread from a link.

## Problem
Every run is standalone. After an answer ("Who is ANFAC's director general?") the only way to ask
"since when?" is a new search that has to rediscover everything, and the new question alone is
ambiguous. Neither the web UI, the HTTP API nor the MCP server can attach a question to an earlier
run. Two gaps make it worse today:
- Web UI runs are never persisted: `/api/search` puts the finished run in the in-memory store only
  (`src/api.rs:1716-1721`, max 20 runs, `src/api.rs:55`), so a UI answer is gone after 20 runs or any
  restart (every deploy). MCP runs go through `store_run` (`src/mcp.rs:880`) and are written to
  `<data dir>/reports/<id>.json` (`src/api.rs:1097`, newest 500 kept).
- Evidence scores are relative to the question they were gathered for (`Passage.supports`,
  `part_support`, `currency`; `src/types.rs:293`), so prior evidence cannot be reused as-is.

## Goals
1. A user can ask a follow-up to any finished run (answer or list) from the web UI, the HTTP API and
   the MCP server, and the answer takes the earlier turns (questions, answers, sources) into account.
2. A follow-up that the conversation's existing evidence already answers is answered without a web
   search; one it does not answer searches only as needed, with the existing evidence kept in the pool.
3. Follow-ups chain: a follow-up can itself be followed up, and the thread is recoverable from the
   id of its last run, after restarts.
4. The web UI shows the conversation as stacked turns (question, answer, its sources) with a
   follow-up box under the last answer, and a link (`?run=<id>`) reopens the whole thread.
5. Every existing guard still applies to follow-up answers: injection screening of every passage the
   writer sees, per-claim checking, outcome downgrades, Jev decides / LLM writes.

## Non-goals
- A follow-up that is itself a list request ("now find their phone numbers") runs as a new list run
  from the rewritten request; it does not extend or re-enrich the prior list's records.
- No multi-user ownership of threads: any caller authorised for the API/MCP can follow up any stored
  run (the deployment is single-tenant behind one password / one MCP token).
- No editing or deleting turns, no branching UI (the API allows two follow-ups of the same run; the
  UI shows the thread of the run it opened).
- No streaming of partial answer text.

## Current state
- Entry point: `Scout::run(&self, query)` (`src/scout.rs:4630`) → `parse_mission(query)`
  (`src/scout.rs:4780`) → `run_answer` (`src/scout.rs:8156`) or the harvest loop.
- Pinned evidence already exists for the CLI: `Scout.seed_urls` (`src/scout.rs:4560-4565`); the
  answer loop fetches and screens them and skips search (`src/scout.rs:8186-8216`). The HTTP API
  hard-codes `seed_urls: Vec::new()` (`src/api.rs:1414-1416`).
- Screening: `screen_page` (`src/scout.rs:9519`) chunks a page and calls `screen_passages(question,
  chunks, time_sensitive, page_title, parts)` (`src/scout.rs:10382`), which asks support, injection,
  optional currency and one literal part noul per answer part.
- Assessment and writing: `assess` (`src/scout.rs:9101`), `answer_verdict` (`9152`),
  `select_for_answer`/`select_evidence` (`9192`/`4323`, `EVIDENCE_CAP = 14`, `MAX_PER_SOURCE = 3`,
  `EVIDENCE_TEXT_CHARS = 4_000`), `synthesize(mission, evidence, extra)` (`9220`; `extra` is the
  only hook for extra writer instructions), `verify_answer` (`8864`), per-claim checks
  (`8714-8750`).
- Output: `ScoutReport` (`src/types.rs:959`) holds `query`, `mission`, `outcome`, `records`,
  `answer`, `evidence` (full passages), `sources` (URLs), `notes`, `stats`. Its `json` rendering is
  what `persist_report` writes and `load_run` (`src/api.rs:1277`) reads back.
- HTTP: `SearchRequest { query, options }` (`src/api.rs:1537`), handler `search` (`1598`), NDJSON
  events `accepted` (carries `run_id`), `progress`, `usage`, `stats`, `result` (no `run_id`),
  `error`. Downloads at `/api/runs/{run_id}/download` (`1757`), memory first then disk.
- MCP: `search` / `start_search` take `query` + options (`src/mcp.rs:566`, `584`); the job id is the
  run id (`src/mcp.rs:832`); `get_search_result` falls back to `load_run` (`1099-1117`).
- UI: `streamSearch({query, options})` (`ui/src/api.js:152`), `run()` (`ui/src/main.js:399`),
  `showResult` (`627`), `renderSources` (`810`); state keeps only the last run (`130-171`).

## Design

### Thread model
- A run may name a parent: `follow_up_of: <run id>`. The thread of a run is the chain of
  `follow_up_of` links back to the first run, at most `MAX_THREAD_TURNS = 20` runs deep (a deeper
  request is refused with a clear error).
- `ScoutReport` gains one additive field (serde default, skipped when `None`):
  ```rust
  pub follow_up: Option<FollowUp>,
  pub struct FollowUp {
      pub of: String,          // parent run id
      pub question: String,    // the follow-up as the user typed it (also `report.query`)
      pub standalone: String,  // the rewritten, self-contained question (`mission.query`)
  }
  ```
  Old reports deserialize with `follow_up: None`; old readers ignore the field.
- Web UI runs are persisted exactly like MCP runs (`store_run`), so every run can be a parent after
  a restart. A parent that is missing (pruned past the 500-report cap, or never existed) makes the
  follow-up fail before any work with `previous run <id> is no longer available`.

### Context handed to a follow-up run (`ThreadContext`)
Built by the API/MCP layer from stored reports, passed to `Scout` (new field, `None` for a normal
run):
- `turns`: the last `CONTEXT_TURNS = 4` turns, oldest first, each `{question, answer}` where
  `answer` is the prose answer truncated to 1,500 chars, or for a list run a one-line summary
  (`"a list of N <entity_type> with fields a, b, c"`, from `Stats::records_found` and `mission`).
- `passages`: the parent run's evidence plus, for a list parent, its records rendered as passages
  (below); capped at `CARRIED_PASSAGES = 60` by the parent's `passage_rank` order. Because a
  follow-up report's `evidence` includes the carried passages it kept, evidence flows down the
  thread without walking it.
- Records → passages: complete records first, then the rest, at most 500 records, grouped 25 per
  passage. Each line is `"<entity>: field=value; field=value (source: <url>)"`, each value's source
  being its `provenance` URL when present, else `record.source_url`. The passage's `url` is the
  parent run's download link (`/api/runs/<parent id>/download?format=csv`) and its `title`
  `"Results of the earlier list: <query>"`, so a citation leads to the list and each line carries its
  own page.

### Follow-up run flow (in `Scout`)
1. **Rewrite (planner LLM writes, Jev audits).** One planner call turns `turns` + the follow-up into a
   standalone question (`{"standalone": string}`, today's date in the prompt). Jev audits it with one
   noul: does `standalone` ask exactly what `follow_up` asks, read in the context of `conversation`,
   with nothing added or dropped? Below 0.5 the rewrite runs once more with the auditor's verdict
   noted; the higher-scoring one is kept, and a still-failing one adds a report note. A failed rewrite
   call falls back to the follow-up text itself plus a note (never an error).
2. **Parse.** `parse_mission(standalone)` as today. If it classifies as a list request, the run
   proceeds as a normal harvest from `standalone` (non-goal: no record reuse); steps 3-4 apply to
   answer missions only.
3. **Re-score carried evidence (Jev).** The carried passages are screened with `screen_passages`
   against the new mission (support, injection, currency when time-sensitive, part nouls). Passages
   failing the injection screen are dropped and counted as quarantined, as for any page. Survivors
   seed the evidence pool.
4. **Evidence first.** Before the first search round, `assess_selected` runs on the seeded pool. If
   the verdict is answered (the existing `answered` ≥ 0.70 rule, all parts judged, as the loop's own
   stop uses) the search loop is skipped. Otherwise the normal loop runs with the pool pre-filled;
   its rounds, ceilings and stops are unchanged.
5. **Write.** `synthesize` gets a `conversation` note via its `extra` argument: the earlier turns
   (question + truncated answer) and the instruction that it answers the latest question, may refer to
   earlier turns, and must still cite every claim to the numbered sources below. Claim checking,
   stale/unsupported checks and outcome rules are unchanged; a claim supported only by an earlier
   answer and not by a source is marked `[unsupported]` like any other.
6. **Report.** `report.query` = the follow-up as typed, `report.mission.query` = standalone,
   `report.follow_up` = `FollowUp {..}`; `stats` gains `carried_passages` (seeded after re-screening)
   and `searched: bool` is derivable from existing `queries_issued`.

### Interfaces
- **HTTP** `POST /api/search` body gains `follow_up_of: Option<String>` (top level, beside `query`).
  Validated with `safe_run_id`; unknown/pruned → 404 JSON error before streaming; deeper than 20 →
  400. The `result` NDJSON event gains `run_id` (the UI needs it for the next follow-up and the link).
- **HTTP** `GET /api/runs/{run_id}/thread` (behind `require_login` like every `/api/*` route)
  returns `{"turns": [<result-shaped object + run_id + query>, ...]}`, oldest first, for the UI to
  restore a thread. Built from stored reports by following `follow_up_of`.
- **MCP** `search` and `start_search` gain an optional `follow_up_of` string ("the request_id of an
  earlier search to continue"); `INSTRUCTIONS`, the tool descriptions and the `next` hint on a
  finished result tell the client it can ask a follow-up with `follow_up_of: <request_id>`.
  `get_search_result` (full detail) includes `follow_up_of` and the standalone question when set.
- **UI** keeps a `thread: [{runId, query, result}]`. After a result it shows a follow-up input under
  the last answer; submitting streams a new run with `follow_up_of = last runId` and appends a turn.
  "New search" clears the thread. The URL carries `?run=<last run id>`; loading it calls the thread
  endpoint and renders every turn. Each turn renders its own answer, notes and numbered sources
  (citation links scoped to that turn).

### Alternatives considered
| Option | Why not |
|---|---|
| Client resends the whole history every call (chat-completions style) | Clients would have to carry evidence passages; MCP clients would bloat their context; server-side ids (OpenAI `previous_response_id`) avoid it. |
| Always search on every follow-up (Perplexity style) | Owner chose evidence first; clarifications ("since when?") are answered in seconds from evidence already screened, and Jev decides when it is not enough. |
| Give the writer the prior answers as citable sources | An earlier answer is LLM output; citing it would let a claim be "supported" by our own prose. Only passages from pages (or the list's records, which carry their page) are citable. |
| One passage per list record | `EVIDENCE_CAP = 14` would let the writer see 14 records; aggregate questions ("how many are in Zaragoza?") need the list. Grouped table passages fit 350 records into the cap. |

## Compatibility and rollout
- `ScoutReport.follow_up` and the `stats.carried_passages` counter are additive with serde defaults;
  reports written before the change load unchanged; old clients ignore the new fields.
- `SearchRequest.follow_up_of`, the MCP `follow_up_of` input, the `run_id` in the `result` event and
  the thread endpoint are additive; existing requests behave exactly as before.
- Persisting UI runs adds up to 500 report files in `<data dir>/reports` (the existing cap), shared
  with MCP runs.
- Rollback: revert the commits; stored reports with `follow_up` still load in the old code:
  `ScoutReport` (`src/types.rs:959`) has no `deny_unknown_fields`, so serde ignores the field.

## Failure modes and security
- Unknown, malformed or pruned parent id → request refused before any work (400/404, MCP tool error).
- Carried passages are re-screened for injection like any fetched page; a stored report is trusted
  only as far as the screening that runs again on it.
- The rewrite is LLM output and is audited by Jev; a bad rewrite cannot silently change the question
  (note + better-scoring choice).
- Thread depth is capped (20) and carried context is capped (4 turns, 60 passages, 500 records) so a
  long thread cannot grow requests without bound.
- A failed Jev call on re-screening drops the carried passages (a failed guard is never an open door)
  and the run searches normally.
- Concurrency: follow-ups only read stored reports; two follow-ups of the same parent are independent
  runs.

## Acceptance criteria
- [ ] AC1: `cargo fmt --check` and `cargo test --release` pass; new unit tests cover records→passages
      rendering and grouping, `ThreadContext` building from a chain of stored reports (depth cap,
      missing parent), the follow-up request validation (bad id 400, unknown 404, depth 400),
      `ScoutReport` deserializing with and without `follow_up`, and the MCP tool schemas exposing
      `follow_up_of`.
- [ ] AC2: (live) an answer run then a follow-up "and since when?" via `POST /api/search` returns an
      answer to the standalone question, with `follow_up` set in the stored report.
- [ ] AC3: (live) a follow-up that the parent's evidence answers completes with
      `stats.queries_issued == 0` (no search) and outcome `complete` or `partial`.
- [ ] AC4: (live) a follow-up to a list run ("which of these are in <place>?") answers from the list's
      records and cites the list passage.
- [ ] AC5: (live) the same flow through MCP `search` with `follow_up_of`, and `get_search_result`
      shows the follow-up.
- [ ] AC6: (live, browser) the UI shows stacked turns with a follow-up box; reloading `?run=<id>`
      restores all turns; "New search" clears the thread.
- [ ] AC7: a UI run survives a server restart (its report is on disk and a follow-up to it works).

## Constraints
- Jev decides, the LLM writes: the rewrite and the answer are LLM output; whether the rewrite is
  faithful, whether evidence suffices, and every claim's support are Jev verdicts.
- A failed guard is never an open door (re-screening failure drops carried passages).
- No time limits; follow the repo's comment conventions (CLAUDE.md "Conventions", 1-3 line
  comments); measured reasons in comments where a limit is set.
- Commits: conventional `type(scope): lowercase summary`, no AI attribution or co-author trailers.
- No push, tag or deploy without the owner's explicit OK.

## Open questions
- none
