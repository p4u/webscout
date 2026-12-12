//! Follow-up threads: the chain of runs a follow-up continues, and what a
//! follow-up run carries from it. The design and its limits are in
//! `docs/specs/2026-12-12-follow-up-questions-design.md`.

use std::collections::HashSet;

use crate::scout::{UNSUPPORTED_MARKER, is_complete, record_status, split_claims};
use crate::types::{Mission, Passage, Record, ScoutReport};

/// Most runs in one thread; a follow-up that would make it longer is refused.
pub const MAX_THREAD_TURNS: usize = 20;
/// Earlier turns a follow-up's prompts see, and whose evidence it carries.
pub const CONTEXT_TURNS: usize = 4;
/// Most passages a follow-up carries: an earlier list's rows first, then pages.
pub const CARRIED_PASSAGES: usize = 60;
/// Size of one passage of an earlier list's rows: below what `fit_evidence`
/// leaves each of 14 items at the 2.0 chars/token seed (about 3,500), so the
/// judge reads every row the writer reads.
pub const LIST_PASSAGE_CHARS: usize = 3_000;
/// Most records of an earlier list rendered into passages.
pub const MAX_LIST_RECORDS: usize = 500;
/// Longest earlier answer a follow-up's prompts see, cut at a sentence end.
pub const TURN_ANSWER_CHARS: usize = 1_500;

/// A turn whose run found nothing to say.
pub const NOTHING_FOUND: &str = "(nothing was found)";
/// A turn whose answer failed the injection screen, or could not be screened.
pub const ANSWER_WITHHELD: &str = "(answer withheld)";

/// Every synthetic list passage's url starts with this: it is the run's own
/// download path, not a page on the web.
const LIST_URL_PREFIX: &str = "/api/runs/";

/// One earlier exchange, as the follow-up's prompts see it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Turn {
    pub question: String,
    pub answer: String,
}

/// The earlier list a thread carries as passages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListInfo {
    pub run_id: String,
    /// Records the list run found.
    pub total: usize,
    /// Records rendered into the carried passages.
    pub rendered: usize,
    /// The list turn's question and its summary: the route question names the
    /// list even when that turn has left the conversation window.
    pub summary: String,
}

/// What a follow-up run carries from the thread it continues.
#[derive(Debug, Clone, Default)]
pub struct ThreadContext {
    /// The run this one follows up.
    pub parent: String,
    /// The last `CONTEXT_TURNS` turns, oldest first.
    pub turns: Vec<Turn>,
    /// Passages to re-screen against the new question, list rows first.
    pub passages: Vec<Passage>,
    /// The oldest `run_date` among the runs passages were carried from.
    pub oldest_date: Option<String>,
    /// Some carried passage came from a run that recorded no date.
    pub undated: bool,
    pub list: Option<ListInfo>,
    /// The parent run's caller-fixed field names (option `fields`).
    pub pinned_fields: Option<Vec<String>>,
}

/// Why a run cannot be followed up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParentRefusal {
    Malformed,
    Missing,
    TooDeep,
    Running,
    DidNotFinish,
}

impl ParentRefusal {
    pub fn message(&self, id: &str) -> String {
        match self {
            ParentRefusal::Malformed => "follow_up_of is not a valid run id".to_string(),
            ParentRefusal::Missing => format!("previous run {id} is no longer available"),
            ParentRefusal::TooDeep => format!(
                "this conversation already has {MAX_THREAD_TURNS} turns, the most allowed; start a new search"
            ),
            ParentRefusal::Running => {
                "that search is still running; read it with get_search_result first".to_string()
            }
            ParentRefusal::DidNotFinish => {
                "that search did not finish; start a new one".to_string()
            }
        }
    }
}

/// The runs of one thread, read back from the store.
#[derive(Debug, Clone)]
pub struct Walk {
    /// `(run id, report)`, newest first.
    pub runs: Vec<(String, ScoutReport)>,
    /// False when an ancestor could not be read (pruned) or the cap was hit.
    pub complete: bool,
}

/// Follow `follow_up.of` links from `id`, reading at most `max` runs. `None`
/// when `id` itself cannot be read; a missing ancestor ends the walk.
pub fn walk(id: &str, max: usize, load: impl Fn(&str) -> Option<ScoutReport>) -> Option<Walk> {
    let mut runs: Vec<(String, ScoutReport)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut next = Some(id.to_string());
    let mut complete = true;
    while let Some(cur) = next.take() {
        if runs.len() >= max || !seen.insert(cur.clone()) {
            complete = false;
            break;
        }
        let Some(report) = load(&cur) else {
            if runs.is_empty() {
                return None;
            }
            complete = false;
            break;
        };
        next = report.follow_up.as_ref().map(|f| f.of.clone());
        runs.push((cur, report));
    }
    Some(Walk { runs, complete })
}

/// The thread a new follow-up of `id` would extend, or why there is none.
pub fn parent_walk(
    id: &str,
    load: impl Fn(&str) -> Option<ScoutReport>,
) -> Result<Walk, ParentRefusal> {
    let w = walk(id, MAX_THREAD_TURNS, load).ok_or(ParentRefusal::Missing)?;
    if w.runs.len() >= MAX_THREAD_TURNS {
        return Err(ParentRefusal::TooDeep);
    }
    Ok(w)
}

impl ThreadContext {
    pub fn from_walk(walk: &Walk) -> Self {
        let recent = &walk.runs[..walk.runs.len().min(CONTEXT_TURNS)];
        let mut ctx = ThreadContext {
            parent: walk
                .runs
                .first()
                .map(|(id, _)| id.clone())
                .unwrap_or_default(),
            turns: recent.iter().rev().map(|(_, r)| turn_of(r)).collect(),
            pinned_fields: walk
                .runs
                .first()
                .map(|(_, r)| r.mission.pinned_fields.clone())
                .filter(|p| !p.is_empty()),
            ..Default::default()
        };

        // The table is always re-rendered from the nearest list run, wherever
        // it sits in the thread: a later turn's evidence holds only the rows
        // that answered that turn's question.
        if let Some((id, r)) = walk
            .runs
            .iter()
            .find(|(_, r)| r.mission.is_harvest() && !r.records.is_empty())
        {
            let turn = turn_of(r);
            let rows: Vec<Passage> = list_passages(id, r)
                .into_iter()
                .take(CARRIED_PASSAGES)
                .collect();
            ctx.list = Some(ListInfo {
                run_id: id.clone(),
                total: list_total(r),
                rendered: rows
                    .iter()
                    .filter_map(rows_of)
                    .map(|(a, b)| b + 1 - a)
                    .sum(),
                summary: format!("{}: {}", turn.question, turn.answer),
            });
            if !rows.is_empty() {
                ctx.note_date(r);
            }
            ctx.passages.extend(rows);
        }

        let mut seen: HashSet<(String, String)> = HashSet::new();
        for (_, r) in recent {
            for p in &r.evidence {
                if ctx.passages.len() >= CARRIED_PASSAGES {
                    break;
                }
                if is_list_passage(p) || !seen.insert((p.url.clone(), p.text.clone())) {
                    continue;
                }
                ctx.passages.push(p.clone());
            }
        }
        // A chunk is as old as the first run that held it: a follow-up answered
        // from carried evidence puts its own date on chunks read earlier.
        for (_, r) in &walk.runs {
            let holds = |p: &Passage| seen.contains(&(p.url.clone(), p.text.clone()));
            if r.evidence.iter().any(holds) {
                ctx.note_date(r);
            }
        }
        // A pruned ancestor may be the run that read them: their age is unknown.
        if !walk.complete && !seen.is_empty() {
            ctx.undated = true;
        }
        ctx
    }

    fn note_date(&mut self, r: &ScoutReport) {
        match &r.run_date {
            None => self.undated = true,
            Some(d) => {
                if self.oldest_date.as_ref().is_none_or(|o| d < o) {
                    self.oldest_date = Some(d.clone());
                }
            }
        }
    }

    /// Whether some carried passage was read before `today` (YYYY-MM-DD), or
    /// on a day no report recorded.
    pub fn read_before(&self, today: &str) -> bool {
        self.undated || self.oldest_date.as_deref().is_some_and(|d| d < today)
    }
}

/// One turn as later prompts see it: the standalone question for a follow-up,
/// and a cleaned answer, a list summary, or `NOTHING_FOUND`.
pub fn turn_of(r: &ScoutReport) -> Turn {
    let question = r
        .follow_up
        .as_ref()
        .map(|f| f.standalone.clone())
        .unwrap_or_else(|| r.query.clone());
    let answer = if r.mission.is_harvest() {
        let n = list_total(r);
        if n == 0 {
            NOTHING_FOUND.to_string()
        } else {
            let kind = [&r.mission.entity_type, &r.mission.topic]
                .into_iter()
                .find(|s| !s.trim().is_empty())
                .map(|s| s.trim().to_string())
                .unwrap_or_else(|| "items".to_string());
            format!(
                "a list of {n} {kind} with fields {}",
                r.mission.fields.join(", ")
            )
        }
    } else {
        r.answer
            .as_deref()
            .map(clean_turn_answer)
            .filter(|a| !a.trim().is_empty())
            .unwrap_or_else(|| NOTHING_FOUND.to_string())
    };
    Turn { question, answer }
}

fn list_total(r: &ScoutReport) -> usize {
    if r.stats.records_found > 0 {
        r.stats.records_found
    } else {
        r.records.len()
    }
}

/// An earlier answer made safe to quote as context: sentences the claim check
/// marked unsupported are dropped, and `[n]` markers (which index that turn's
/// sources, not this run's) are removed.
pub fn clean_turn_answer(answer: &str) -> String {
    let kept = drop_unsupported(answer);
    let cite = regex::Regex::new(r"\[\d+(?:\s*[,–-]\s*\d+)*\]").expect("static regex");
    let spaces = regex::Regex::new(r"[ \t]{2,}").expect("static regex");
    let before_punct = regex::Regex::new(r"[ \t]+([.,;:!?])").expect("static regex");
    let text = cite.replace_all(&kept, "");
    let text = spaces.replace_all(&text, " ");
    let text = before_punct.replace_all(&text, "$1");
    cut_at_sentence(text.trim(), TURN_ANSWER_CHARS)
}

/// The answer as written before `mark_unsupported`, minus every marked claim.
fn drop_unsupported(answer: &str) -> String {
    let mut original = String::with_capacity(answer.len());
    let mut ends: Vec<usize> = Vec::new();
    let mut rest = answer;
    while let Some(i) = rest.find(UNSUPPORTED_MARKER) {
        original.push_str(&rest[..i]);
        ends.push(original.len());
        rest = &rest[i + UNSUPPORTED_MARKER.len()..];
    }
    original.push_str(rest);
    if ends.is_empty() {
        return original;
    }
    // Marking only inserts after a claim's end, so re-splitting the unmarked
    // text finds the same claims at the same offsets.
    let mut out = String::with_capacity(original.len());
    let mut prev = 0usize;
    for c in split_claims(&original)
        .iter()
        .filter(|c| ends.contains(&c.end))
    {
        out.push_str(&original[prev..c.start]);
        prev = c.end;
    }
    out.push_str(&original[prev..]);
    out
}

/// `text` cut to at most `max` bytes, at the last sentence end that fits.
fn cut_at_sentence(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let head = crate::llm::truncate(text, max);
    let end = head
        .char_indices()
        .filter(|&(i, c)| {
            matches!(c, '.' | '!' | '?')
                && head[i + 1..].chars().next().is_none_or(char::is_whitespace)
        })
        .map(|(i, _)| i + 1)
        .last();
    match end {
        Some(e) => head[..e].to_string(),
        None => head.to_string(),
    }
}

/// A passage that is webscout's own table, not a page.
pub fn is_list_passage(p: &Passage) -> bool {
    p.url.starts_with(LIST_URL_PREFIX)
}

/// The rows (1-based, inclusive) a list passage covers, from its url.
pub fn rows_of(p: &Passage) -> Option<(usize, usize)> {
    if !is_list_passage(p) {
        return None;
    }
    let (_, frag) = p.url.rsplit_once("#rows-")?;
    let (a, b) = frag.split_once('-')?;
    let (a, b) = (a.parse().ok()?, b.parse().ok()?);
    (a >= 1 && b >= a).then_some((a, b))
}

/// An earlier list's records as passages: complete records first, one line
/// per record, lines packed up to `LIST_PASSAGE_CHARS` and never split. Each
/// passage has its own url, so `MAX_PER_SOURCE` cannot collapse the table.
pub fn list_passages(run_id: &str, r: &ScoutReport) -> Vec<Passage> {
    let mission = &r.mission;
    let entity = entity_field(mission);
    let mut records: Vec<&Record> = r.records.iter().collect();
    // Stable: the run's own order within each group.
    records.sort_by_key(|x| !is_complete(x, mission));
    records.truncate(MAX_LIST_RECORDS);
    let total = list_total(r);
    let lines: Vec<String> = records
        .iter()
        .map(|x| record_line(x, mission, &entity))
        .collect();

    let mut out = Vec::new();
    let mut text = String::new();
    let mut first = 1usize;
    for (i, line) in lines.iter().enumerate() {
        let row = i + 1;
        if !text.is_empty() && text.len() + 1 + line.len() > LIST_PASSAGE_CHARS {
            out.push(list_passage(run_id, r, first, row - 1, total, &text));
            text.clear();
            first = row;
        }
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(line);
    }
    if !text.is_empty() {
        out.push(list_passage(run_id, r, first, lines.len(), total, &text));
    }
    out
}

fn list_passage(
    run_id: &str,
    r: &ScoutReport,
    first: usize,
    last: usize,
    total: usize,
    text: &str,
) -> Passage {
    Passage {
        url: format!("{LIST_URL_PREFIX}{run_id}/download?format=csv#rows-{first}-{last}"),
        title: format!(
            "Earlier list, rows {first}-{last} of {total}: {} (request_id {run_id})",
            r.mission.query
        ),
        text: text.to_string(),
        supports: 0.0,
        injection: 0.0,
        currency: 1.0,
        part_support: Vec::new(),
        origin: Default::default(),
    }
}

fn entity_field(m: &Mission) -> String {
    if m.entity_field.is_empty() {
        m.fields.first().cloned().unwrap_or_default()
    } else {
        m.entity_field.clone()
    }
}

/// `<entity> | field=value; … | status: … | source: <url>`, then
/// `field@<url>` for each value read on a page other than the row's source.
fn record_line(r: &Record, mission: &Mission, entity: &str) -> String {
    let flat = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let name = r.fields.get(entity).map(|v| flat(v)).unwrap_or_default();
    let values: Vec<String> = r
        .fields
        .iter()
        .filter(|(k, v)| k.as_str() != entity && !v.trim().is_empty())
        .map(|(k, v)| format!("{k}={}", flat(v)))
        .collect();
    let mut line = format!(
        "{name} | {} | status: {} | source: {}",
        values.join("; "),
        record_status(r, mission),
        r.source_url
    );
    let elsewhere: Vec<String> = r
        .provenance
        .iter()
        .filter(|(k, fs)| r.fields.contains_key(*k) && fs.source_url != r.source_url)
        .map(|(k, fs)| format!("{k}@{}", fs.source_url))
        .collect();
    if !elsewhere.is_empty() {
        line.push_str(" | ");
        line.push_str(&elsewhere.join("; "));
    }
    line
}

/// When the writer saw only part of an earlier list: `(records covered by
/// the selected list passages, records in the list)`. `None` when every kept
/// list passage was selected and every record was rendered.
pub fn list_coverage(
    kept: &[Passage],
    selected: &[Passage],
    list: &ListInfo,
) -> Option<(usize, usize)> {
    let chosen: HashSet<&str> = selected
        .iter()
        .filter(|p| is_list_passage(p))
        .map(|p| p.url.as_str())
        .collect();
    let left_out = kept
        .iter()
        .filter(|p| is_list_passage(p))
        .any(|p| !chosen.contains(p.url.as_str()));
    if !left_out && list.rendered >= list.total {
        return None;
    }
    let covered = selected
        .iter()
        .filter_map(rows_of)
        .map(|(a, b)| b + 1 - a)
        .sum();
    Some((covered, list.total))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{
        ConstraintVerdict, EntityBinding, FieldSource, FollowUp, MissionKind, Outcome, Stats,
    };
    use std::collections::BTreeMap;

    fn answer_run(query: &str, answer: Option<&str>, evidence: Vec<Passage>) -> ScoutReport {
        ScoutReport {
            query: query.into(),
            mission: Mission {
                query: query.into(),
                ..Default::default()
            },
            outcome: Outcome::Complete,
            records: vec![],
            answer: answer.map(str::to_string),
            evidence,
            sources: vec![],
            quarantined_sources: vec![],
            notes: vec![],
            stats: Stats::default(),
            follow_up: None,
            run_date: Some("2026-12-01".into()),
            papers: Default::default(),
            answer_fields: Vec::new(),
        }
    }

    fn page(url: &str, text: &str) -> Passage {
        Passage {
            url: url.into(),
            title: format!("title of {url}"),
            text: text.into(),
            supports: 0.9,
            injection: 0.0,
            currency: 1.0,
            part_support: vec![],
            origin: Default::default(),
        }
    }

    fn record(name: &str, city: &str, complete: bool) -> Record {
        let mut fields = BTreeMap::new();
        fields.insert("name".to_string(), name.to_string());
        if complete {
            fields.insert("city".to_string(), city.to_string());
        }
        Record {
            fields,
            source_url: format!("https://register.example/{name}"),
            source_title: None,
            grounding: 0.9,
            provenance: BTreeMap::new(),
            constraint_support: 1.0,
            constraint_status: vec![ConstraintVerdict::Supports],
            entity_binding: EntityBinding::Same,
            paper: None,
            topic_unverified: false,
            relevance: None,
        }
    }

    fn list_run(n: usize) -> ScoutReport {
        let mut r = answer_run(
            "professional colleges in Aragón with their city",
            None,
            vec![],
        );
        r.mission.kind = MissionKind::Harvest;
        r.mission.fields = vec!["name".into(), "city".into()];
        r.mission.entity_field = "name".into();
        r.mission.entity_type = "professional colleges".into();
        r.mission.constraints = vec!["located in Aragón".into()];
        r.records = (0..n)
            .map(|i| {
                record(
                    &format!("Colegio Oficial número {i} de Aragón"),
                    "Zaragoza",
                    i % 3 != 0,
                )
            })
            .collect();
        r.stats.records_found = n;
        r
    }

    fn follow_up_of(parent: &str, question: &str, standalone: &str) -> Option<FollowUp> {
        Some(FollowUp {
            of: parent.into(),
            question: question.into(),
            standalone: standalone.into(),
        })
    }

    #[test]
    fn list_rows_pack_by_size_into_distinct_urls_without_splitting_a_line() {
        let r = list_run(120);
        let passages = list_passages("run-1", &r);
        assert!(passages.len() > 1, "120 rows need several passages");
        let urls: HashSet<&str> = passages.iter().map(|p| p.url.as_str()).collect();
        assert_eq!(urls.len(), passages.len(), "every passage has its own url");
        for p in &passages {
            assert!(p.text.len() <= LIST_PASSAGE_CHARS, "{}", p.text.len());
            assert!(
                p.url
                    .starts_with("/api/runs/run-1/download?format=csv#rows-")
            );
            let (a, b) = rows_of(p).expect("rows in the url");
            assert_eq!(p.text.lines().count(), b + 1 - a);
            assert!(
                p.title
                    .starts_with(&format!("Earlier list, rows {a}-{b} of 120: "))
            );
            assert!(p.title.ends_with("(request_id run-1)"), "{}", p.title);
        }
        // Every record is one whole line in exactly one passage, complete first.
        let all: Vec<&str> = passages.iter().flat_map(|p| p.text.lines()).collect();
        assert_eq!(all.len(), 120);
        assert!(all[0].contains("| status: complete |"), "{}", all[0]);
        assert!(all[119].contains("status: missing: city"), "{}", all[119]);
        let first_incomplete = all.iter().position(|l| !l.contains("status: complete"));
        assert!(
            all[first_incomplete.unwrap()..]
                .iter()
                .all(|l| !l.contains("status: complete"))
        );
        assert!(all[0].starts_with("Colegio Oficial número 1 de Aragón | city=Zaragoza | "));
        assert!(
            all[0].ends_with("source: https://register.example/Colegio Oficial número 1 de Aragón")
        );
    }

    #[test]
    fn a_follow_up_inherits_the_parents_pinned_fields() {
        let mut parent = answer_run("CEESG profile", Some("1. x [1]."), vec![]);
        parent.mission.pinned_fields = vec!["official_website".into(), "email".into()];
        let load = store(vec![("p1", parent)]);
        let ctx = ThreadContext::from_walk(&parent_walk("p1", &load).unwrap());
        assert_eq!(
            ctx.pinned_fields.as_deref(),
            Some(&["official_website".to_string(), "email".to_string()][..])
        );
        let load = store(vec![("p2", answer_run("q", Some("a [1]."), vec![]))]);
        let ctx = ThreadContext::from_walk(&parent_walk("p2", &load).unwrap());
        assert_eq!(ctx.pinned_fields, None);
    }

    #[test]
    fn a_line_longer_than_a_passage_stands_alone_and_other_pages_are_named() {
        let mut r = list_run(3);
        r.records[1]
            .fields
            .insert("city".into(), "Zaragoza ".repeat(400));
        r.records[2].provenance.insert(
            "city".into(),
            FieldSource {
                source_url: "https://other.example/contact".into(),
                grounding: 0.8,
            },
        );
        let passages = list_passages("run-2", &r);
        let long = passages
            .iter()
            .find(|p| p.text.len() > LIST_PASSAGE_CHARS)
            .expect("the long row is kept whole");
        assert_eq!(long.text.lines().count(), 1);
        let joined: String = passages.iter().map(|p| p.text.as_str()).collect();
        assert!(
            joined.contains("| city@https://other.example/contact"),
            "{joined}"
        );
    }

    #[test]
    fn a_turn_answer_loses_unsupported_sentences_and_citation_markers() {
        let a = "Three seasons have been released so far.[2] A fourth season is renewed for 2027.[3] \
                 The premiere is set for March 2027 on HBO. [unsupported] It won 15 Emmy Awards [1, 4].";
        let cleaned = clean_turn_answer(a);
        assert_eq!(
            cleaned,
            "Three seasons have been released so far. A fourth season is renewed for 2027. It won 15 Emmy Awards."
        );
        // Long answers are cut at a sentence end.
        let long = "This sentence is exactly fifty characters long ok. ".repeat(40);
        let cut = clean_turn_answer(&long);
        assert!(cut.len() <= TURN_ANSWER_CHARS);
        assert!(cut.ends_with("long ok."), "{cut}");
    }

    #[test]
    fn turns_use_the_standalone_question_and_summarise_lists() {
        let mut r = answer_run("and since when?", Some("Since 2020 [1]."), vec![]);
        r.follow_up = follow_up_of("a", "and since when?", "Since when is X the DG of ANFAC?");
        assert_eq!(
            turn_of(&r),
            Turn {
                question: "Since when is X the DG of ANFAC?".into(),
                answer: "Since 2020.".into()
            }
        );
        assert_eq!(
            turn_of(&list_run(7)).answer,
            "a list of 7 professional colleges with fields name, city"
        );
        assert_eq!(
            turn_of(&answer_run("q", None, vec![])).answer,
            NOTHING_FOUND
        );
    }

    /// A store of reports by id, standing in for `AppState::load_report`.
    fn store(runs: Vec<(&str, ScoutReport)>) -> impl Fn(&str) -> Option<ScoutReport> {
        let map: BTreeMap<String, ScoutReport> =
            runs.into_iter().map(|(k, v)| (k.to_string(), v)).collect();
        move |id: &str| map.get(id).cloned()
    }

    #[test]
    fn the_context_walks_the_thread_dedupes_and_rerenders_the_list() {
        let list = list_run(10);
        let mut t2 = answer_run(
            "which are in Zaragoza?",
            Some("All ten [1]."),
            vec![
                // A synthetic list passage from t2's own evidence: skipped,
                // the table comes from the list run itself.
                list_passages("t1", &list)[0].clone(),
                page("https://a.example/x", "shared chunk"),
            ],
        );
        t2.follow_up = follow_up_of(
            "t1",
            "which are in Zaragoza?",
            "Which colleges are in Zaragoza?",
        );
        let mut t3 = answer_run(
            "and in Huesca?",
            Some("None [1]."),
            vec![
                page("https://a.example/x", "shared chunk"),
                page("https://b.example/y", "another"),
            ],
        );
        t3.follow_up = follow_up_of("t2", "and in Huesca?", "Which colleges are in Huesca?");
        t3.run_date = Some("2026-12-10".into());
        let load = store(vec![("t1", list), ("t2", t2), ("t3", t3)]);

        let w = parent_walk("t3", &load).expect("a thread");
        assert!(w.complete);
        let ctx = ThreadContext::from_walk(&w);
        assert_eq!(ctx.parent, "t3");
        assert_eq!(ctx.turns.len(), 3);
        assert_eq!(
            ctx.turns[0].question,
            "professional colleges in Aragón with their city"
        );
        assert_eq!(ctx.turns[2].question, "Which colleges are in Huesca?");
        let list = ctx.list.as_ref().expect("the list run is in the thread");
        assert_eq!(
            (list.run_id.as_str(), list.total, list.rendered),
            ("t1", 10, 10)
        );
        assert_eq!(
            list.summary,
            "professional colleges in Aragón with their city: \
             a list of 10 professional colleges with fields name, city"
        );
        // List rows first, then pages newest turn first, each (url, text) once.
        assert!(is_list_passage(&ctx.passages[0]));
        let pages: Vec<&str> = ctx
            .passages
            .iter()
            .filter(|p| !is_list_passage(p))
            .map(|p| p.url.as_str())
            .collect();
        assert_eq!(pages, ["https://a.example/x", "https://b.example/y"]);
        assert_eq!(
            ctx.passages.iter().filter(|p| is_list_passage(p)).count(),
            1
        );
        assert_eq!(ctx.oldest_date.as_deref(), Some("2026-12-01"));
        assert!(!ctx.undated);
        assert!(ctx.read_before("2026-12-12"));
        assert!(!ctx.read_before("2026-12-01"));
    }

    #[test]
    fn a_missing_parent_a_pruned_ancestor_and_a_deep_thread() {
        let load = store(vec![]);
        assert_eq!(
            parent_walk("gone-1", &load).unwrap_err(),
            ParentRefusal::Missing
        );

        // The root was pruned: the walk keeps what it read.
        let mut t2 = answer_run(
            "and then?",
            Some("Then this."),
            vec![page("https://c.example", "c")],
        );
        t2.follow_up = follow_up_of("pruned-1", "and then?", "What happened then?");
        t2.run_date = None;
        let load = store(vec![("t2", t2)]);
        let w = parent_walk("t2", &load).unwrap();
        assert!(!w.complete);
        let ctx = ThreadContext::from_walk(&w);
        assert_eq!(ctx.turns.len(), 1);
        assert!(ctx.undated, "a report without run_date counts as older");
        assert!(ctx.read_before("2026-12-12"));

        // Twenty runs already: one more is refused; the context turns stop at four.
        let mut runs = Vec::new();
        for i in 0..MAX_THREAD_TURNS {
            let mut r = answer_run(&format!("q{i}"), Some("A."), vec![]);
            if i > 0 {
                r.follow_up = follow_up_of(&format!("r{}", i - 1), "f", &format!("s{i}"));
            }
            runs.push((format!("r{i}"), r));
        }
        let map: BTreeMap<String, ScoutReport> = runs.into_iter().collect();
        let load = move |id: &str| map.get(id).cloned();
        assert_eq!(
            parent_walk("r19", &load).unwrap_err(),
            ParentRefusal::TooDeep
        );
        let w = parent_walk("r18", &load).unwrap();
        assert_eq!(w.runs.len(), 19);
        let ctx = ThreadContext::from_walk(&w);
        assert_eq!(ctx.turns.len(), CONTEXT_TURNS);
        assert_eq!(ctx.turns[3].question, "s18");
    }

    #[test]
    fn coverage_is_reported_when_kept_rows_were_left_out_or_never_rendered() {
        let passages = list_passages("l", &list_run(120));
        assert!(passages.len() >= 3);
        let info = ListInfo {
            run_id: "l".into(),
            total: 120,
            rendered: 120,
            summary: "professional colleges: a list of 120".into(),
        };
        let kept = &passages[..3];
        assert_eq!(list_coverage(kept, kept, &info), None);
        let (a, b) = rows_of(&passages[0]).unwrap();
        assert_eq!(
            list_coverage(kept, &passages[..1], &info),
            Some((b + 1 - a, 120))
        );
        let longer = ListInfo {
            total: 900,
            ..info.clone()
        };
        assert_eq!(list_coverage(kept, kept, &longer).map(|c| c.1), Some(900));
        // Page passages never count as rows.
        let pages = vec![page("https://a.example", "x")];
        assert_eq!(list_coverage(&pages, &pages, &info), None);
    }

    #[test]
    fn a_chunk_carried_through_a_later_turn_keeps_its_first_read_date() {
        let chunk = page("https://a.example/x", "shared chunk");
        let mut t1 = answer_run("q1", Some("A."), vec![chunk.clone()]);
        t1.run_date = Some("2026-12-01".into());
        let mut t2 = answer_run("and then?", Some("B."), vec![chunk]);
        t2.follow_up = follow_up_of("t1", "and then?", "What then?");
        t2.run_date = Some("2026-12-12".into());
        let load = store(vec![("t1", t1), ("t2", t2.clone())]);
        let ctx = ThreadContext::from_walk(&parent_walk("t2", &load).unwrap());
        assert_eq!(ctx.oldest_date.as_deref(), Some("2026-12-01"));
        assert!(ctx.read_before("2026-12-12"));
        // The run that first read it was pruned: its age is unknown.
        let load = store(vec![("t2", t2)]);
        let ctx = ThreadContext::from_walk(&parent_walk("t2", &load).unwrap());
        assert!(ctx.undated);
        assert!(ctx.read_before("2026-12-12"));
    }
}
