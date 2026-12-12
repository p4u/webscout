# Academic mode: design

Status: draft   Class: architectural
Owner decisions (2026-12-12): the planner (not the user) selects the scholarly domains; preprints
are allowed but labelled; base on Parallel and add free APIs where worth it; it must handle
elaborate paper lists ("relevant papers for a state-of-the-art on X, only after 2010") and other
scholarly questions ("is the concept 'Shamir masked shares' known?"); tests designed and graded by
an independent Fable evaluator, iterated; optimise cost and time.

## Problem
Measured 2026-12-12 (`/tmp/acad`): webscout answers scholarly questions from whatever the open web
ranks first. "STEP 1 mean weight change at week 68" was answered correctly but cited a cardiology
society summary (acc.org), not the NEJM paper. Pinned to the Transformer arXiv PDF, it answered
28.4 BLEU but claimed the paper does not give the previous best: answers screen only the first 6
chunks + the last (`Tunables::chunk_cap`, `src/config.rs:746`), so a paper's results tables are
never read. Nothing knows a source is a paper, a preprint, or retracted; a list of papers has no
bibliographic metadata path (year, venue, citations) other than generic web enrichment.

Measured building blocks:
- Parallel with `source_policy.include_domains` (16 scholarly domains): ~0.55 s, returns
  full-text excerpts from paper pages/PDFs, tables included (NeurIPS Table 2, NEJM Table S2).
  Limit 200 domain entries; `after_date` filters by publication date (Search API).
- OpenAlex works search (free, anonymous with `mailto`, optional free key): 1.2-1.5 s, exact hits
  with year, venue, type, `cited_by_count`, authors, abstract, `is_retracted`
  (Shamir 1979 CACM, 16,099 cites; Transformer NeurIPS 2017, 131,834). Anonymous access was
  429-throttled once under load.
- Crossref: DOI-level retraction data (Retraction Watch) in 0.4 s; title search is unreliable
  (Shamir 1979 and the Transformer paper not among the top hits).
- arXiv API id lookup: 156 ms. Europe PMC full text: 11-52 s (too slow for the critical path).
  Semantic Scholar: 429 without a key.

## Goals
1. An academic mode, switched on automatically when the request is about scholarly literature
   (and forceable on/off by an option), in the CLI, API, MCP and UI.
2. Search goes to scholarly sources: Parallel restricted to planner-chosen domains, plus an
   OpenAlex discovery lane; a publication-date lower bound from the request is applied server-side.
3. Papers are read deeply enough to reach results sections and tables.
4. Every paper source carries bibliographic metadata (title, first authors, year, venue, DOI or
   arXiv id, citation count, preprint flag); preprints are labelled in the answer and output;
   retracted papers never support a claim or count as a list item, and are reported.
5. Paper lists ("state-of-the-art on X after 2010") return papers with title, authors, year, venue,
   link, citations, filled from OpenAlex rather than per-field web searches, with the year
   constraint verified per paper.
6. Concept and existence questions are answered honestly: whether the exact term appears in the
   literature, what close established concepts exist (cited), never an invented definition.
7. Measurably cheap and fast: per-run cost and wall time on the evaluator's battery recorded and
   tuned; no regression for non-academic runs.

## Non-goals
- No user-chosen domain lists (owner decision). No paywall bypass: a paper whose full text is not
  reachable is used through its abstract/excerpts only, and the answer says so when it matters.
- No Semantic Scholar or Europe PMC lane (key/latency), no Firecrawl research index (paid vendor).
- No citation-graph exploration (references/cited-by walks) in this version.

## Design

### Activation
- `Mission.academic: bool`. Set by the classifier (`parse_mission` schema gains `academic`:
  "the request asks about scholarly literature: papers, studies, trials, preprints, citations, the
  state of the art, or whether a scientific/technical concept is known in the literature"). The
  existing Jev parse audit covers it (`faithful`).
- Option `academic: auto | on | off` (catalogue `basic` group, default `auto`; CLI
  `--academic <auto|on|off>`, env `WEBSCOUT_ACADEMIC`). `on`/`off` override the classifier.

### Scholarly plan (planner writes, code validates, Jev checks the date)
- One planner call at run start when `academic`: `{domains: [..], after_date: "YYYY-MM-DD"|null,
  openalex_search: string}`. Domains: the scholarly sites where this topic's papers live
  (publishers, preprint servers, proceedings, society sites, PubMed/PMC, arXiv; e.g.
  cryptography → `eprint.iacr.org`, `iacr.org`, `link.springer.com`, `dl.acm.org`,
  `ieeexplore.ieee.org`, `arxiv.org`). Code keeps syntactically valid hostnames (optionally with
  a path prefix), deduplicated, at most `ACADEMIC_MAX_DOMAINS = 60`; if the call fails or keeps
  fewer than 5, a code constant core list (arxiv.org, openreview.net, aclanthology.org,
  proceedings.neurips.cc, proceedings.mlr.press, pubmed.ncbi.nlm.nih.gov, pmc.ncbi.nlm.nih.gov,
  europepmc.org, biorxiv.org, medrxiv.org, nature.com, science.org, sciencedirect.com,
  link.springer.com, onlinelibrary.wiley.com, dl.acm.org, ieeexplore.ieee.org, jstor.org,
  ssrn.com, eprint.iacr.org) is merged in.
- `after_date` is applied only when Jev confirms it: one noul over `{request, after_date}` — does
  the request restrict sources to those published on or after this date? — at ≥ 0.7. A wrong
  date silently hides valid papers, so an unconfirmed one is dropped (search unfiltered; the
  constraint, if any, is still checked per record).

### Search
- The Parallel lane gains a per-run source policy (`include_domains`, `after_date`), set once the
  scholarly plan exists; the search cache key includes a hash of the policy.
- New `LaneEngine::OpenAlex` (lane id `openalex`), enabled only for academic runs: one request
  per query to `/works?search=<query>&filter=from_publication_date:<after_date>` (when set),
  `per-page = limit (≤ 25)`, `select` of the needed fields, `mailto` from `WEBSCOUT_CONTACT_EMAIL`
  (default `webscout@vocdoni.org`), `api_key` from `OPENALEX_API_KEY` when set. Hit: url = DOI
  link, else the landing page, else the OpenAlex id; title; snippet = the abstract rebuilt from
  `abstract_inverted_index`, cut to 600 chars, prefixed with `year · venue`. A 429/5xx retries
  once after 1.5 s; failure yields no hits (the Parallel lane still runs).

### Reading papers
- Answer-path chunk cap for academic runs: `Tunables::academic_max_chunks_per_page`
  (initial 20, tuned on the battery); harvest cap unchanged.
- `arxiv.org/abs/<id>` urls are fetched as `arxiv.org/pdf/<id>` (the abs page holds only the
  abstract; the PDF path is already supported).

### Paper metadata (code fetches, code matches, guards act)
- `src/scholar.rs`: `resolve(url, title, text_head) -> Option<PaperMeta>`:
  DOI from the url or text (regex) → OpenAlex `/works/doi:<doi>`; arXiv id from the url →
  OpenAlex `/works/doi:10.48550/arxiv.<id>` (fallback arXiv API); else OpenAlex title search,
  accepted only if the normalised titles are equal (case/punctuation/whitespace folded) — no
  fuzzy acceptance. `PaperMeta { title, authors (first 3), year, venue, doi, arxiv_id,
  openalex_id, cited_by, kind: journal|conference|preprint|book|other, is_retracted }`. Preprint
  = OpenAlex type `preprint`/`posted-content`, or a preprint-server domain (arxiv, biorxiv,
  medrxiv, ssrn, eprint.iacr.org, preprints.org, osf.io, researchsquare). Results cached per run.
- Answers: sources are resolved before writing; a retracted paper's passages are removed from the
  writer's evidence and reported in a note; the writer is told which sources are preprints
  ("label them as not peer-reviewed") and gets year/venue per source. `ScoutReport.papers:
  BTreeMap<url, PaperMeta>` (additive, serde default) carries the metadata to all renderers.
- Lists: when `academic` and the mission is a harvest of papers (entity type names papers,
  articles, studies, publications, preprints), fields are normalised to
  `title, authors, year, venue, link, citations` plus any field the request asked for. Each
  record is resolved (by its link, else its title); resolved bibliographic fields are filled with
  provenance `openalex` (grounding 1.0 only for an exact match), replacing per-field web
  enrichment for those fields. Retracted → excluded and counted (`stats.retracted_excluded`).
  Preprints keep a `preprint: yes` field. Year constraints are checked with the existing
  constraint re-check on the resolved year.

### Writing
- Academic writer note: cite papers, give year and venue when known, label preprints as not
  peer-reviewed, distinguish a result a paper reports from a claim it cites; for concept or
  term questions, say whether the exact term appears in the sources and name the closest
  established concepts with citations, never define an unattested term.

### Interfaces
- API/MCP option `academic` (catalogue, `basic` group). UI: the toggle from the catalogue;
  sources show "preprint", year, venue and citations when `papers` has them; a retracted-source
  note renders like other notes.
- Stats: `academic: bool` in the run summary, `papers_resolved`, `retracted_excluded`.

### Cost and time
- OpenAlex and arXiv are free; one OpenAlex call per source/record, cached per run, concurrency
  bounded (`SCHOLAR_CONCURRENCY = 8`); resolution replaces web enrichment for bibliographic fields.
- `after_date` filtering server-side; academic chunk cap tuned on the battery against Jev spend.
- Targets recorded after tuning (battery medians): answer ≤ 40 s and ≤ $0.03; list ≤ 4 min.

## Compatibility
- Additive fields with serde defaults (`Mission.academic`, `ScoutReport.papers`, stats). Non-academic
  runs make no OpenAlex calls and send no source policy (unit-tested). Option default `auto`.

## Failure modes and security
- OpenAlex/arXiv down or throttled → no metadata (sources shown without it), no OpenAlex lane;
  never an error. A failed retraction lookup does not mark a paper retracted; it is reported as
  "metadata unavailable".
- Planner domain list is LLM output: validated hostnames only, capped; it can only narrow search.
- Third-party text (abstracts, excerpts) is screened like any page before the writer sees it.

## Acceptance criteria
- [ ] AC1: fmt + tests green; unit tests for: classifier field plumbing and option override,
      domain validation + fallback merge, after_date confirmation gate (pure), Parallel body with
      source policy, cache key includes the policy, OpenAlex hit mapping (inverted-index abstract
      rebuild, 600-char cut), DOI/arXiv id extraction, exact-title match only, preprint/retraction
      classification, retracted evidence removal (pure), paper field normalisation.
- [ ] AC2: the evaluator's battery (16 questions, `.delivery/academic-mode/test-battery.md`) is run
      and graded by Fable; iterate until the evaluator's pass rate and medians are recorded and no
      hallucination failure remains.
- [ ] AC3: the battery's cost and time medians are recorded before and after tuning in
      `.delivery/academic-mode/results.md`, with the chosen chunk cap and lanes justified.
- [ ] AC4: a non-academic run issues no OpenAlex request and no source policy (log/stat check).

## Constraints
- Jev decides, the LLM writes; a failed guard is never an open door; today's date in every
  date-sensitive state; comments 1-3 lines with measured reasons; conventional commits, no AI
  attribution; no push/deploy without the owner's OK.

## Open questions
- none
