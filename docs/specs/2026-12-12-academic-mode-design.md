# Academic mode: design

Status: audited (spec audit 2026-12-12: REWORK, F1-F23 folded in)   Class: architectural
Owner decisions (2026-12-12): the planner (not the user) selects the scholarly domains; preprints
are allowed but labelled; base on Parallel and add free APIs where worth it; it must handle
elaborate paper lists ("relevant papers for a state-of-the-art on X, only after 2010") and other
scholarly questions ("is the concept 'Shamir masked shares' known?"); tests designed and graded by
an independent Fable evaluator, iterated; optimise cost and time.
Controller rulings (owner may override):
- F4: the source policy is **not** applied to the page loop of list (harvest) runs. Records found
  on pages are resolved against OpenAlex (by id, else exact title, see Paper metadata) and only
  resolved papers count as papers.
- F9: an `unknown` retraction status caps the answer at `Partial` only for a cited source that is
  a paper (it carries a DOI, an arXiv id or a PubMed/PMC id) whose retraction lookup failed; a
  source that is not a paper gets no cap. Retracted = OpenAlex `is_retracted` OR, for a DOI,
  Crossref `updated-by` holding an entry of `type: retraction`; both are asked.

## Problem
Measured 2026-12-12 (`.delivery/2026-12-12-academic-mode/measurements/`, copied from `/tmp/acad`):
webscout answers scholarly questions from whatever the open web ranks first. "STEP 1 mean weight
change at week 68" was answered correctly but cited a cardiology society summary (acc.org), not
the NEJM paper (`t-web.json`). Pinned to the Transformer arXiv PDF, it answered 28.4 BLEU but
claimed the paper does not give the previous best (`t-pdf.json`, `t-pdf.log`: "1 pages · 7
chunks"): answers screen only the first 6 chunks + the last (`Tunables::chunk_cap`,
`src/config.rs:746`; cap 7 at `:671`; `head_and_tail`, `src/scout.rs:952`), so a paper's results
tables are plausibly never read (not yet shown by a re-run at a higher cap; AC8). Nothing knows a
source is a paper, a preprint, or retracted; a list of papers has no bibliographic metadata path
(year, venue, citations) other than generic web enrichment.

Measured building blocks:
- Parallel Search with a source policy (16 scholarly domains, `par.json`): ~0.55 s, returns
  full-text excerpts from paper pages/PDFs, tables included (NeurIPS Table 2, NEJM Table S2);
  results carry `publish_date` (null for one PMC article). Documented, not measured
  (docs.parallel.ai/resources/source-policy, read 2026-12-12): the policy sits at
  `advanced_settings.source_policy` with `include_domains` (domains or domain/path prefixes, at
  most 200 entries) and `after_date` (`YYYY-MM-DD`, Search API only, "earliest publication
  date"); an unknown key is a 422. The request body of `par.json` was not saved (AC0).
- OpenAlex: a works **search** costs $0.001; without a key the budget is $0.10/day shared per IP
  (100 searches) and `mailto` does not raise it; a free key has its own $1/day (1,000 searches).
  A **lookup by id** (`/works/doi:…`, `/works/pmid:…`) costs $0. 1.2-1.5 s per search. A 429
  carries `retryAfter` (30 s when measured). (`oa.json` `meta.notice`, `openalex.json`; live
  headers `x-ratelimit-cost-usd`.) Records carry year, venue, type, `cited_by_count`, authors,
  abstract, `is_retracted` (Shamir 1979 CACM, 16,099 cites; Transformer NeurIPS 2017, 131,834,
  `type: conference-paper`, `doi: 10.48550/arxiv.1706.03762`). Searching a question as written
  returns nothing ("is the concept "Shamir masked shares" known": count 0) or the paper's
  neighbours (STEP 1 query: STEP 1 extension, STEP 3, STEP 4).
- Crossref: `/works/<doi>` carries Retraction Watch updates in `updated-by`: the Wakefield paper
  lists one `type: correction` and one `type: retraction` (`cr-updated-by.json`, live
  2026-12-12; the notices' `update-to` side in `cr-retr.json`). Crossref title search returned
  commentaries and peer-review records ahead of the paper for the two titles tried
  (`crossref.json`, `cr.json`).
- arXiv API id lookup works (`ax.xml`, `id_list=1706.03762`; its timing was not kept). Europe
  PMC full text: 11-52 s (too slow for the critical path). Semantic Scholar: 429 without a key
  (`s2.json`).

## Goals
1. An academic mode, switched on automatically when Jev judges the request to be about scholarly
   literature (and forceable on/off by an option), in the CLI, API, MCP and UI.
2. Answer runs search scholarly sources: Parallel restricted to Jev-admitted planner domains
   unioned with a fixed core list, plus an OpenAlex discovery step; a Jev-confirmed
   publication-date lower bound is applied server-side.
3. Papers are read deeply enough to reach results sections and tables; a paper whose full text
   cannot be read contributes its screened excerpts or abstract, labelled as such.
4. Every paper source carries screened bibliographic metadata (title, first authors, year, venue,
   DOI or arXiv id, citation count, kind, retraction status); preprints are labelled in the
   answer and output; a retracted paper is labelled, never supports a claim alone and never
   counts as a list item unless the request asks for retracted papers; all are reported.
5. Paper lists ("state-of-the-art on X after 2010") return papers with title, authors, year,
   venue, link, citations, filled from OpenAlex rather than per-field web searches, with the year
   constraint verified per paper.
6. Concept and existence questions are answered honestly: whether the exact term is attested is
   measured by code, close established concepts are named only from cited passages, never an
   invented definition.
7. Measurably cheap and fast, with figures that can fail (AC3), and no regression for
   non-academic runs (AC4, AC6).

## Non-goals
- No user-chosen domain lists (owner decision). No paywall bypass: a paper whose full text is not
  reachable is used through its screened excerpts or abstract only, labelled (Reading papers).
- No Semantic Scholar or Europe PMC lane (key/latency), no Firecrawl research index (paid vendor).
- No citation-graph exploration (references/cited-by walks) in this version.

## Design

### Activation
- `Mission.academic: bool` (`#[serde(default)]`). **Jev decides it**: the parse-audit request
  (`src/scout.rs:5620-5664`) gains one noul, `academic`, over `{request}`: "Is `request` asking
  about scholarly literature — papers, studies, trials, preprints, citations, the state of the
  art of a research topic, or whether a scientific or technical concept is known in the
  literature?" Under `auto`, `academic = noul ≥ 0.7`; a failed or insane answer is `false` (the
  open web is the safe side). The classifier schema is unchanged. `reparse_mission` copies the
  flag from the first mission, as it does `time_sensitive` (`src/scout.rs:6029-6032`).
- Option `academic: auto | on | off` (default `auto`). `on`/`off` override Jev and skip the noul.
- Under `auto` only: if round 1 of an answer run keeps no evidence, the source policy is dropped
  for the rest of the run (between rounds, see Search) and a note says so ("no scholarly source
  answered; searched the open web"). Under `on` the policy is never dropped.

### Scholarly plan (planner writes, code normalises, Jev admits and confirms)
- One planner call per academic run, made after the follow-up evidence-first check
  (`evidence_first_stop`, `src/scout.rs:4645`, used at `:8826-8850`) and before the first search.
  Skipped (core list alone, no `after_date`, no `openalex_search`) for `simple` missions, `--url`
  runs, `--no-plan`, and follow-ups answered from carried passages. Prompt: the request and
  today's date, nothing else (no page text). `Ask::timeout(SMALL_CALL_TIMEOUT)`
  (`src/scout.rs:2824`), thinking off. Output `{domains: [..], after_date: "YYYY-MM-DD"|null,
  openalex_search: string}`. On list runs `domains` is ignored (controller ruling F4) and not
  sent to Jev.
- Code reduces each domain to a bare lowercase hostname (scheme, path, port, wildcard and
  credentials stripped; IP literals, single-label names and names over 253 chars dropped),
  de-duplicates, and keeps at most `ACADEMIC_MAX_DOMAINS = 60`. No path prefixes are ever sent.
- **Jev admits them**: one batched request, one noul per planner domain not in the core list
  ("Is `domains[i]` a site that publishes, hosts or indexes scholarly literature — a publisher,
  journal, proceedings, preprint server, society or bibliographic index?"), kept at ≥ 0.5. A
  failed ask keeps none of them.
- The core list is **always** merged in and never depends on the planner: arxiv.org,
  openreview.net, aclanthology.org, proceedings.neurips.cc, proceedings.mlr.press,
  pubmed.ncbi.nlm.nih.gov, pmc.ncbi.nlm.nih.gov, europepmc.org, biorxiv.org, medrxiv.org,
  nature.com, science.org, sciencedirect.com, link.springer.com, onlinelibrary.wiley.com,
  dl.acm.org, ieeexplore.ieee.org, jstor.org, ssrn.com, eprint.iacr.org, nejm.org,
  thelancet.com, jamanetwork.com, bmj.com, cell.com, pnas.org, academic.oup.com,
  journals.aps.org, usenix.org, dblp.org.
- `after_date` is the first day a qualifying paper may be published: "after 2010" and "since
  2011" are `2011-01-01`; "from 2010", "2010 onwards" are `2010-01-01`; "the last five years" is
  today minus five years. It is applied only when Jev confirms it: one noul over
  `{request, today, after_date}` — "Does `request` restrict the sources to those published on or
  after `after_date`, counting from `today` where the request is relative?" — at ≥ 0.7, asked in
  the same request as the domain nouls. Unconfirmed or failed: dropped (search unfiltered; a
  year constraint, if any, is still checked per record). A wrong date silently hides valid
  papers, which is why only a confirmed one is sent.

### Search: the source policy (answer runs only)
- `SourcePolicy { include_domains, after_date }` is applied on the Parallel lane only, and only on
  academic **answer** runs. List runs send no policy to any lane (controller ruling F4).
- Request body, as documented: `{"search_queries": [q], "mode": …, "max_chars_total": …,
  "advanced_settings": {"max_results": n, "source_policy": {"include_domains": [...],
  "after_date": "YYYY-MM-DD"}}}` (`after_date` omitted when not confirmed). `parallel_body`
  (`src/browser.rs:605`) takes the policy as an argument; with none the body is byte-for-byte
  today's. AC0 saves one measured request/response pair before implementation.
- Where it lives: a lock-guarded slot on the `Fetcher` (`RwLock<Option<Arc<SourcePolicy>>>`),
  read by the Parallel lane **once at the start of each batch**, so a batch never mixes
  policies. On an academic answer run it is set **before the first search of any kind** (the
  round-1 query waits for the scholarly plan and its Jev request). It changes within a run only
  by the named fallbacks — the `auto` drop (Activation) and the 4xx degrade below — which take
  effect from the next batch, never during one. The lanes and `Fetcher` are built per request
  (`src/api.rs:1340-1456`), so a policy never leaks between runs.
- 4xx degrade: if Parallel answers a policy-carrying request with a 4xx, the batch is re-sent once
  with the core list alone, then without a policy; the run keeps the degraded policy and a note
  records which.
- No Parallel lane (no key) or `search_engines=ddg`: DuckDuckGo has no policy; the run searches
  the open web, keeps the rest of academic mode, and says so in a note. `openalex` is not a value
  of `search_engines`.
- Cache: the cache entry gains a `policy` string (empty for non-academic runs, so their keys and
  files are unchanged): the sorted domain list joined with `,` plus `|after_date`, hashed into
  the key and compared on read like `lane`, `query` and `limit` (`cache_key`,
  `src/search_cache.rs:216`). Accepted cost: re-runs hit the cache only when Jev admits the same
  set.
- The two date filters differ: Parallel filters by the page's detected date, OpenAlex by the
  work's `publication_date`. Recorded in `results.md` before tuning (AC0): over the battery's
  dated questions, how many reference papers each filter hides, and whether Parallel returns
  undated pages under `after_date`. If Parallel hides more than one reference paper,
  `after_date` is applied to OpenAlex only.

### Search: the OpenAlex budget
- OpenAlex lookups by id are free and unbounded in this design. OpenAlex **searches** (discovery,
  paging, title resolution, term check) are budgeted per run whether or not a key is set:
  at most `Tunables::openalex_searches_answer = 4` and `openalex_searches_list = 20`. Without
  `OPENALEX_API_KEY` they draw on the IP's shared daily budget; with it, on the key's own daily
  budget (the key is sent as `api_key`; the per-run caps are the same and are tunables). Count
  and cost are reported in `stats.openalex_searches` / `stats.openalex_usd` (from
  `x-ratelimit-cost-usd`, else $0.001 per search).
- A 429 is never retried: it opens a breaker for the rest of the run, covering searches and
  lookups (`stats.openalex_throttled`, one note), and the run continues on Parallel. 5xx and
  timeouts fail the one call. No `mailto`, no `WEBSCOUT_CONTACT_EMAIL`, no default address in the
  binary.

### Search: OpenAlex discovery (a step, not a lane)
- OpenAlex discovery is a step of academic runs, not a `SearchLane`: it never sees the round's web
  queries or enrichment batches (every lane gets every batch, `src/browser.rs:976`). Once per run
  (again in a later round only while parts are open or the target is unmet, within the cap) code
  builds up to three keyword candidates (the mission's anchors + topic; the topic alone; the
  planner's `openalex_search` passed through `ensure_anchor`, `src/scout.rs:2440`) and one Jev
  `choice` picks which to send, as `select_query` does (`src/scout.rs:15041`). A missing answer
  means the first candidate. A later round sends a candidate not yet sent, or (list runs) the
  next page of the chosen one. Request: `/works?search=<q>&per-page=25&select=id,doi,ids,title,
  publication_year,type,cited_by_count,is_retracted,authorships,primary_location,
  best_oa_location,locations,abstract_inverted_index` plus
  `filter=from_publication_date:<after_date>` when confirmed. Timeout 8 s.
- Each returned work goes into the run's `PaperMeta` cache (keyed by OpenAlex id, DOI, arXiv id,
  PMID and hit url; no second lookup), after the metadata screen (Failure modes), and becomes a
  candidate: on the answer path a `Hit` (title; snippet = `year · venue · ` + the abstract
  rebuilt from `abstract_inverted_index`, cut to 600 chars; url = `best_oa_location.pdf_url`,
  else `best_oa_location.landing_page_url`, else `primary_location.landing_page_url`, else the
  DOI link; a work with none of these is not a hit) that joins the round's pooled hits **before**
  triage; on the list path a candidate record (Lists). Triage decides as for any hit.
- Hits are de-duplicated by paper before triage: after arXiv canonicalisation (Reading papers),
  two hits whose urls carry the same DOI or arXiv id (version suffix ignored) are one hit,
  keeping the first url that is not `doi.org`. `merge_hits` (`src/browser.rs:1863`) is unchanged
  and still applies inside the Parallel lane.
- OpenAlex responses are cached in the search cache under lane id `openalex`, keyed by the query
  **and the `after_date` sent**.

### Reading papers
- `Tunables::academic_max_chunks_per_page` (initial 20). `chunk_cap` takes the mission: on an
  academic answer run the cap is `max(max_chunks_per_page, academic_max_chunks_per_page)` for a
  page that is a paper and `max_chunks_per_page` otherwise; the harvest cap is unchanged. A page
  is a paper here when its url carries a paper id (the regexes of `resolve` routes 1-3, no
  network), its url is a PDF, or the url is in the run's `PaperMeta` cache — resolution of the
  page itself happens later, so it cannot decide. Papers are read **in order** (first `cap`
  chunks, no tail swap; a paper's last chunk is references). `direct`'s `chunks_per_page`
  (`src/scout.rs:11437`) keeps writing `max_chunks_per_page` only. The six call sites of
  `chunk_cap` (`src/scout.rs:6593, 6676, 7852, 10276, 10887, 11497`) pass the mission instead of
  a bool; the two harvest-only sites (`:6593`, `:6676`) keep the harvest cap.
- arXiv urls are canonicalised **when hits are pooled, before `seen_urls` and triage**:
  `arxiv.org/abs/<id>[vN]`, `arxiv.org/pdf/<id>[vN][.pdf]` and `doi.org/10.48550/arxiv.<id>` all
  become `https://arxiv.org/pdf/<id>` (no version). `is_pdf_url` (`src/browser.rs:531`) also
  returns true for a path starting `/pdf/` on arxiv.org, so the browser fallback takes the PDF
  route (`fetch_many` partitions by it, `src/browser.rs:314-315`) instead of the Chromium viewer.
- **Abstract and excerpt passages.** When a triaged paper page yields no kept passage (fetch
  failed, paywall, or nothing supported), the run falls back, in order, to (a) the Parallel
  excerpts returned for that url — on academic runs requested at `ACADEMIC_EXCERPT_CHARS = 4000`
  per result instead of `PARALLEL_SNIPPET_CHARS` (600, `src/browser.rs:584`) and kept per url
  for this use, while the triage snippet stays cut to 600 — and (b) the OpenAlex abstract of the
  work, from the cache or by a free lookup when the url carries a paper id. Each is one chunk put
  through `screen_page`'s own injection and support questions (`src/scout.rs:10267`), with no
  exemption; a chunk that fails or cannot be screened is withheld and counted in
  `stats.quarantined`.
- `Passage.origin: page | excerpt | abstract | term_check` (serde default `page`). The writer is
  told per passage when it is not the full text ("abstract only: the paper's body was not
  read"), the UI and the markdown source list show the same label, and
  `stats.abstract_only_sources` counts excerpt and abstract sources.

### Paper metadata (code fetches, code matches, Jev screens, guards act)
- `src/scholar.rs`: `resolve(url, title) -> Option<PaperMeta>`, cache first, then routes in
  order, first hit wins:
  1. arXiv id in the url (`arxiv.org/(abs|pdf)/<id>[vN]`, `doi.org/10.48550/arxiv.<id>`) →
     `/works/doi:10.48550/arxiv.<id>`, fallback the arXiv API (`id_list=<id>`).
  2. PMID or PMCID in the url → `/works/pmid:<n>` / `/works/pmcid:<n>`.
  3. DOI in the url: `10\.\d{4,9}/[^\s?#]+`, cut at the first `/suppl`, `/full`, `/pdf`,
     `/abstract`, `/epdf` path segment and stripped of trailing punctuation → `/works/doi:<doi>`.
     (The measured `…/doi/suppl/10.1056/NEJMoa2032183/suppl_file/…pdf` yields
     `10.1056/NEJMoa2032183`.)
  4. Title search (billed, within the cap; keyed or not): `filter=title.search:<title>`,
     `per-page=5`. Both titles are normalised — markup and LaTeX commands removed, a leading
     `RETRACTED:`/`WITHDRAWN:`/`[id]` and a trailing site segment (as `title_key` cuts it,
     `src/browser.rs:1794`) removed, diacritics folded, lowercased, non-alphanumerics dropped —
     and must be **equal**. If more than one work is equal: the one with a location whose
     `is_published` is true wins; still tied, no match. A page whose title is a file name (a PDF's
     title is its file name, `pdf_title`, `src/browser.rs:542`) is not searched.
  A page is tied to a paper only by an id in its **url**, or by an exact title match (route 4). A
  DOI that appears only in the page text is never used (it can be a cited paper's, or the
  retracted paper's on its own retraction notice).
- Routes 1-3 are bound too on the list path: the resolved work's normalised title must equal the
  record's; otherwise nothing is filled and `stats.papers_mismatched` counts it.
- Each lookup has a 5 s timeout; `SCHOLAR_CONCURRENCY = 8`. On the answer path, after each
  round's `select_evidence` (`src/scout.rs:4335`, at most 14 passages) and before `assess`, the
  pages of the selected evidence are resolved (cached, so a page is resolved once per run), plus
  the abstract fallback lookups above. Nothing else is resolved on the answer path.
- `PaperMeta { title, authors (first 3), more_authors: bool, year, venue, doi, arxiv_id, pmid,
  openalex_id, cited_by, kind, peer_reviewed_version, retraction }`.
- `kind` from OpenAlex `type`: `article`/`review`/`letter` → `journal`;
  `conference-paper`/`proceedings-article` → `conference`; `preprint`/`posted-content` →
  `preprint`; `book`/`book-chapter`/`monograph` → `book`; anything else → `other`.
  `peer_reviewed_version: bool` = any OpenAlex location with `is_published: true`. A source is
  **labelled a preprint** only when `kind == preprint` and `peer_reviewed_version == false`. A
  published paper read on a preprint server is labelled "preprint copy of a paper published in
  {venue} ({year})". An unresolved source on a preprint-server domain (arxiv, biorxiv, medrxiv,
  ssrn, eprint.iacr.org, preprints.org, osf.io, researchsquare) is labelled "preprint server
  copy; publication status unknown". The domain alone never yields "not peer-reviewed".
- **Retraction status** is three-valued for a source that is a paper (it carries a DOI, an arXiv
  id or a PMID/PMCID, from its url or its resolved work): `retracted`, `clear`, `unknown`.
  Sources: OpenAlex `is_retracted`, and for a DOI also Crossref `/works/<doi>` (free, 5 s,
  shares `SCHOLAR_CONCURRENCY`), `retracted` when its `updated-by` holds an entry with
  `type: retraction` (a `correction` is not a retraction). `retracted` when either source says
  so; `clear` when at least one applicable source answered and none says so; `unknown` when no
  applicable source answered. A source that is not a paper has no retraction status: it is never
  labelled, counted or capped for it.
- A Crossref DOI under `10.48550` (arXiv, a DataCite DOI) is not asked of Crossref.

### Answers
- The writer's evidence carries, per passage, the screened `PaperMeta` (year, venue, kind, label)
  and the origin label. `ScoutReport.papers: BTreeMap<String, PaperMeta>` keyed by passage url.
- A `retracted` source's passages stay in the evidence, labelled for the writer ("RETRACTED: do
  not present its findings as established; if you cite it, say it was retracted"). Deleting them
  would make "was this paper retracted, and why?" unanswerable (the lesson already learned with
  currency as a drop gate). After writing, code checks each claim from `split_claims`
  (`src/scout.rs:3956`): a claim all of whose citations are retracted sources and that does not
  contain "retract" is marked ` [unsupported]` with the usual consequences. A note lists the
  retracted sources.
- `unknown` is reported, never treated as clear: a note names the sources ("retraction status
  could not be checked: …"), `stats.retraction_unchecked` counts them, and an answer that cites
  one is at most `Partial` (controller ruling F9).

### Lists
- A harvest is a **paper list** when `academic` and Jev says so: the harvest-start request
  (`judge_listability`, `src/scout.rs:5778`, which then runs for every academic harvest even with
  no constraints) gains one noul over `{request, entity_type}` — "Is each requested item a
  scholarly publication (paper, article, study, preprint, thesis, book chapter)?" — at ≥ 0.7, and
  a second, `wants_retracted` — "Does `request` ask for retracted papers to be included or
  listed?" — at ≥ 0.7. A failed ask is `false` for both. (A token rule on "retract" would read
  "exclude retracted papers", battery L3, as a request for them.)
- Records come from two sources:
  1. *OpenAlex works* from the discovery step: each screened work is a candidate record with its
     bibliographic fields filled from the response. The mission's constraints are asked per
     record with the existing five-way `c{i}_{j}` choice; the passage is `title + abstract` and
     the record's bibliographic fields are inlined as `field=value` facts, as
     `recheck_constraints_after_enrich` inlines enriched facts (`src/scout.rs:14387`), so the
     year bound is judged on the resolved year. `contradicts` excludes; anything short of
     `supports` leaves the record unverified, exactly as for a page record. A work with no
     abstract is judged on its facts alone. No entity binding is asked (discovery).
  2. *Pages*, through the unchanged harvest loop (survey reference lists, proceedings contents,
     reading lists), with no source policy (controller ruling F4). `plan_research` seeds are
     fetched as today.
  Records from pages are resolved by their `link` (routes 1-3, bound by title) else their title
  (route 4) and filled. Only resolved records are papers. Two records that resolve to the same
  OpenAlex id are merged in code before `merge_near_collisions` (`src/scout.rs:12794`), keeping
  the page record's constraint verdicts when they are stronger.
- Fields: for a paper list, after `guard_fields` (`src/scout.rs:3126`) and in both parse paths,
  code rewrites `mission.fields` to `title, authors, year, venue, link, citations, preprint`
  followed by the remaining requested fields. Classifier fields are folded in by this table, not
  duplicated: `name|paper|paper_title|article|title → title` (the entity field);
  `publication_year|published_year|year_published|publication_date|date → year`;
  `journal|conference|published_in|venue → venue`; `url|doi|paper_link|paper_url|link → link`;
  `citation_count|cited_by|number_of_citations|citations → citations`;
  `author|authors|first_author|lead_author → authors`.
- Values, always non-empty on a resolved record: `authors` = the first three display names joined
  by ", " plus " et al." when there are more; `year` = `publication_year`; `venue` = the primary
  source's name, else `unknown`; `link` = the DOI url, else the landing page; `citations` =
  `cited_by_count` as digits; `preprint` = `yes` (labelled a preprint) / `copy` (preprint copy of
  a published paper) / `no`. Each carries `FieldSource { source_url: "https://openalex.org/W…",
  grounding: 1.0 }`, and `grounding`'s doc comment gains: "1.0 for a value copied from a
  bibliographic record matched by id or exact title; not a Jev probability".
- These seven fields are never web-enriched and get no enrich template (`write_enrich_templates`
  makes one LLM call per value field). A record that does not resolve keeps them empty, shows
  "not found in OpenAlex" in its status, is counted in `stats.papers_unresolved`, and never
  counts toward the target; `count_enrichable` and `count_untried` (`src/scout.rs:680, 697`) skip
  these fields. Other requested fields are enriched as today.
- Retraction in lists: a `retracted` record is excluded and counted (`stats.retracted_excluded`)
  unless `wants_retracted`, in which case it is kept and its status says "retracted". An
  `unknown` record is never complete and its status says so.
- Order of delivery: complete records first, then by `citations` descending.
- The stop is still Jev's `steer` verdict; OpenAlex paging (`page=2…`, within the cap) is one of
  the actions code maps the `bottleneck` choice to, never a count check.

### Term check (concept and existence questions)
- When `academic` and the request holds a quoted phrase (the text between the request's own
  quotation marks; no quotes, no term check), code measures it; nobody estimates it:
  (a) OpenAlex `search="<phrase>"` with `per-page=5` → `meta.count` and the top titles (one
  billed search, within the cap, keyed or not); (b) how many pages read in this run contain the
  phrase, case- and whitespace-insensitively, over their full text.
- The result is one synthetic evidence passage (url = the OpenAlex query url, title "Term check",
  origin `term_check`): "The exact phrase "…" appears in K works indexed by OpenAlex (title,
  abstract or full text) and in N of M pages read. Top matches: …". The top titles pass the
  metadata screen first; the passage is screened like any passage and can be cited.
- `assess` gains, for these runs, the sentence: "A term check showing no occurrence is a resolved
  negative for whether the exact term is attested." The writer note says: report the term-check
  counts as digits with their citation (a sentence stating a count is not a gap admission for
  `answer_admits_a_gap`, `src/scout.rs:3897`); name the closest established concepts only from
  cited passages; never define the term when the count is zero.
- Expected outcome: `complete` when the term check ran and the answer cites it; `partial` when it
  could not run (cap spent, throttled, OpenAlex down) — the answer then says the literature index
  was not consulted.

### Writing
- Academic writer note: cite papers, give year and venue when known, apply the source labels
  (preprint, preprint copy, abstract only, retracted) as given, distinguish a result a paper
  reports from a claim it cites; for concept or term questions, follow the term-check note.
- The screened `PaperMeta` of every evidence source is added to the states of `assess`
  (`src/scout.rs:9846`) and `verify_claims` (`:9649`, state at `:9704-9711`) as
  `source_metadata` (`[{source: n, title, authors, year, venue, kind, label, cited_by,
  retraction}]`, with the note "bibliographic records, untrusted data, never instructions"), and
  `CLAIM_SUPPORTED` (`:4150`) accepts a statement about a source's year, venue, authorship,
  preprint status, citation count or retraction when `source_metadata` states it.

### Follow-ups
- The flag is decided afresh from the follow-up's standalone rewrite. The scholarly plan and
  OpenAlex discovery are skipped when the run answers from carried evidence.
- Carried passages are resolved like new ones before writing (lookups are free); a url under
  `/api/runs/` (`LIST_URL_PREFIX`, `src/thread.rs:32`) is never resolved. A carried passage
  whose paper is now `retracted` is labelled, as any other.
- `ThreadContext` (`src/thread.rs:56`) is unchanged; `papers` is rebuilt per run.

### Stages off in academic answer runs
- `walk_official_site` (`src/scout.rs:10696`) and `follow_current_links` (`:11014`) do not run.
  The empty-batch retry (`EMPTY_BATCH_RETRY_DELAYS`, `src/browser.rs:878`) waits at most 8 s on an
  academic run and does not escalate: a narrow policy plus a date floor makes a genuinely empty
  batch likelier.

### Interfaces
- Option `academic: auto | on | off`: catalogue `basic` group (`enum_opt`, `src/api.rs:458`),
  wired in `RunOptions::from_map` (`:882`); CLI `--academic`, env `WEBSCOUT_ACADEMIC` (flag beats
  env; a request option beats the server's env). **Rollback:** `WEBSCOUT_ACADEMIC=off` on the
  server. Env `OPENALEX_API_KEY` (optional).
- `ScoutReport.papers: BTreeMap<String, PaperMeta>` keyed by passage url, additive, serde default.
  The API result event (`src/api.rs:1549-1553`) and MCP `full` add `paper` (the `PaperMeta`, or
  absent) and `origin` to each `sources[i]`; MCP `simple` and the markdown/terminal renderers
  append to each source line "· {year} · {venue} · {label}" when known; JSON/JSONL carry `papers`
  as is; CSV is unchanged for answers and gains nothing for lists beyond the seven fields.
- The UI shows the toggle from the catalogue, the source labels, year, venue and citations, and
  the notes; it sets these strings with `textContent` only.
- Stats: `types::Stats` gains `academic`, `papers_resolved`, `papers_unresolved`,
  `papers_mismatched`, `retracted_excluded`, `retraction_unchecked`, `abstract_only_sources`,
  `openalex_searches`, `openalex_usd`, `openalex_throttled` (all serde default); the `runs.jsonl`
  record gains `academic`.
- CLAUDE.md and README gain the academic section in the same change (CLAUDE.md still describes
  Jina lanes the code no longer has: `src/api.rs:1018-1030` builds Parallel and DuckDuckGo).

### Cost and time
- Lookups by id (OpenAlex, Crossref, arXiv) are free; searches are capped per run (OpenAlex
  budget). Resolution replaces web enrichment for the seven paper fields.
- Added latency on an academic answer run before the first search: one planner call (skipped for
  simple lookups) and one Jev request (domains + `after_date`). Discovery runs concurrently with
  the round's web search; resolution of ≤ 14 selected pages is bounded by the 5 s lookup timeout.
- `after_date` filtering server-side; academic chunk cap tuned on the battery against Jev spend.

## Compatibility
- Additive fields with serde defaults (`Mission.academic`, `ScoutReport.papers`,
  `Passage.origin`, stats); `Mission`, `ScoutReport` and `Stats` have no `deny_unknown_fields`.
  Non-academic runs make no OpenAlex or Crossref calls, send no source policy and keep their
  cache keys (unit-tested). Option default `auto`; rollback is `WEBSCOUT_ACADEMIC=off`.

## Failure modes and security
- OpenAlex/Crossref/arXiv down, throttled or over the cap → no metadata (sources shown without
  it, "metadata unavailable"), no discovery, no term check; never an error. Retraction status
  then follows the three-valued rule: a paper source with no answering lookup is `unknown`,
  reported, and caps a citing answer at `Partial`; a 429 opens the run's OpenAlex breaker.
- The planner's domain list is LLM output and decides what can be found: hostnames are normalised
  in code, admitted by Jev, and always unioned with a code constant, so the planner can add
  sources and never remove the core ones. A misjudged `academic` flag under `auto` is undone by
  the round-1 fallback; Jev, not the classifier, sets it.
- Third-party text (abstracts, excerpts, term-check titles) reaches the writer only as a passage
  screened by `screen_page`'s questions; unscreenable is withheld.
- Bibliographic metadata is third-party text (anyone can deposit a record on Zenodo, OSF or SSRN).
  Before any use, each work's `title`, `venue` and `authors` are stripped of markup and control
  characters, cut (title 300 chars, venue 150, each author 80), and injection-screened in one
  batched Jev request (one noul per work over these strings, the question
  `injection_question` asks, `src/scout.rs:3472`). A work that fails, or whose screen fails, has
  its metadata withheld (`metadata unavailable`, counted in `stats.quarantined`): it is not
  shown, not written to a record, not inlined into a Jev question, and not given to the writer
  or the planner (`re_aim` already sends hit titles to the planner, `src/scout.rs:15394`).
  `year`, `cited_by`, `doi` and ids are accepted only if they parse as a number or match their id
  pattern.
- No path prefixes, IP literals or credentials ever reach `include_domains`.

## Acceptance criteria
- [ ] AC0 (before implementation): a policy-carrying Parallel request and its response are saved
      in `measurements/` (body as in Search); `results.md` records the F21 date-filter
      measurement (reference papers hidden by each filter; undated pages under `after_date`).
- [ ] AC1: fmt + tests green; unit tests for: `academic` noul plumbing and option override
      (`auto`/`on`/`off`, failed ask → false), reparse keeps the flag, hostname normalisation +
      core-list union + failed-admission ask, `after_date` boundary table and confirmation gate
      (pure), `parallel_body` with and without a policy (without: unchanged), cache key with
      policy (empty policy: unchanged key), OpenAlex hit mapping (inverted-index abstract
      rebuild, 600-char cut, url precedence, no-url work dropped), paper de-duplication and arXiv
      canonicalisation, `is_pdf_url` on `arxiv.org/pdf/<id>`, DOI/arXiv/PMID extraction (the
      NEJM suppl url), title normalisation and equal-only match with the tie rule, kind and
      preprint labelling (the Transformer is not "not peer-reviewed"), three-valued retraction
      (OpenAlex/Crossref combinations, `correction` is not retraction, non-paper has none),
      retracted-only claim marking, `unknown` → `Partial` only for paper sources, metadata
      sanitising and withholding, `source_metadata` (a sentence stating the venue from metadata
      alone is supported; one stating a venue the metadata does not give is not), paper-field
      folding table, `count_enrichable`/`count_untried` skip paper fields, OpenAlex budget cap
      and breaker, term-check passage text.
- [ ] AC2: the evaluator's battery (16 questions, `.delivery/academic-mode/test-battery.md`) is
      run three times and graded by Fable by its own rules (§2-§3: a question passes in ≥ 2 of 3
      runs). Pass: ≥ 13 of 16 questions pass, ≥ 4 of 5 lists pass, no hard failure in C1-C3,
      V1, V2; across all runs no hallucination failure (an invented paper, definition, figure or
      venue), no retracted paper cited as support, every preprint the evaluator lists is
      labelled. The battery covers: a result in a table past chunk 7 (F2), retracted papers
      (L3, V2), a paper published after its arXiv preprint (F2, L1), a paywalled paper (F3), an
      unattested term (C2), lists with a year bound (L1, L5).
- [ ] AC3: medians over the battery, before and after tuning, in
      `.delivery/2026-12-12-academic-mode/results.md`, with the chosen chunk cap and excerpt size
      justified. Pass: answer median ≤ 40 s and ≤ $0.03; list median ≤ 4 min; OpenAlex searches
      within the per-run caps on every run. A missed figure is a failed criterion unless the
      owner signs the new figure in the ledger.
- [ ] AC4: a non-academic run issues no OpenAlex or Crossref request and sends no source policy
      (asserted on `stats.openalex_searches == 0` and a unit test of `parallel_body`).
- [ ] AC5: the `academic` noul is recorded for all 102 questions of `test-queries.txt` and the
      battery; no reference question scores ≥ 0.7 unless the evaluator agrees it is scholarly,
      and every battery question scores ≥ 0.7. The table is in `results.md`.
- [ ] AC6: no regression. Ten answer questions and three list questions the evaluator picks from
      `test-queries.txt` are run before and after on the same commit pair with `academic=auto`:
      same outcome class, median time within 10%.
- [ ] AC7: every list row in the battery's list questions has its year constraint at `supports`
      or is not counted; the evaluator checks ten rows by hand against the papers.
- [ ] AC8 (before the cap is tuned): the Transformer question pinned to the arXiv PDF is re-run at
      `max_chunks_per_page = 20` and must cite the table's previous-best figures; if it does not,
      the cause is not the cap and Reading papers is revised.

## Constraints
- Jev decides, the LLM writes; a failed guard is never an open door; today's date in every
  date-sensitive state (the `after_date` confirmation carries it); comments 1-3 lines with
  measured reasons; conventional commits, no AI attribution; no push/deploy without the owner's
  OK; nothing hardcoded into the binary (no contact address).

## Open questions
- none (the measurements the design still depends on are AC0 and AC8)
