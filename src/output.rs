//! Rendering a report.
//!
//! The formats exist for different readers, and the split matters because this
//! tool is meant to be driven by other agents as well as by people. Machine
//! formats go to stdout unadorned — no colour, no progress, nothing that has to be
//! stripped before parsing. Logs go to stderr, always, so a caller can redirect
//! stdout into a file or a pipe and get exactly the payload and nothing else.

use anyhow::Result;
use std::collections::BTreeSet;
use std::fmt::Write as _;

use crate::types::{MissionKind, Outcome, Record, ScoutReport};

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
#[value(rename_all = "lower")]
pub enum Format {
    /// One JSON document with everything, including per-record grounding scores.
    Json,
    /// One JSON object per line: records for a harvest, evidence for an answer.
    /// Streams into `jq` and line-oriented tooling without loading the whole thing.
    Jsonl,
    /// Markdown suitable for a document or a pull request.
    Markdown,
    /// Human-readable text for a terminal.
    Terminal,
    /// Records only, as a spreadsheet.
    Csv,
}

pub fn render(report: &ScoutReport, format: Format) -> Result<String> {
    match format {
        Format::Json => Ok(serde_json::to_string_pretty(report)? + "\n"),
        Format::Jsonl => render_jsonl(report),
        Format::Markdown => Ok(render_markdown(report)),
        Format::Terminal => Ok(render_terminal(report)),
        Format::Csv => render_csv(report),
    }
}

fn render_jsonl(report: &ScoutReport) -> Result<String> {
    let mut out = String::new();
    if report.mission.kind == MissionKind::Harvest {
        for r in &report.records {
            out.push_str(&serde_json::to_string(r)?);
            out.push('\n');
        }
    } else {
        if let Some(answer) = &report.answer {
            out.push_str(&serde_json::to_string(
                &serde_json::json!({"type": "answer", "text": answer}),
            )?);
            out.push('\n');
        }
        for p in &report.evidence {
            out.push_str(&serde_json::to_string(p)?);
            out.push('\n');
        }
    }
    // A trailing summary line so a streaming consumer learns the outcome without
    // having to count what it received.
    out.push_str(&serde_json::to_string(&serde_json::json!({
        "type": "summary",
        "outcome": report.outcome.as_str(),
        "records": report.records.len(),
        "sources": report.sources.len(),
        "stats": report.stats,
    }))?);
    out.push('\n');
    Ok(out)
}

/// Column order for tabular output: the mission's own field order, then anything
/// else that turned up, so the columns match what was asked for.
fn columns(report: &ScoutReport) -> Vec<String> {
    let mut cols: Vec<String> = report.mission.fields.clone();
    let mut extra = BTreeSet::new();
    for r in &report.records {
        for k in r.fields.keys() {
            if !cols.contains(k) {
                extra.insert(k.clone());
            }
        }
    }
    cols.extend(extra);
    cols
}

/// The page a field's value came from, when it is not the row's own. A paper
/// list's bibliographic fields have none: the row's `link` names the work.
fn field_source<'a>(report: &ScoutReport, r: &'a Record, field: &str) -> Option<&'a str> {
    if crate::scout::is_paper_field(&report.mission, field) {
        return None;
    }
    r.provenance
        .get(field)
        .map(|fs| fs.source_url.as_str())
        .filter(|u| *u != r.source_url)
}

/// Fields whose provenance source URL differs from the record's `source_url` in
/// at least one record.  These get extra `{field}_source_url` columns in CSV.
fn provenance_extra_cols(report: &ScoutReport, cols: &[String]) -> Vec<String> {
    let mut extra: Vec<String> = Vec::new();
    for col in cols {
        if crate::scout::is_paper_field(&report.mission, col) {
            continue;
        }
        let has_different = report.records.iter().any(|r| {
            r.provenance
                .get(col)
                .map(|fs| fs.source_url != r.source_url)
                .unwrap_or(false)
        });
        if has_different {
            extra.push(format!("{col}_source_url"));
        }
    }
    extra
}

fn render_csv(report: &ScoutReport) -> Result<String> {
    if report.mission.kind == MissionKind::Answer {
        return answer_csv(report);
    }
    let cols = columns(report);
    let extra_prov = provenance_extra_cols(report, &cols);

    let mut wtr = csv::Writer::from_writer(vec![]);

    let mut header: Vec<String> = cols.clone();
    header.push("source_url".into());
    header.push("grounding".into());
    header.push("constraint_support".into());
    for ep in &extra_prov {
        header.push(ep.clone());
    }
    wtr.write_record(&header)?;

    for r in &report.records {
        let mut row: Vec<String> = cols.iter().map(|c| r.get(c).to_string()).collect();
        row.push(r.source_url.clone());
        row.push(format!("{:.2}", r.grounding));
        row.push(format!("{:.2}", r.constraint_support));
        for ep in &extra_prov {
            // Strip the trailing "_source_url" suffix to recover the field name.
            let field = ep.trim_end_matches("_source_url");
            let url = r
                .provenance
                .get(field)
                .map(|fs| fs.source_url.as_str())
                .unwrap_or("");
            row.push(url.to_string());
        }
        wtr.write_record(&row)?;
    }
    Ok(String::from_utf8(wtr.into_inner()?)?)
}

/// An answer run as one row per requested field.
fn answer_csv(report: &ScoutReport) -> Result<String> {
    let mut wtr = csv::Writer::from_writer(vec![]);
    wtr.write_record([
        "field",
        "value",
        "status",
        "estimated",
        "source_url",
        "support",
    ])?;
    for f in &report.answer_fields {
        let status = serde_json::to_value(f.status)?;
        wtr.write_record([
            f.field.as_str(),
            f.value.as_deref().unwrap_or(""),
            status.as_str().unwrap_or(""),
            if f.estimated { "true" } else { "false" },
            f.source_url.as_deref().unwrap_or(""),
            &f.support.map(|s| format!("{s:.2}")).unwrap_or_default(),
        ])?;
    }
    Ok(String::from_utf8(wtr.into_inner()?)?)
}

/// The records of a harvest as one GFM table, or an empty string when there
/// are none.
fn records_table(report: &ScoutReport) -> String {
    let mut s = String::new();
    if report.records.is_empty() {
        return s;
    }
    let cols = columns(report);
    // `status` says why a row is not complete (see `scout::record_status`):
    // a list cut to the requested count shows the incomplete rows after the
    // complete ones, and without it they read as results.
    let _ = writeln!(
        s,
        "| # | {} | source | grounding | status |",
        cols.join(" | ")
    );
    // The delimiter row must have exactly as many cells as the header —
    // `#`, one per field, `source`, `grounding` — or GFM does not treat
    // the block as a table at all and every renderer prints the raw
    // pipes as a paragraph. Measured 2026-09-21 with marked 15: the
    // previous line emitted `|---|---|---||---|---|` for two fields, a
    // 6-cell row with a doubled pipe against a 5-cell header, and no
    // table appeared in the UI.
    let _ = writeln!(s, "|{}", "---|".repeat(cols.len() + 4));
    for (i, r) in report.records.iter().enumerate() {
        let values: Vec<String> = cols
            .iter()
            .map(|c| {
                let val = escape_pipes(r.get(c));
                let prov_note = field_source(report, r, c).map(|u| format!(" ← {u}"));
                match prov_note {
                    Some(note) => format!("{val}{}", escape_pipes(&note)),
                    None => val,
                }
            })
            .collect();
        let _ = writeln!(
            s,
            "| {} | {} | [link]({}) | {:.2} | {} |",
            i + 1,
            values.join(" | "),
            r.source_url,
            r.grounding,
            escape_pipes(&crate::scout::record_status(r, &report.mission))
        );
    }
    s
}

/// The result itself, with none of the frame around it: an answer's prose, or
/// a harvest's table. No title, outcome line, sources, notes or run stats —
/// the web UI shows those in their own panels, and repeating them inside the
/// reply buries it.
pub fn markdown_body(report: &ScoutReport) -> String {
    match report.mission.kind {
        MissionKind::Harvest => records_table(report),
        MissionKind::Answer => report.answer.clone().unwrap_or_default(),
    }
}

/// What a source line adds on an academic run: " · {year} · {venue} ·
/// {label}" for each part known, plus the passage's origin label.
pub fn source_suffix(report: &ScoutReport, p: &crate::types::Passage) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(m) = report.papers.get(&p.url) {
        if let Some(y) = m.year {
            parts.push(y.to_string());
        }
        if let Some(v) = &m.venue {
            parts.push(v.clone());
        }
        if !m.label.is_empty() {
            parts.push(m.label.clone());
        }
    }
    if let Some(l) = p.origin.label() {
        parts.push(l.to_string());
    }
    parts.iter().map(|x| format!(" · {x}")).collect()
}

/// The line under a follow-up's title: what the run actually answered.
fn follow_up_line(report: &ScoutReport) -> Option<String> {
    report
        .follow_up
        .as_ref()
        .map(|f| format!("Asked as a follow-up; answered as: {}", f.standalone))
}

/// A source that is webscout's own earlier list (a relative download path):
/// shown as text, since it is no link outside the server's own UI.
fn is_own_list(url: &str) -> bool {
    url.starts_with("/api/runs/")
}

fn render_markdown(report: &ScoutReport) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "# {}\n", report.query);
    if let Some(line) = follow_up_line(report) {
        let _ = writeln!(s, "*{line}*\n");
    }
    let _ = writeln!(
        s,
        "**{}** — {}\n",
        report.outcome.as_str().to_uppercase(),
        gloss(report)
    );

    if report.mission.kind == MissionKind::Harvest {
        if !report.records.is_empty() {
            s.push_str(&records_table(report));
            let _ = writeln!(s);
        }
    } else {
        if let Some(answer) = &report.answer {
            let _ = writeln!(s, "{answer}\n");
        }
        if !report.evidence.is_empty() {
            let _ = writeln!(s, "## Sources\n");
            for (i, p) in report.evidence.iter().enumerate() {
                if is_own_list(&p.url) {
                    let _ = writeln!(
                        s,
                        "{}. {} ({}) — supports {:.2}",
                        i + 1,
                        p.title,
                        p.url,
                        p.supports
                    );
                    continue;
                }
                let _ = writeln!(
                    s,
                    "{}. [{}]({}) — supports {:.2}{}",
                    i + 1,
                    p.title,
                    p.url,
                    p.supports,
                    source_suffix(report, p)
                );
            }
            let _ = writeln!(s);
        }
    }

    if !report.quarantined_sources.is_empty() {
        let _ = writeln!(s, "## Quarantined\n");
        let _ = writeln!(
            s,
            "These pages contained text addressed to an AI reader. They were kept away \
             from the generative model and contributed nothing.\n"
        );
        for u in &report.quarantined_sources {
            // `<…>` autolinks only absolute urls; a relative one reads as a tag.
            if is_own_list(u) {
                let _ = writeln!(s, "- {u}");
            } else {
                let _ = writeln!(s, "- <{u}>");
            }
        }
        let _ = writeln!(s);
    }

    if !report.notes.is_empty() {
        let _ = writeln!(s, "## Notes\n");
        for n in &report.notes {
            let _ = writeln!(s, "- {n}");
        }
        let _ = writeln!(s);
    }

    let _ = writeln!(s, "---\n");
    let _ = writeln!(s, "{}", stats_line(report));
    s
}

fn render_terminal(report: &ScoutReport) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "\n{}", "=".repeat(78));
    let _ = writeln!(s, "{}", report.query);
    if let Some(line) = follow_up_line(report) {
        let _ = writeln!(s, "{line}");
    }
    let _ = writeln!(s, "{}", "=".repeat(78));
    let _ = writeln!(
        s,
        "{}: {}\n",
        report.outcome.as_str().to_uppercase(),
        gloss(report)
    );

    if report.mission.kind == MissionKind::Harvest {
        let cols = columns(report);
        for (i, r) in report.records.iter().enumerate() {
            let primary: Vec<String> = cols
                .iter()
                .map(|c| {
                    let v = r.get(c);
                    if v.is_empty() {
                        return String::new();
                    }
                    let prov_note = field_source(report, r, c).map(|u| format!(" ← {u}"));
                    match prov_note {
                        Some(note) => format!("{}: {}{}", c, v, note),
                        None => format!("{}: {}", c, v),
                    }
                })
                .filter(|p| !p.is_empty())
                .collect();
            let _ = writeln!(s, "{:>4}. {}", i + 1, primary.join("  |  "));
            let _ = writeln!(
                s,
                "      {} (grounding {:.2}; {})",
                r.source_url,
                r.grounding,
                crate::scout::record_status(r, &report.mission)
            );
        }
        if !report.records.is_empty() {
            let _ = writeln!(
                s,
                "\n{} record(s) from {} source(s).",
                report.records.len(),
                report.sources.len()
            );
        }
    } else {
        if let Some(answer) = &report.answer {
            let _ = writeln!(s, "{answer}\n");
        }
        if !report.evidence.is_empty() {
            let _ = writeln!(s, "Sources:");
            for (i, p) in report.evidence.iter().enumerate() {
                let _ = writeln!(s, "  [{}] {}{}", i + 1, p.url, source_suffix(report, p));
            }
        }
    }

    if !report.quarantined_sources.is_empty() {
        let _ = writeln!(
            s,
            "\n!! {} page(s) tried to address the model and were quarantined:",
            report.quarantined_sources.len()
        );
        for u in &report.quarantined_sources {
            let _ = writeln!(s, "   {u}");
        }
    }

    if !report.notes.is_empty() {
        let _ = writeln!(s, "\nNotes:");
        for n in &report.notes {
            let _ = writeln!(s, "  - {n}");
        }
    }

    let _ = writeln!(s, "\n{}", "-".repeat(78));
    let _ = writeln!(s, "{}", stats_line(report));
    s
}

/// One plain-language line explaining the outcome.
pub fn gloss(report: &ScoutReport) -> String {
    let harvest = report.mission.kind == MissionKind::Harvest;
    // The run's own counts (`Stats::records_found` / `records_complete`), not
    // the length of whatever slice of the records this report was cut to.
    let (found, complete) = if report.stats.records_found > 0 {
        (report.stats.records_found, report.stats.records_complete)
    } else {
        (report.records.len(), report.records.len())
    };
    match report.outcome {
        Outcome::Complete if harvest && report.stats.records_estimated > 0 => format!(
            "collected {complete} verified records and {} met by estimate",
            report.stats.records_estimated
        ),
        Outcome::Complete if harvest => {
            format!("collected {complete} verified records")
        }
        Outcome::Complete => "the evidence answers the question".into(),
        // "of the 0 requested" read as nonsense on an open-ended list.
        Outcome::Partial if harvest => match report.mission.target_count {
            Some(target) => format!(
                "{complete} of the {target} requested meet every requirement ({found} found; \
                 the rest are listed with what is missing or unverified)"
            ),
            None => format!(
                "found {found} records, {complete} complete; the rest are missing details or \
                 could not be fully verified"
            ),
        },
        Outcome::Partial => "part of the question is answered, with gaps remaining".into(),
        Outcome::Truncated => format!(
            "stopped at the round ceiling with {found} records ({complete} complete) and more \
             still appearing"
        ),
        Outcome::Empty if harvest => "nothing verifiable was found".into(),
        Outcome::Empty => {
            "nothing found. Treat this as absence of evidence, not evidence of absence".into()
        }
    }
}

fn stats_line(report: &ScoutReport) -> String {
    let st = &report.stats;
    let mut s = format!(
        "{} round(s), {} queries, {} pages, {} chunks in {:.1}s. \
         Jev: {} requests, {} tokens, ${:.4}. LLM: {} requests, {} prompt + {} completion tokens.",
        st.rounds,
        st.queries_issued,
        st.pages_fetched,
        st.chunks_examined,
        st.elapsed_secs,
        st.jev_requests,
        st.jev_input_tokens,
        st.jev_cost_usd,
        st.llm_requests,
        st.llm_prompt_tokens,
        st.llm_completion_tokens,
    );
    if st.rejected_ungrounded > 0 || st.quarantined > 0 {
        let _ = write!(
            s,
            " Rejected {} ungrounded record(s); quarantined {} passage(s).",
            st.rejected_ungrounded, st.quarantined
        );
    }
    // The answer-path guard: reported only when it fired, like the two above.
    if st.unsupported_claims > 0 {
        let _ = write!(
            s,
            " {} of {} answer claim(s) unsupported by the evidence and marked in the text.",
            st.unsupported_claims, st.claims_checked
        );
    }
    // Show enrichment and link-following stats when non-zero (Package B populates these).
    if st.entities_discovered > 0 || st.entities_enriched > 0 || st.links_followed > 0 {
        let _ = write!(s, " Entities: {} discovered", st.entities_discovered);
        if st.entities_enriched > 0 {
            let _ = write!(s, ", {} enriched", st.entities_enriched);
        }
        if st.links_followed > 0 {
            let _ = write!(s, ". Links followed: {}", st.links_followed);
        }
        if st.enrich_searches > 0 {
            let _ = write!(s, ". Enrich searches: {}", st.enrich_searches);
        }
        s.push('.');
    }
    s
}

fn escape_pipes(s: &str) -> String {
    s.replace('|', r"\|").replace('\n', " ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::*;
    use std::collections::BTreeMap;

    fn sample() -> ScoutReport {
        let mut fields = BTreeMap::new();
        fields.insert("name".to_string(), "Coop Alpha".to_string());
        fields.insert("email".to_string(), "info@alpha.coop".to_string());

        ScoutReport {
            query: "cooperatives with emails".into(),
            mission: Mission {
                query: "cooperatives with emails".into(),
                kind: MissionKind::Harvest,
                target_count: Some(2),
                fields: vec!["name".into(), "email".into()],
                determination_fields: vec![],
                topic: "cooperatives".into(),
                constraints: vec![],
                constraint_glosses: vec![],
                unlistable_constraints: vec![],
                set_defining: vec![],
                listing_core: String::new(),
                simple: false,
                entity_field: "name".into(),
                anchors: vec![],
                scope: String::new(),
                entity_type: String::new(),
                time_sensitive: false,
                academic: false,
                paper_list: false,
                wants_retracted: false,
                subject_constraints: Vec::new(),
                bibliographic_constraints: Vec::new(),
                status_constraints: Vec::new(),
                importance_constraints: Vec::new(),
                ranked_by_importance: false,
                term_question: false,
                type_constraint: None,
                deciding_field: Vec::new(),
                pinned_fields: Vec::new(),
            },
            outcome: Outcome::Partial,
            records: vec![Record {
                fields,
                source_url: "https://example.org/list".into(),
                source_title: Some("List".into()),
                grounding: 0.93,
                provenance: BTreeMap::new(),
                constraint_support: 1.0,
                constraint_status: Vec::new(),
                entity_binding: EntityBinding::Unresolved,
                paper: None,
                topic_unverified: false,
                relevance: None,
            }],
            answer: None,
            evidence: vec![],
            sources: vec!["https://example.org/list".into()],
            quarantined_sources: vec![],
            notes: vec![],
            stats: Stats::default(),
            follow_up: None,
            run_date: None,
            papers: Default::default(),
            answer_fields: Vec::new(),
        }
    }

    /// Build a sample report where the email field was sourced from a different page.
    fn sample_with_provenance() -> ScoutReport {
        let mut r = sample();
        r.records[0].provenance.insert(
            "email".to_string(),
            FieldSource {
                source_url: "https://example.org/contact".into(),
                grounding: 0.88,
            },
        );
        r
    }

    #[test]
    fn an_answer_csv_has_one_row_per_field() {
        let mut r = sample();
        r.mission.kind = MissionKind::Answer;
        r.answer_fields = vec![crate::types::AnswerField {
            field: "official_website".into(),
            value: Some("https://ceesg.gal/".into()),
            status: crate::types::FieldStatus::Found,
            estimated: false,
            source_url: Some("https://ceesg.gal/".into()),
            sources: vec![1],
            support: Some(0.93),
        }];
        let out = render(&r, Format::Csv).unwrap();
        let mut lines = out.lines();
        assert_eq!(
            lines.next(),
            Some("field,value,status,estimated,source_url,support")
        );
        assert_eq!(
            lines.next(),
            Some("official_website,https://ceesg.gal/,found,false,https://ceesg.gal/,0.93")
        );
    }

    #[test]
    fn csv_has_header_and_row() {
        let out = render(&sample(), Format::Csv).unwrap();
        let mut lines = out.lines();
        assert_eq!(
            lines.next().unwrap(),
            "name,email,source_url,grounding,constraint_support"
        );
        assert!(
            lines
                .next()
                .unwrap()
                .starts_with("Coop Alpha,info@alpha.coop,")
        );
    }

    #[test]
    fn csv_adds_provenance_source_url_column() {
        let out = render(&sample_with_provenance(), Format::Csv).unwrap();
        let mut lines = out.lines();
        let header = lines.next().unwrap();
        assert!(
            header.contains("email_source_url"),
            "header should contain email_source_url: {header}"
        );
        let row = lines.next().unwrap();
        assert!(
            row.contains("https://example.org/contact"),
            "row should contain the provenance URL: {row}"
        );
    }

    #[test]
    fn a_paper_lists_bibliographic_fields_carry_no_per_field_source() {
        let mut r = sample();
        r.mission.paper_list = true;
        r.mission.fields = vec!["title".into(), "venue".into()];
        r.records[0]
            .fields
            .insert("title".into(), "Pinocchio".into());
        r.records[0]
            .fields
            .insert("venue".into(), "IEEE S&P".into());
        for f in ["title", "venue"] {
            r.records[0].provenance.insert(
                f.to_string(),
                FieldSource {
                    source_url: "https://openalex.org/W1".into(),
                    grounding: 1.0,
                },
            );
        }
        for fmt in [Format::Csv, Format::Markdown, Format::Terminal] {
            let out = render(&r, fmt).unwrap();
            assert!(!out.contains("openalex.org/W1"), "{out}");
        }
    }

    #[test]
    fn csv_no_extra_col_when_provenance_matches_source_url() {
        let mut r = sample();
        // Provenance URL == source_url → no extra column.
        r.records[0].provenance.insert(
            "email".to_string(),
            FieldSource {
                source_url: "https://example.org/list".into(),
                grounding: 0.93,
            },
        );
        let out = render(&r, Format::Csv).unwrap();
        assert!(
            !out.contains("email_source_url"),
            "should not add column when provenance matches source_url: {out}"
        );
    }

    #[test]
    fn jsonl_emits_one_record_then_a_summary() {
        let out = render(&sample(), Format::Jsonl).unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 2, "one record plus one summary");
        let summary: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(summary["type"], "summary");
        assert_eq!(summary["outcome"], "partial");
    }

    #[test]
    fn json_round_trips() {
        let out = render(&sample(), Format::Json).unwrap();
        let back: ScoutReport = serde_json::from_str(&out).unwrap();
        assert_eq!(back.records.len(), 1);
        assert_eq!(back.outcome, Outcome::Partial);
    }

    #[test]
    fn markdown_columns_follow_the_mission_field_order() {
        // Records are BTreeMaps, so "email" sorts before "name"; the table must
        // still present the columns the user asked for, in that order.
        let out = render(&sample(), Format::Markdown).unwrap();
        assert!(
            out.contains("| # | name | email | source | grounding |"),
            "got:\n{out}"
        );
    }

    /// GFM only recognises a table when the delimiter row has exactly as many
    /// cells as the header. An earlier version emitted one cell too many and a
    /// doubled pipe, so marked rendered every harvest table as a paragraph of
    /// raw pipes and nobody noticed, because the old test only checked the
    /// header. Count the cells of every row instead.
    #[test]
    fn markdown_table_rows_all_have_the_same_cell_count() {
        let out = render(&sample(), Format::Markdown).unwrap();
        let rows: Vec<&str> = out
            .lines()
            .filter(|l| l.trim_start().starts_with('|'))
            .collect();
        assert!(rows.len() >= 3, "expected a table, got:\n{out}");
        let cells = |row: &str| row.trim().trim_matches('|').split('|').count();
        let header = cells(rows[0]);
        for (i, row) in rows.iter().enumerate() {
            assert_eq!(
                cells(row),
                header,
                "row {i} has {} cells against a {header}-cell header:\n{row}",
                cells(row)
            );
        }
        assert!(
            !out.contains("||"),
            "a doubled pipe breaks the table:\n{out}"
        );
    }

    #[test]
    fn markdown_escapes_pipes_in_values() {
        let mut r = sample();
        r.records[0].fields.insert("name".into(), "A | B".into());
        let out = render(&r, Format::Markdown).unwrap();
        assert!(out.contains(r"A \| B"));
    }

    #[test]
    fn terminal_shows_per_field_provenance_when_different() {
        let out = render(&sample_with_provenance(), Format::Terminal).unwrap();
        assert!(
            out.contains("← https://example.org/contact"),
            "terminal should show per-field provenance: {out}"
        );
    }

    /// The body is the table alone: the frame (title, outcome, notes, stats)
    /// is laid out by the reader, not repeated inside the reply.
    #[test]
    fn markdown_body_is_the_result_without_its_frame() {
        let r = sample();
        let body = markdown_body(&r);
        assert!(body.starts_with("| # | name | email |"), "{body}");
        assert!(body.contains("info@alpha.coop"));
        assert!(!body.contains("# cooperatives"), "no title");
        assert!(!body.contains("---\n\n"), "no stats rule");

        let mut a = sample();
        a.mission.kind = MissionKind::Answer;
        a.answer = Some("Alpha is a cooperative [1].".into());
        assert_eq!(markdown_body(&a), "Alpha is a cooperative [1].");
    }

    /// An open-ended list has no target to be "of".
    #[test]
    fn partial_gloss_without_a_target_names_no_zero() {
        let mut r = sample();
        r.mission.target_count = None;
        let g = gloss(&r);
        assert!(!g.contains("of the 0"), "{g}");
        assert!(g.starts_with("found 1 records"), "{g}");
    }

    /// Rows met by estimate are named, not left to read as a shortfall.
    #[test]
    fn complete_gloss_counts_estimated_rows() {
        let mut r = sample();
        r.outcome = Outcome::Complete;
        r.stats.records_found = 10;
        r.stats.records_complete = 4;
        r.stats.records_estimated = 6;
        assert_eq!(
            gloss(&r),
            "collected 4 verified records and 6 met by estimate"
        );
    }

    #[test]
    fn stats_line_shows_enrichment_when_nonzero() {
        let mut r = sample();
        r.stats.entities_discovered = 10;
        r.stats.entities_enriched = 5;
        r.stats.links_followed = 3;
        let out = render(&r, Format::Terminal).unwrap();
        assert!(out.contains("10 discovered"), "got: {out}");
        assert!(out.contains("5 enriched"), "got: {out}");
        assert!(out.contains("Links followed: 3"), "got: {out}");
    }

    #[test]
    fn academic_sources_carry_year_venue_and_labels() {
        let mut r = sample_marked_answer();
        let paper = |url: &str, origin| Passage {
            url: url.into(),
            title: "Attention Is All You Need".into(),
            text: "x".into(),
            supports: 0.9,
            injection: 0.0,
            currency: 1.0,
            part_support: vec![],
            origin,
        };
        r.evidence = vec![
            paper("https://arxiv.org/pdf/1706.03762", Default::default()),
            paper(
                "https://nejm.org/doi/10.1056/x",
                crate::types::PassageOrigin::Abstract,
            ),
        ];
        r.papers.insert(
            "https://arxiv.org/pdf/1706.03762".into(),
            crate::types::PaperMeta {
                title: "Attention Is All You Need".into(),
                year: Some(2017),
                venue: Some("NeurIPS".into()),
                label: "preprint copy of a paper published in NeurIPS (2017)".into(),
                ..Default::default()
            },
        );
        let md = render(&r, Format::Markdown).unwrap();
        assert!(
            md.contains("— supports 0.90 · 2017 · NeurIPS · preprint copy of a paper published in NeurIPS (2017)\n"),
            "{md}"
        );
        assert!(
            md.contains("— supports 0.90 · abstract only: the paper's body was not read\n"),
            "{md}"
        );
        let term = render(&r, Format::Terminal).unwrap();
        assert!(
            term.contains("[1] https://arxiv.org/pdf/1706.03762 · 2017 · NeurIPS"),
            "{term}"
        );
        let json = render(&r, Format::Json).unwrap();
        assert!(json.contains("\"papers\""), "JSON carries papers as is");
        // A run with no papers prints its sources exactly as before.
        let plain = render(&sample_marked_answer(), Format::Markdown).unwrap();
        assert!(!plain.contains(" · "), "{plain}");
    }

    #[test]
    fn a_follow_up_says_how_it_was_read_and_list_sources_are_not_links() {
        let mut r = sample_marked_answer();
        r.query = "and since when?".into();
        r.follow_up = Some(FollowUp {
            of: "t1".into(),
            question: "and since when?".into(),
            standalone: "Since when has the show aired?".into(),
        });
        r.evidence = vec![Passage {
            url: "/api/runs/t0/download?format=csv#rows-1-25".into(),
            title: "Earlier list, rows 1-25 of 40: shows (request_id t0)".into(),
            text: "x".into(),
            supports: 0.9,
            injection: 0.0,
            currency: 1.0,
            part_support: vec![],
            origin: Default::default(),
        }];
        let md = render(&r, Format::Markdown).unwrap();
        assert!(md.starts_with("# and since when?\n"), "{md}");
        assert!(
            md.contains("Asked as a follow-up; answered as: Since when has the show aired?"),
            "{md}"
        );
        assert!(
            !md.contains("](/api/runs/"),
            "a list source is text, not a link: {md}"
        );
        assert!(
            md.contains("/api/runs/t0/download?format=csv#rows-1-25"),
            "{md}"
        );
        let term = render(&r, Format::Terminal).unwrap();
        assert!(
            term.contains("Asked as a follow-up; answered as: Since when has the show aired?"),
            "{term}"
        );
        // A plain run prints no such line.
        let plain = render(&sample_marked_answer(), Format::Markdown).unwrap();
        assert!(!plain.contains("Asked as a follow-up"));
    }

    #[test]
    fn a_quarantined_list_source_is_plain_text_in_markdown() {
        let mut r = sample_marked_answer();
        r.quarantined_sources = vec![
            "/api/runs/t0/download?format=csv#rows-1-25".into(),
            "https://evil.example/page".into(),
        ];
        let md = render(&r, Format::Markdown).unwrap();
        assert!(
            md.contains("- /api/runs/t0/download?format=csv#rows-1-25\n"),
            "{md}"
        );
        assert!(!md.contains("</api/runs/"), "{md}");
        assert!(md.contains("- <https://evil.example/page>"), "{md}");
    }

    /// An answer report whose second sentence was marked by the per-claim check.
    fn sample_marked_answer() -> ScoutReport {
        let mut r = sample();
        r.mission.kind = MissionKind::Answer;
        r.mission.fields.clear();
        r.records.clear();
        r.outcome = Outcome::Partial;
        r.answer = Some(
            "Three seasons have been released [2]. The fourth season will premiere in \
             March 2027 on HBO Max. [unsupported]"
                .into(),
        );
        r.stats.claims_checked = 2;
        r.stats.unsupported_claims = 1;
        r
    }

    #[test]
    fn terminal_shows_the_unsupported_marker_in_the_answer_text() {
        let out = render(&sample_marked_answer(), Format::Terminal).unwrap();
        assert!(
            out.contains("March 2027 on HBO Max. [unsupported]"),
            "the marker is part of the answer and must render: {out}"
        );
    }

    #[test]
    fn markdown_shows_the_unsupported_marker_in_the_answer_text() {
        let out = render(&sample_marked_answer(), Format::Markdown).unwrap();
        assert!(out.contains("[unsupported]"), "got: {out}");
    }

    #[test]
    fn stats_line_reports_unsupported_claims_when_nonzero() {
        let out = render(&sample_marked_answer(), Format::Terminal).unwrap();
        assert!(
            out.contains("1 of 2 answer claim(s) unsupported"),
            "got: {out}"
        );
    }

    #[test]
    fn json_carries_the_claim_stats_and_the_marked_answer() {
        let out = render(&sample_marked_answer(), Format::Json).unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["stats"]["claims_checked"], 2);
        assert_eq!(v["stats"]["unsupported_claims"], 1);
        assert!(
            v["answer"].as_str().unwrap().contains("[unsupported]"),
            "the marked answer must survive JSON rendering"
        );
        // And it round-trips, so a stored report keeps the counts.
        let back: ScoutReport = serde_json::from_str(&out).unwrap();
        assert_eq!(back.stats.unsupported_claims, 1);
        assert_eq!(back.stats.claims_checked, 2);
    }

    /// A report written before these fields existed must still load, reading as
    /// "not checked" rather than as "checked and clean".
    #[test]
    fn stats_claim_fields_default_to_zero_when_absent() {
        let mut v = serde_json::to_value(Stats::default()).unwrap();
        let obj = v.as_object_mut().unwrap();
        obj.remove("claims_checked");
        obj.remove("unsupported_claims");
        let st: Stats = serde_json::from_value(v).expect("legacy stats parse");
        assert_eq!(st.claims_checked, 0);
        assert_eq!(st.unsupported_claims, 0);
    }

    #[test]
    fn stats_line_silent_about_claims_when_none_were_unsupported() {
        let mut r = sample_marked_answer();
        r.stats.unsupported_claims = 0;
        let out = render(&r, Format::Terminal).unwrap();
        assert!(!out.contains("unsupported by the evidence"), "got: {out}");
    }

    #[test]
    fn stats_line_silent_when_enrichment_zero() {
        let out = render(&sample(), Format::Terminal).unwrap();
        assert!(!out.contains("discovered"), "got: {out}");
        assert!(!out.contains("enriched"), "got: {out}");
    }
}
