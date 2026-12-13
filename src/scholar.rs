//! Scholarly metadata for academic mode: OpenAlex, Crossref and arXiv
//! clients, and the code rules the mode decides with (paper ids in urls,
//! exact-title matching, preprint labels, three-valued retraction status).
//! Design: `docs/specs/2026-12-12-academic-mode-design.md`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use serde::Deserialize;
use serde_json::Value;

use crate::types::{Hit, PaperKind, PaperMeta, Retraction};

pub use crate::browser::ACADEMIC_CORE_DOMAINS;

/// Planner domains kept after normalisation, before Jev admits them.
pub const ACADEMIC_MAX_DOMAINS: usize = 60;

/// A doi.org link to a publisher's DOI, not a preprint server's DataCite one
/// (arXiv 10.48550, Zenodo 10.5281, SSRN 10.2139, OSF 10.31219/10.31234).
fn is_publisher_doi_link(url: &str) -> bool {
    let Some(doi) = url
        .strip_prefix("https://doi.org/")
        .or_else(|| url.strip_prefix("http://doi.org/"))
        .or_else(|| url.strip_prefix("https://dx.doi.org/"))
    else {
        return false;
    };
    doi.starts_with("10.")
        && ![
            "10.48550/",
            "10.5281/",
            "10.2139/",
            "10.31219/",
            "10.31234/",
            "10.1101/",
        ]
        .iter()
        .any(|p| doi.starts_with(p))
}

/// Hosts whose copy of a paper is a preprint-server copy.
const PREPRINT_SERVERS: &[&str] = &[
    "arxiv.org",
    "biorxiv.org",
    "medrxiv.org",
    "ssrn.com",
    "eprint.iacr.org",
    "preprints.org",
    "osf.io",
    "researchsquare.com",
];

/// OpenAlex calls in flight at once.
const SCHOLAR_CONCURRENCY: usize = 8;
/// Crossref's public pool answers `x-concurrency-limit: 1`, 5 requests/s:
/// three of six parallel DOI calls came back 429 (probed 2026-12-12), and
/// round 1 reported those papers' retraction status as unknown.
const CROSSREF_GAP: Duration = Duration::from_millis(220);
/// NCBI's E-utilities allow 3 requests/s without a key.
const NCBI_GAP: Duration = Duration::from_millis(350);
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);
const SEARCH_TIMEOUT: Duration = Duration::from_secs(8);
/// What a search costs when the response does not say (measured 2026-12-12).
const DEFAULT_SEARCH_USD: f64 = 0.001;
/// A discovery hit's snippet: the triage snippet budget of the other lanes.
const HIT_SNIPPET_CHARS: usize = 600;
const SELECT: &str = "id,doi,ids,title,publication_year,type,cited_by_count,is_retracted,\
authorships,primary_location,best_oa_location,locations,abstract_inverted_index";

// ------------------------------------------------------------------ ids --

/// OpenAlex source types that publish: their location is a venue.
const VENUE_SOURCE_TYPES: &[&str] = &["journal", "conference", "book series", "ebook platform"];

/// OpenAlex work types that are not a published paper whatever the location.
const UNPUBLISHED_TYPES: &[&str] = &["preprint", "posted-content", "report", "dissertation"];

/// OpenAlex work types that are no publication at all: never a list row.
pub const NOT_PUBLICATIONS: &[&str] = &[
    "dataset",
    "other",
    "paratext",
    "erratum",
    "peer-review",
    "grant",
    "supplementary-materials",
    "libguides",
    "retraction",
];

/// Paper identifiers a url carries in itself (no network).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PaperIds {
    /// Without a version suffix.
    pub arxiv: Option<String>,
    pub pmid: Option<String>,
    pub pmcid: Option<String>,
    /// Lowercased.
    pub doi: Option<String>,
}

impl PaperIds {
    pub fn any(&self) -> bool {
        self.arxiv.is_some() || self.pmid.is_some() || self.pmcid.is_some() || self.doi.is_some()
    }
}

fn re(
    pat: &'static str,
    cell: &'static std::sync::OnceLock<regex::Regex>,
) -> &'static regex::Regex {
    cell.get_or_init(|| regex::Regex::new(pat).expect("static regex"))
}

fn arxiv_id_re() -> &'static regex::Regex {
    static R: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    re(
        r"^(\d{4}\.\d{4,5}|[a-z][a-z\-]*(?:\.[A-Z]{2})?/\d{7})(?:v\d+)?$",
        &R,
    )
}

/// The arXiv id in `arxiv.org/(abs|pdf)/<id>[vN][.pdf]` or
/// `doi.org/10.48550/arxiv.<id>`, version dropped.
pub fn arxiv_id(url: &str) -> Option<String> {
    let u = url::Url::parse(url).ok()?;
    let host = u
        .host_str()?
        .trim_start_matches("www.")
        .to_ascii_lowercase();
    let path = percent_decode(u.path());
    let raw = if host == "arxiv.org" || host == "export.arxiv.org" {
        let rest = path
            .strip_prefix("/abs/")
            .or_else(|| path.strip_prefix("/pdf/"))?;
        rest.trim_end_matches('/')
            .trim_end_matches(".pdf")
            .to_string()
    } else if host == "doi.org" || host == "dx.doi.org" {
        let low = path.to_ascii_lowercase();
        low.strip_prefix("/10.48550/arxiv.")?.to_string()
    } else {
        return None;
    };
    let caps = arxiv_id_re().captures(&raw)?;
    Some(caps[1].to_string())
}

/// Every paper id the url itself carries. A DOI only in a page's text is
/// never used: it can be a cited paper's, or the retracted one's on its notice.
pub fn ids_from_url(url: &str) -> PaperIds {
    let mut ids = PaperIds {
        arxiv: arxiv_id(url),
        ..Default::default()
    };
    let Ok(u) = url::Url::parse(url) else {
        return ids;
    };
    let host = u
        .host_str()
        .unwrap_or_default()
        .trim_start_matches("www.")
        .to_ascii_lowercase();
    let path = percent_decode(u.path());
    static PMID: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static PMC: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static EPMC: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    if host == "pubmed.ncbi.nlm.nih.gov"
        && let Some(c) = re(r"^/(\d{1,9})/?$", &PMID).captures(&path)
    {
        ids.pmid = Some(c[1].to_string());
    }
    if (host == "pmc.ncbi.nlm.nih.gov" || host == "ncbi.nlm.nih.gov")
        && let Some(c) = re(r"(?i)/articles/(PMC\d+)", &PMC).captures(&path)
    {
        ids.pmcid = Some(c[1].to_ascii_uppercase());
    }
    if host == "europepmc.org"
        && let Some(c) =
            re(r"(?i)^/(?:abstract|article)/(MED|PMC)/(PMC)?(\d+)", &EPMC).captures(&path)
    {
        if c[1].eq_ignore_ascii_case("MED") {
            ids.pmid = Some(c[3].to_string());
        } else {
            ids.pmcid = Some(format!("PMC{}", &c[3]));
        }
    }
    if ids.arxiv.is_none() {
        let query = u.query().map(percent_decode).unwrap_or_default();
        ids.doi = doi_in(&path)
            .or_else(|| doi_in(&query))
            .or_else(|| acl_doi_url(url).and_then(|d| doi_in(&d)))
            .or_else(|| nature_doi(&host, &path));
    }
    ids
}

/// A nature.com article's DOI, `10.1038/<id>`, which its url carries.
fn nature_doi(host: &str, path: &str) -> Option<String> {
    static NATURE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    if host != "nature.com" {
        return None;
    }
    let c = re(
        r"^/articles/([A-Za-z0-9][A-Za-z0-9.-]*?)(?:\.pdf)?/?$",
        &NATURE,
    )
    .captures(path)?;
    Some(format!("10.1038/{}", c[1].to_ascii_lowercase()))
}

/// A DOI in a url path or query: cut at the first `/suppl`, `/full`, `/pdf`,
/// `/abstract` or `/epdf` segment after it, trailing punctuation stripped.
pub fn doi_in(s: &str) -> Option<String> {
    static DOI: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let m = re(r"10\.\d{4,9}/[^\s?#&]+", &DOI).find(s)?;
    let mut doi = m.as_str().to_string();
    let low = doi.to_ascii_lowercase();
    let cut = ["/suppl", "/full", "/pdf", "/abstract", "/epdf"]
        .iter()
        .filter_map(|seg| low.find(seg))
        .min();
    if let Some(i) = cut {
        doi.truncate(i);
    }
    let doi = doi
        .trim_end_matches(['.', ',', ';', ':', ')', ']', '/', '"', '\''])
        .to_ascii_lowercase();
    // A file or version suffix is not part of the DOI: Springer's
    // `/content/pdf/<doi>.pdf`, bioRxiv and medRxiv's `<doi>v2.full.pdf`.
    static BIO: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static PDF: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let doi = if doi.starts_with("10.1101/") {
        re(
            r"(?:v\d+)?(?:\.(?:full\.pdf\+html|full\.pdf|full-text|full|abstract|article-info|article-metrics|supplementary-material|pdf))?$",
            &BIO,
        )
        .replace(&doi, "")
        .into_owned()
    } else {
        re(r"\.pdf$", &PDF).replace(&doi, "").into_owned()
    };
    valid_doi(&doi).then_some(doi)
}

fn valid_doi(doi: &str) -> bool {
    static V: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    re(r"^10\.\d{4,9}/\S+$", &V).is_match(doi)
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && let Some(v) = s
                .get(i + 1..i + 3)
                .and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `https://arxiv.org/pdf/<id>` for any arXiv url (abs, pdf, versioned, its
/// DataCite DOI); `None` for anything else.
pub fn canonical_arxiv_url(url: &str) -> Option<String> {
    arxiv_id(url).map(|id| format!("https://arxiv.org/pdf/{id}"))
}

/// The paper a url names, for de-duplication: its arXiv id, else its DOI.
pub fn paper_key(url: &str) -> Option<String> {
    let ids = ids_from_url(url);
    ids.arxiv
        .map(|a| format!("arxiv:{a}"))
        .or(ids.doi.map(|d| format!("doi:{d}")))
}

fn is_doi_link(url: &str) -> bool {
    url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h == "doi.org" || h == "dx.doi.org"))
        .unwrap_or(false)
}

/// Pooled hits with arXiv urls canonicalised and one hit per paper: the
/// first, at its position, under the first url of the paper that is not a
/// `doi.org` link.
pub fn dedup_paper_hits(hits: Vec<Hit>) -> Vec<Hit> {
    let mut out: Vec<Hit> = Vec::new();
    let mut by_paper: HashMap<String, usize> = HashMap::new();
    for mut h in hits {
        if let Some(c) = canonical_arxiv_url(&h.url) {
            h.url = c;
        }
        let Some(key) = paper_key(&h.url) else {
            if !out.iter().any(|o| o.url == h.url) {
                out.push(h);
            }
            continue;
        };
        match by_paper.get(&key) {
            Some(&i) => {
                if is_doi_link(&out[i].url) && !is_doi_link(&h.url) {
                    out[i].url = h.url;
                }
                if out[i].snippet.is_empty() {
                    out[i].snippet = h.snippet;
                }
                for e in h.engines {
                    if !out[i].engines.contains(&e) {
                        out[i].engines.push(e);
                    }
                }
            }
            None => {
                by_paper.insert(key, out.len());
                out.push(h);
            }
        }
    }
    out
}

/// An ACL Anthology paper's DOI url (`10.18653/v1/<id>`), which OpenAlex
/// looks up for free; older ids have no such DOI and the lookup simply misses.
pub fn acl_doi_url(url: &str) -> Option<String> {
    static ACL: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let u = url::Url::parse(url).ok()?;
    let host = u
        .host_str()?
        .trim_start_matches("www.")
        .to_ascii_lowercase();
    if host != "aclanthology.org" && host != "aclweb.org" {
        return None;
    }
    let c = re(
        r"^/(?:anthology/)?([A-Z]\d{2}-\d{4}|\d{4}\.[a-z0-9-]+\.\d+)(?:\.pdf)?/?$",
        &ACL,
    )
    .captures(u.path())?;
    Some(format!("https://doi.org/10.18653/v1/{}", &c[1]))
}

/// How a search hit on a paper list becomes a candidate work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaperRoute {
    /// A free lookup by the paper id this url carries.
    Id(String),
    /// A billed exact-title search: a scholarly page whose url names no id.
    Title,
}

/// A hit's route to a work: its id (arXiv url canonicalised, ACL ids as their
/// DOI), else the title on a core scholarly host; `None` for any other page,
/// whose text is never extracted on a paper list.
pub fn paper_route(url: &str) -> Option<PaperRoute> {
    if let Some(doi) = acl_doi_url(url) {
        return Some(PaperRoute::Id(doi));
    }
    if ids_from_url(url).any() {
        return Some(PaperRoute::Id(
            canonical_arxiv_url(url).unwrap_or_else(|| url.to_string()),
        ));
    }
    let host = host_of(url);
    ACADEMIC_CORE_DOMAINS
        .iter()
        .any(|d| host == *d || host.ends_with(&format!(".{d}")))
        .then_some(PaperRoute::Title)
}

/// A published version comes out at most a year before its preprint (online
/// first) and within eight years after; anything else is a namesake.
pub fn version_year_plausible(preprint: Option<u32>, published: Option<u64>) -> bool {
    match (preprint, published) {
        (Some(p), Some(y)) => y + 1 >= u64::from(p) && y <= u64::from(p) + 8,
        _ => false,
    }
}

/// Is a publication year outside the request's confirmed bounds? Unknown
/// years and same-year edges are left to Jev's per-work check.
pub fn outside_date_bounds(year: Option<u32>, after: Option<&str>, before: Option<&str>) -> bool {
    let bound = |d: Option<&str>| d.and_then(|d| d.get(..4)?.parse::<u32>().ok());
    let Some(y) = year else { return false };
    bound(after).is_some_and(|a| y < a) || bound(before).is_some_and(|b| y > b)
}

/// The keys one paper is known by: OpenAlex id, DOI, arXiv id.
pub fn work_keys(meta: &PaperMeta) -> Vec<String> {
    let mut keys: Vec<String> = Vec::new();
    keys.extend(meta.openalex_id.clone());
    keys.extend(meta.doi.as_ref().map(|d| format!("doi:{d}")));
    keys.extend(meta.arxiv_id.as_ref().map(|a| format!("arxiv:{a}")));
    keys
}

/// Of two versions of one paper, is `a` the one to keep over `b`? The
/// peer-reviewed version wins, then the more cited one.
pub fn prefer_version(a: &PaperMeta, b: &PaperMeta) -> bool {
    let reviewed = |m: &PaperMeta| {
        m.published
            .unwrap_or(m.kind != PaperKind::Preprint || m.peer_reviewed_version)
    };
    match (reviewed(a), reviewed(b)) {
        (true, false) => true,
        (false, true) => false,
        _ => a.cited_by.unwrap_or(0) >= b.cited_by.unwrap_or(0),
    }
}

/// Is this url a paper by itself: a paper id in it, or a PDF?
pub fn looks_like_paper(url: &str) -> bool {
    ids_from_url(url).any()
        || url::Url::parse(url)
            .map(|u| u.path().to_ascii_lowercase().ends_with(".pdf"))
            .unwrap_or(false)
}

fn host_of(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|u| {
            u.host_str()
                .map(|h| h.trim_start_matches("www.").to_ascii_lowercase())
        })
        .unwrap_or_default()
}

/// Is `url` on a preprint server (subdomains included)?
pub fn on_preprint_server(url: &str) -> bool {
    let host = host_of(url);
    PREPRINT_SERVERS
        .iter()
        .any(|s| host == *s || host.ends_with(&format!(".{s}")))
}

// --------------------------------------------------------------- titles --

/// A page title reduced for exact comparison: `normalize_work_title` after a
/// trailing "| Site" segment is cut.
pub fn normalize_title(title: &str) -> String {
    normalize_work_title(cut_site_segment(&strip_title_markup(title)))
}

/// A record's title reduced for exact comparison: markup and LaTeX commands
/// removed, diacritics folded, lowercase, alphanumerics only. No segment is
/// cut, so "… — a randomized trial" stays distinct from its shorter namesake.
pub fn normalize_work_title(title: &str) -> String {
    crate::scout::fold_ascii_lower(&strip_title_markup(title))
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect()
}

/// Markup, LaTeX commands and a leading `RETRACTED:`/`WITHDRAWN:`/`[id]` removed.
fn strip_title_markup(title: &str) -> String {
    static TAG: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static TEX: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static LEAD: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let t = re(r"<[^>]*>", &TAG).replace_all(title, " ");
    let t = re(r"\\[A-Za-z]+", &TEX).replace_all(&t, " ");
    re(
        r"(?i)^\s*(?:(?:retracted|withdrawn)\s*:\s*|\[[^\]]*\]\s*)+",
        &LEAD,
    )
    .replace(&t, "")
    .trim()
    .to_string()
}

/// Does a page title name this work: equal whole, or once a site segment is cut?
pub fn page_title_names(page_title: &str, work_title: &str) -> bool {
    let work = normalize_work_title(work_title);
    !work.is_empty()
        && (work == normalize_work_title(page_title) || work == normalize_title(page_title))
}

/// The title without a trailing "| Site" segment, cut as `title_key` cuts it.
fn cut_site_segment(t: &str) -> &str {
    let separators = [" - ", " – ", " — ", " | ", "|", " · "];
    let mut cut: Option<usize> = None;
    for sep in separators {
        if let Some(i) = t.rfind(sep) {
            let head = t[..i].trim();
            let tail = t[i + sep.len()..].trim();
            if !head.is_empty()
                && !tail.is_empty()
                && tail.split_whitespace().count() <= 5
                && cut.is_none_or(|c| i > c)
            {
                cut = Some(i);
            }
        }
    }
    match cut {
        Some(i) => &t[..i],
        None => t,
    }
}

/// A page title that is only a file name (a PDF's), which names no paper.
pub fn is_file_name_title(title: &str) -> bool {
    let t = title.trim().to_ascii_lowercase();
    t.is_empty() || (!t.contains(' ') && t.contains('.')) || t.ends_with(".pdf")
}

/// The work whose normalised title equals `title`'s; several equal ones are
/// settled by a published location, and a remaining tie matches nothing.
pub fn match_title<'a>(title: &str, works: &'a [Work]) -> Option<&'a Work> {
    let whole = normalize_work_title(title);
    if normalize_title(title).is_empty() {
        return None;
    }
    fn titled<'w>(w: &&'w Work) -> &'w str {
        w.title.as_deref().unwrap_or_default()
    }
    // Equal whole titles first; the site-segment cut only when none is.
    let mut equal: Vec<&Work> = works
        .iter()
        .filter(|w| normalize_work_title(titled(w)) == whole)
        .collect();
    if equal.is_empty() {
        equal = works
            .iter()
            .filter(|w| page_title_names(title, titled(w)))
            .collect();
    }
    match equal.len() {
        0 => None,
        1 => Some(equal[0]),
        _ => {
            let published: Vec<&Work> = equal.into_iter().filter(|w| w.is_published()).collect();
            (published.len() == 1).then(|| published[0])
        }
    }
}

/// A title's main part, normalised: the text before a subtitle (":", " - ",
/// " – ", " — "), so "Pinocchio: Nearly Practical…" and its namesake with a
/// variant subtitle compare equal.
pub fn main_title(title: &str) -> String {
    let t = strip_title_markup(title);
    let cut = [":", " - ", " – ", " — "]
        .iter()
        .filter_map(|sep| t.find(sep))
        .min()
        .unwrap_or(t.len());
    let head = normalize_work_title(&t[..cut]);
    if head.is_empty() {
        normalize_work_title(&t)
    } else {
        head
    }
}

/// Does one of a work's first three authors carry `surname`? Names with no
/// Latin letters (a Cyrillic display name) cannot be compared and pass.
fn has_author(w: &Work, surname: &str) -> bool {
    let want = normalize_work_title(surname);
    if want.is_empty() {
        return true;
    }
    let names: Vec<String> = w
        .authorships
        .iter()
        .flatten()
        .take(3)
        .filter_map(|a| a.author.as_ref()?.display_name.clone())
        .collect();
    let latin = |n: &String| {
        crate::scout::fold_ascii_lower(n)
            .chars()
            .any(|c| c.is_ascii_lowercase())
    };
    if names.is_empty() || !names.iter().any(latin) {
        return true;
    }
    names.iter().any(|n| {
        normalize_work_title(n).ends_with(&want)
            || n.split_whitespace()
                .any(|t| normalize_work_title(t) == want)
    })
}

/// Is `w` the paper a planner named, by code alone: a year within two, and the
/// whole title equal, or the main title equal with the named surname among the
/// first authors (a one-word main title with no author must match whole).
pub fn named_match(title: &str, year: Option<u32>, author: Option<&str>, w: &Work) -> bool {
    let found = w.title.as_deref().unwrap_or_default();
    let main = main_title(title);
    // A named title may also lack the found one's leading name: "Transparent
    // Succinct Arguments for R1CS" is "Aurora: Transparent …" (L1, round 3).
    let after_name = found
        .split_once(':')
        .map(|(_, rest)| normalize_work_title(rest))
        .unwrap_or_default();
    let by_tail = !after_name.is_empty() && after_name == normalize_work_title(title);
    if main.is_empty() || (main != main_title(found) && !by_tail) {
        return false;
    }
    let found_year = w
        .publication_year
        .as_ref()
        .and_then(Value::as_u64)
        .map(|y| y as u32);
    if let Some(y) = year
        && !found_year.is_some_and(|f| y.abs_diff(f) <= 2)
    {
        return false;
    }
    let author = author.map(str::trim).filter(|a| !a.is_empty());
    let one_word = !strip_title_markup(title)
        .split([':', '-', '–', '—'])
        .next()
        .unwrap_or_default()
        .trim()
        .contains(char::is_whitespace);
    // A whole-title match needs no author: the planner swapped L5's authors
    // between real titles (Callaway on Goodman-Bacon's paper, fix round 4).
    if normalize_work_title(title) == normalize_work_title(found) {
        return true;
    }
    match author {
        Some(a) => has_author(w, a),
        None => !one_word,
    }
}

/// Content words of a title: folded, three letters or more.
fn title_words(title: &str) -> HashSet<String> {
    crate::scout::fold_ascii_lower(&strip_title_markup(title))
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() >= 3)
        .map(str::to_string)
        .collect()
}

/// A planner-named paper whose title the planner misremembered: its first
/// author, a year within one, and most words shared both ways. L3x named
/// López-Medina's JAMA trial "…With Mild to Moderate COVID-19…" (round 4).
pub fn loose_named_match(title: &str, year: Option<u32>, author: &str, w: &Work) -> bool {
    if author.trim().is_empty() || !has_author(w, author) {
        return false;
    }
    let found_year = w.publication_year.as_ref().and_then(Value::as_u64);
    if let Some(y) = year
        && !found_year.is_some_and(|f| u64::from(y).abs_diff(f) <= 1)
    {
        return false;
    }
    let want = title_words(title);
    let got = title_words(w.title.as_deref().unwrap_or_default());
    if want.is_empty() || got.is_empty() {
        return false;
    }
    let shared = want.intersection(&got).count();
    shared * 10 >= want.len() * 7 && shared * 10 >= got.len() * 7
}

/// A named-paper lookup: found, answered without it, or not answered (budget,
/// breaker or a failed call), which a later round may retry.
#[derive(Debug)]
pub enum Named {
    Found(Box<PaperMeta>),
    Missing,
    Unasked,
}

/// The named paper among `works`: a whole-title match first, then a published
/// version, then the most cited (OpenAlex keeps duplicates of famous papers).
pub fn pick_named<'a>(
    title: &str,
    year: Option<u32>,
    author: Option<&str>,
    works: &'a [Work],
) -> Option<&'a Work> {
    let whole = normalize_work_title(title);
    let cites = |w: &Work| {
        w.cited_by_count
            .as_ref()
            .and_then(Value::as_u64)
            .unwrap_or(0)
    };
    works
        .iter()
        .filter(|w| named_match(title, year, author, w))
        .max_by_key(|w| {
            (
                normalize_work_title(w.title.as_deref().unwrap_or_default()) == whole,
                w.list_status().0 == Some(true),
                cites(w),
            )
        })
}

// ---------------------------------------------------------------- works --

/// An OpenAlex work, as much of it as academic mode reads.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Work {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub doi: Option<String>,
    #[serde(default)]
    pub ids: Option<WorkIds>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub publication_year: Option<Value>,
    #[serde(default, rename = "type")]
    pub kind: Option<String>,
    #[serde(default)]
    pub cited_by_count: Option<Value>,
    #[serde(default)]
    pub is_retracted: Option<bool>,
    #[serde(default)]
    pub authorships: Option<Vec<Authorship>>,
    #[serde(default)]
    pub primary_location: Option<Location>,
    #[serde(default)]
    pub best_oa_location: Option<Location>,
    #[serde(default)]
    pub locations: Option<Vec<Location>>,
    #[serde(default)]
    pub abstract_inverted_index: Option<BTreeMap<String, Vec<usize>>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct WorkIds {
    #[serde(default)]
    pub pmid: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Authorship {
    #[serde(default)]
    pub author: Option<Author>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Author {
    #[serde(default)]
    pub display_name: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Location {
    #[serde(default)]
    pub landing_page_url: Option<String>,
    #[serde(default)]
    pub pdf_url: Option<String>,
    #[serde(default)]
    pub is_published: Option<bool>,
    #[serde(default)]
    pub source: Option<SourceRef>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct SourceRef {
    #[serde(default)]
    pub display_name: Option<String>,
    /// `journal`, `conference`, `repository`, `book series`, `ebook platform`.
    #[serde(default, rename = "type")]
    pub kind: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct WorkList {
    #[serde(default)]
    meta: Option<ListMeta>,
    #[serde(default)]
    results: Option<Vec<Work>>,
}

#[derive(Debug, Default, Deserialize)]
struct ListMeta {
    #[serde(default)]
    count: Option<u64>,
}

impl Work {
    fn all_locations(&self) -> impl Iterator<Item = &Location> {
        self.primary_location
            .iter()
            .chain(self.best_oa_location.iter())
            .chain(self.locations.iter().flatten())
    }

    /// Some location holds the published version; a repository's copy never
    /// does (a university portal made GWTC-5.0 "published", round 3).
    pub fn is_published(&self) -> bool {
        self.all_locations().any(|l| {
            l.is_published == Some(true)
                && l.source.as_ref().and_then(|s| s.kind.as_deref()) != Some("repository")
        })
    }

    /// The journal or proceedings location that publishes the work: one marked
    /// published, else one at the venue's own DOI (OpenAlex marks a merged
    /// working paper's journal article `acceptedVersion`, unpublished).
    fn venue_location(&self) -> Option<&Location> {
        let at_venue = |l: &&Location| {
            l.source
                .as_ref()
                .and_then(|s| s.kind.as_deref())
                .is_some_and(|t| VENUE_SOURCE_TYPES.contains(&t))
        };
        self.all_locations()
            .filter(at_venue)
            .find(|l| l.is_published == Some(true))
            .or_else(|| {
                self.all_locations().filter(at_venue).find(|l| {
                    l.landing_page_url
                        .as_deref()
                        .is_some_and(is_publisher_doi_link)
                })
            })
    }

    /// The distinct journal and proceedings names of the work's locations.
    pub fn venue_names(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for s in self.all_locations().filter_map(|l| l.source.as_ref()) {
            if !s
                .kind
                .as_deref()
                .is_some_and(|t| VENUE_SOURCE_TYPES.contains(&t))
            {
                continue;
            }
            let Some(n) = s.display_name.as_deref().map(|v| clean_meta_text(v, 150)) else {
                continue;
            };
            if !n.is_empty() && !out.iter().any(|o| o.eq_ignore_ascii_case(&n)) {
                out.push(n);
            }
        }
        out
    }

    /// Where a list row links when a venue publishes the work under its own DOI.
    pub fn venue_link(&self) -> Option<String> {
        self.venue_location()?
            .landing_page_url
            .clone()
            .filter(|u| is_publisher_doi_link(u))
    }

    /// A paper list's publication status and venue: published only at a
    /// journal or proceedings location, or at the work's own publisher DOI,
    /// never by a repository copy (round 2 read GWTC-5.0 as published in a
    /// university portal, NBER papers as no preprint).
    pub fn list_status(&self) -> (Option<bool>, Option<String>) {
        let at_venue = |l: &&Location| {
            l.source
                .as_ref()
                .and_then(|s| s.kind.as_deref())
                .is_some_and(|t| VENUE_SOURCE_TYPES.contains(&t))
        };
        let name = |l: &Location| {
            l.source
                .as_ref()
                .and_then(|s| s.display_name.as_deref())
                .map(|v| clean_meta_text(v, 150))
                .filter(|v| !v.is_empty())
        };
        if let Some(l) = self.venue_location() {
            return (Some(true), name(l));
        }
        let kind = self.kind.as_deref().unwrap_or_default();
        // A proceedings paper whose only published location is its own DOI,
        // with no source on record (PoS, round 3): published, venue unknown.
        let own_doi_published = self.all_locations().any(|l| {
            l.is_published == Some(true)
                && l.source.is_none()
                && l.landing_page_url
                    .as_deref()
                    .is_some_and(is_publisher_doi_link)
        });
        if own_doi_published && !UNPUBLISHED_TYPES.contains(&kind) {
            return (Some(true), None);
        }
        let venue = self.all_locations().find(at_venue);
        let server = self
            .all_locations()
            .find(|l| {
                l.landing_page_url
                    .as_deref()
                    .is_some_and(on_preprint_server)
            })
            .and_then(name);
        let sourced: Vec<&Location> = self
            .all_locations()
            .filter(|l| l.source.as_ref().is_some_and(|s| s.kind.is_some()))
            .collect();
        let only_copies = !sourced.is_empty()
            && sourced
                .iter()
                .all(|l| l.source.as_ref().and_then(|s| s.kind.as_deref()) == Some("repository"));
        // Repository copies of a work typed article say nothing either way:
        // an ApJ paper known only by its MPG.PuRe copy is no preprint (round 3).
        let unpublished = UNPUBLISHED_TYPES.contains(&kind)
            || (only_copies && !matches!(kind, "article" | "conference-paper" | "book-chapter"));
        // A working paper's series (NBER) names where it appeared; another
        // repository is only a copy.
        let fallback = || {
            self.primary_location
                .as_ref()
                .filter(|_| !unpublished || kind == "report")
                .and_then(name)
        };
        // An unpublished work's journal location is a pointer, not its venue.
        let venue_name = if unpublished {
            server.or_else(fallback)
        } else {
            venue.and_then(name).or(server).or_else(fallback)
        };
        (unpublished.then_some(false), venue_name)
    }

    /// The bare `W…` id.
    pub fn openalex_id(&self) -> Option<String> {
        let id = self.id.as_deref()?.rsplit('/').next()?.to_string();
        static W: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
        re(r"^W\d+$", &W).is_match(&id).then_some(id)
    }

    /// The abstract, rebuilt from OpenAlex's inverted index.
    pub fn abstract_text(&self) -> String {
        let Some(idx) = &self.abstract_inverted_index else {
            return String::new();
        };
        let mut slots: Vec<(usize, &str)> = idx
            .iter()
            .flat_map(|(w, ps)| ps.iter().map(move |p| (*p, w.as_str())))
            .collect();
        slots.sort_by_key(|(p, _)| *p);
        slots
            .into_iter()
            .map(|(_, w)| w)
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// The url a reader of this work is sent to: the open-access PDF, its
    /// landing page, the primary landing page, else the DOI link.
    pub fn link(&self) -> Option<String> {
        let oa = self.best_oa_location.as_ref();
        oa.and_then(|l| l.pdf_url.clone())
            .or_else(|| oa.and_then(|l| l.landing_page_url.clone()))
            .or_else(|| {
                self.primary_location
                    .as_ref()
                    .and_then(|l| l.landing_page_url.clone())
            })
            .or_else(|| self.doi.clone())
            .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
    }
}

/// Third-party text made safe to show: markup and control characters removed,
/// whitespace collapsed, cut to `max` characters.
pub fn clean_meta_text(s: &str, max: usize) -> String {
    static TAG: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let t = re(r"<[^>]*>", &TAG).replace_all(s, " ");
    let t: String = t
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    t.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(max)
        .collect()
}

/// OpenAlex `type` to the kinds academic mode labels by.
pub fn kind_of(openalex_type: &str) -> PaperKind {
    match openalex_type {
        "article" | "review" | "letter" | "journal-article" => PaperKind::Journal,
        "conference-paper" | "proceedings-article" => PaperKind::Conference,
        "preprint" | "posted-content" => PaperKind::Preprint,
        "book" | "book-chapter" | "monograph" => PaperKind::Book,
        _ => PaperKind::Other,
    }
}

/// A work's metadata, cut and validated; ids and numbers that do not parse
/// are dropped. Retraction is left to `retraction_status`.
pub fn work_meta(w: &Work) -> PaperMeta {
    let (published, list_venue) = w.list_status();
    let names: Vec<String> = w
        .authorships
        .iter()
        .flatten()
        .filter_map(|a| a.author.as_ref()?.display_name.as_deref())
        .map(|n| clean_meta_text(n, 80))
        .filter(|n| !n.is_empty())
        .collect();
    let doi = w
        .doi
        .as_deref()
        .map(|d| {
            d.trim_start_matches("https://doi.org/")
                .trim_start_matches("http://doi.org/")
                .to_ascii_lowercase()
        })
        .filter(|d| valid_doi(d));
    let arxiv = doi
        .as_deref()
        .and_then(|d| d.strip_prefix("10.48550/arxiv."))
        .filter(|id| arxiv_id_re().is_match(id))
        .map(str::to_string)
        .or_else(|| {
            w.all_locations()
                .filter_map(|l| l.landing_page_url.as_deref())
                .find_map(arxiv_id)
        });
    let pmid = w
        .ids
        .as_ref()
        .and_then(|i| i.pmid.as_deref())
        .and_then(|p| p.trim_end_matches('/').rsplit('/').next())
        .filter(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
        .map(str::to_string);
    let venue = w
        .primary_location
        .as_ref()
        .and_then(|l| l.source.as_ref()?.display_name.as_deref())
        .map(|v| clean_meta_text(v, 150))
        .filter(|v| !v.is_empty());
    PaperMeta {
        title: clean_meta_text(w.title.as_deref().unwrap_or_default(), 300),
        more_authors: names.len() > 3,
        authors: names.into_iter().take(3).collect(),
        year: w
            .publication_year
            .as_ref()
            .and_then(Value::as_u64)
            .filter(|y| (1000..=2100).contains(y))
            .map(|y| y as u32),
        venue,
        doi,
        arxiv_id: arxiv,
        pmid,
        openalex_id: w.openalex_id(),
        cited_by: w.cited_by_count.as_ref().and_then(Value::as_u64),
        kind: kind_of(w.kind.as_deref().unwrap_or_default()),
        peer_reviewed_version: w.is_published(),
        retraction: None,
        label: String::new(),
        abstract_text: clean_meta_text(&w.abstract_text(), 6_000),
        published,
        list_venue,
        work_type: w.kind.clone().unwrap_or_default(),
        landing_url: w.link(),
        list_link: w.venue_link(),
        venues: w.venue_names(),
        unregistered: false,
    }
}

/// A discovery work as a search hit; `None` when it has no url to read.
pub fn work_hit(meta: &PaperMeta, w: &Work) -> Option<Hit> {
    let url = w.link()?;
    let mut lead: Vec<String> = Vec::new();
    if let Some(y) = meta.year {
        lead.push(y.to_string());
    }
    if let Some(v) = &meta.venue {
        lead.push(v.clone());
    }
    lead.push(meta.abstract_text.clone());
    let snippet: String = lead
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
    let snippet = if snippet.chars().count() > HIT_SNIPPET_CHARS {
        let mut cut: String = snippet.chars().take(HIT_SNIPPET_CHARS).collect();
        cut.push('…');
        cut
    } else {
        snippet
    };
    Some(Hit {
        title: meta.title.clone(),
        url,
        snippet,
        engines: vec!["openalex".into()],
        excerpt: String::new(),
    })
}

/// The authors as a record shows them: three names, then "et al.".
pub fn authors_line(meta: &PaperMeta) -> String {
    let mut s = meta.authors.join(", ");
    if meta.more_authors {
        s.push_str(" et al.");
    }
    s
}

// ------------------------------------------------------ labels, retraction --

/// Retracted when either source says so, clear when one answered and none
/// did, unknown when neither answered; `None` for a source that is no paper.
pub fn retraction_status(
    is_paper: bool,
    openalex: Option<bool>,
    crossref: Option<bool>,
) -> Option<Retraction> {
    if !is_paper {
        return None;
    }
    Some(match (openalex, crossref) {
        (Some(true), _) | (_, Some(true)) => Retraction::Retracted,
        (Some(false), _) | (_, Some(false)) => Retraction::Clear,
        (None, None) => Retraction::Unknown,
    })
}

/// Crossref's `/works/<doi>` body: does `updated-by` hold a retraction? A
/// correction is not one. `None` when the body is not a Crossref work.
pub fn crossref_retracted(body: &Value) -> Option<bool> {
    let msg = body.get("message").unwrap_or(body);
    msg.get("DOI").or_else(|| msg.get("title"))?;
    Some(
        msg.get("updated-by")
            .and_then(Value::as_array)
            .is_some_and(|ups| {
                ups.iter()
                    .any(|u| u.get("type").and_then(Value::as_str) == Some("retraction"))
            }),
    )
}

/// The DOI in an NCBI response: the PMC ID converter's `records[].doi`, or a
/// PubMed summary's `articleids` entry of type `doi`. `None` when absent.
pub fn ncbi_doi(body: &Value) -> Option<String> {
    let from_records = body
        .get("records")
        .and_then(Value::as_array)
        .and_then(|r| r.iter().find_map(|x| x.get("doi").and_then(Value::as_str)));
    let from_summary = || {
        let result = body.get("result")?;
        result
            .get("uids")?
            .as_array()?
            .iter()
            .filter_map(Value::as_str)
            .filter_map(|uid| result.get(uid)?.get("articleids")?.as_array())
            .flatten()
            .find(|a| a.get("idtype").and_then(Value::as_str) == Some("doi"))
            .and_then(|a| a.get("value").and_then(Value::as_str))
    };
    doi_in(from_records.or_else(from_summary)?)
}

/// The label a source carries, from its metadata and where it was read.
/// The domain alone never says "not peer-reviewed".
pub fn source_label(meta: Option<&PaperMeta>, url: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    let resolved = meta.filter(|m| !m.title.is_empty());
    match meta.and_then(|m| m.retraction) {
        Some(Retraction::Retracted) => parts.push("retracted".into()),
        Some(Retraction::Unknown) => parts.push("retraction status unknown".into()),
        _ => {}
    }
    match resolved {
        Some(m) if m.kind == PaperKind::Preprint && !m.peer_reviewed_version => {
            parts.push("preprint".into())
        }
        Some(m) if on_preprint_server(url) && m.peer_reviewed_version => {
            let venue = m.list_venue.as_ref().or(m.venue.as_ref());
            parts.push(match (venue, m.year) {
                (Some(v), Some(y)) => format!("preprint copy of a paper published in {v} ({y})"),
                (Some(v), None) => format!("preprint copy of a paper published in {v}"),
                _ => "preprint copy of a published paper".into(),
            })
        }
        // On a preprint server with no published version on record, whatever
        // the record's type says: never "published in".
        _ if on_preprint_server(url) => {
            parts.push("preprint server copy; publication status unknown".into())
        }
        _ => {}
    }
    parts.join("; ")
}

/// Crossref can only add a retraction OpenAlex did not report.
fn crossref_needed(openalex: Option<bool>) -> bool {
    openalex != Some(true)
}

/// A paper for retraction purposes: an OpenAlex work, or a retraction flag,
/// counts even without a DOI, arXiv id or PMID.
fn counts_as_paper(url: &str, meta: &PaperMeta, openalex: Option<bool>) -> bool {
    openalex == Some(true) || meta.openalex_id.is_some() || is_paper_source(url, Some(meta))
}

/// Is this a paper for retraction purposes: an id in its url or its work?
pub fn is_paper_source(url: &str, meta: Option<&PaperMeta>) -> bool {
    ids_from_url(url).any()
        || meta.is_some_and(|m| m.doi.is_some() || m.arxiv_id.is_some() || m.pmid.is_some())
}

/// An arXiv API entry as metadata: the fallback when OpenAlex has no work.
pub fn parse_arxiv_atom(xml: &str) -> Option<PaperMeta> {
    let entry = between(xml, "<entry>", "</entry>")?;
    // The API reports an error as an entry titled "Error" with no paper id.
    let id = between(entry, "<id>", "</id>").and_then(arxiv_id)?;
    let title = clean_meta_text(&decode_xml(between(entry, "<title>", "</title>")?), 300);
    let year = between(entry, "<published>", "</published>")
        .and_then(|d| d.get(..4)?.parse::<u32>().ok())
        .filter(|y| (1990..=2100).contains(y));
    let mut names: Vec<String> = Vec::new();
    let mut rest = entry;
    while let Some(i) = rest.find("<name>") {
        let after = &rest[i + 6..];
        let Some(j) = after.find("</name>") else {
            break;
        };
        names.push(clean_meta_text(&decode_xml(&after[..j]), 80));
        rest = &after[j..];
    }
    let journal = between(entry, "<arxiv:journal_ref>", "</arxiv:journal_ref>")
        .map(|j| clean_meta_text(&decode_xml(j), 150));
    let doi = between(entry, "<arxiv:doi>", "</arxiv:doi>")
        .map(|d| d.trim().to_ascii_lowercase())
        .filter(|d| valid_doi(d));
    let summary = between(entry, "<summary>", "</summary>")
        .map(|s| clean_meta_text(&decode_xml(s), 6_000))
        .unwrap_or_default();
    Some(PaperMeta {
        title,
        more_authors: names.len() > 3,
        authors: names.into_iter().take(3).collect(),
        year,
        peer_reviewed_version: journal.is_some() || doi.is_some(),
        published: Some(journal.is_some()),
        list_venue: journal.clone().or_else(|| Some("arXiv".into())),
        venue: journal,
        doi,
        arxiv_id: Some(id),
        kind: PaperKind::Preprint,
        abstract_text: summary,
        ..Default::default()
    })
}

fn between<'a>(s: &'a str, open: &str, close: &str) -> Option<&'a str> {
    let i = s.find(open)? + open.len();
    let j = s[i..].find(close)? + i;
    Some(&s[i..j])
}

fn decode_xml(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

// --------------------------------------------------------- scholarly plan --

/// A planner domain as a bare lowercase hostname: scheme, credentials, port,
/// path and wildcard stripped; IP literals, single labels and over-long names
/// dropped. No path prefix ever reaches the source policy.
pub fn normalize_domain(raw: &str) -> Option<String> {
    let mut s = raw.trim().to_ascii_lowercase();
    if let Some(i) = s.find("://") {
        s = s[i + 3..].to_string();
    }
    if let Some(i) = s.find(['/', '?', '#']) {
        s.truncate(i);
    }
    if let Some(i) = s.rfind('@') {
        s = s[i + 1..].to_string();
    }
    if let Some(i) = s.find(':') {
        s.truncate(i);
    }
    let s = s
        .trim_start_matches("*.")
        .trim_start_matches("www.")
        .trim_matches('.')
        .to_string();
    let ok = !s.is_empty()
        && s.len() <= 253
        && s.contains('.')
        && s.parse::<std::net::Ipv4Addr>().is_err()
        && s.split('.').all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
                && !l.starts_with('-')
                && !l.ends_with('-')
        })
        && !s
            .rsplit('.')
            .next()
            .unwrap_or("")
            .chars()
            .all(|c| c.is_ascii_digit());
    ok.then_some(s)
}

/// The planner's domains, normalised, de-duplicated, without core ones, at
/// most `ACADEMIC_MAX_DOMAINS`: the ones Jev is asked to admit.
pub fn planner_domains(raw: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for d in raw.iter().filter_map(|r| normalize_domain(r)) {
        if !ACADEMIC_CORE_DOMAINS.contains(&d.as_str()) && !out.contains(&d) {
            out.push(d);
        }
        if out.len() == ACADEMIC_MAX_DOMAINS {
            break;
        }
    }
    out
}

/// The include list: the core list always, then the admitted planner domains.
pub fn policy_domains(admitted: &[String]) -> Vec<String> {
    let mut out: Vec<String> = ACADEMIC_CORE_DOMAINS
        .iter()
        .map(|d| d.to_string())
        .collect();
    for d in admitted {
        if !out.contains(d) {
            out.push(d.clone());
        }
    }
    out
}

/// The planner's `after_date` as `YYYY-MM-DD` (a bare year is its first day),
/// or `None` when it does not parse, is before 1600, or is after `today`.
pub fn normalize_after_date(raw: &str, today: &str) -> Option<String> {
    let parts: Vec<&str> = raw.trim().split('-').collect();
    let num = |s: &str, len: usize| -> Option<u32> {
        (s.len() == len && s.chars().all(|c| c.is_ascii_digit()))
            .then(|| s.parse().ok())
            .flatten()
    };
    let (y, m, d) = match parts.as_slice() {
        [y] => (num(y, 4)?, 1, 1),
        [y, m] => (num(y, 4)?, num(m, 2)?, 1),
        [y, m, d] => (num(y, 4)?, num(m, 2)?, num(d, 2)?),
        _ => return None,
    };
    let leap = y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    let days = match m {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    // A date Parallel refuses costs a degrade step.
    if y < 1600 || !(1..=12).contains(&m) || !(1..=days).contains(&d) {
        return None;
    }
    let date = format!("{y:04}-{m:02}-{d:02}");
    (date.as_str() <= today).then_some(date)
}

/// The planner's `before_date` (a list's last allowed publication day) as
/// `YYYY-MM-DD`; a bare year is its last day.
pub fn normalize_before_date(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.len() == 4 && raw.chars().all(|c| c.is_ascii_digit()) {
        return normalize_after_date(&format!("{raw}-12-31"), "9999-12-31");
    }
    normalize_after_date(raw, "9999-12-31")
}

/// OpenAlex work types a paper list may be filtered to, as the API names them.
pub const LIST_WORK_TYPES: &[&str] = &[
    "article",
    "review",
    "preprint",
    "conference-paper",
    "book-chapter",
];

/// The planner's publication types that OpenAlex filters by, deduplicated.
pub fn list_work_types(raw: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for t in raw {
        let t = t.trim().to_ascii_lowercase().replace([' ', '_'], "-");
        let t = if t == "proceedings-article" {
            "conference-paper".to_string()
        } else {
            t
        };
        if LIST_WORK_TYPES.contains(&t.as_str()) && !out.contains(&t) {
            out.push(t);
        }
    }
    out
}

/// At or above this, Jev confirms the planner's `after_date`.
pub const AFTER_DATE_FLOOR: f64 = 0.7;

/// The date sent: only a Jev-confirmed one, since a wrong date silently hides
/// valid papers. A failed ask (`None`) sends none.
pub fn confirmed_after_date(date: Option<String>, confirmed: Option<f64>) -> Option<String> {
    date.filter(|_| confirmed.is_some_and(|p| p >= AFTER_DATE_FLOOR))
}

// --------------------------------------------------------------- venues --

/// Sources read per venue name: the venue itself is near the top, and every
/// hit costs a Jev question.
const SOURCE_HITS: usize = 3;

/// An OpenAlex source a venue name matched, for Jev to confirm.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceHit {
    /// The bare `S…` id.
    pub id: String,
    pub name: String,
    /// Other names OpenAlex records ("Advances in neural information
    /// processing systems" for NeurIPS), at most three.
    pub aliases: Vec<String>,
}

impl SourceHit {
    /// The source as Jev reads it: its name, then its other names.
    pub fn describe(&self) -> String {
        if self.aliases.is_empty() {
            self.name.clone()
        } else {
            format!("{} (also: {})", self.name, self.aliases.join("; "))
        }
    }
}

/// The sources of a `/sources` response; ids that do not parse are dropped.
fn parse_source_hits(body: &Value) -> Vec<SourceHit> {
    static S: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let text = |v: Option<&Value>| v.and_then(Value::as_str).map(|t| clean_meta_text(t, 150));
    body.get("results")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|r| {
            let id = text(r.get("id"))?.rsplit('/').next()?.to_string();
            if !re(r"^S\d+$", &S).is_match(&id) {
                return None;
            }
            let name = text(r.get("display_name")).filter(|n| !n.is_empty())?;
            let mut aliases: Vec<String> = Vec::new();
            let alts = r.get("alternate_titles").and_then(Value::as_array);
            for a in std::iter::once(r.get("abbreviated_title"))
                .chain(alts.into_iter().flatten().map(Some))
                .filter_map(text)
            {
                if !a.is_empty()
                    && !a.eq_ignore_ascii_case(&name)
                    && !aliases.iter().any(|o| o.eq_ignore_ascii_case(&a))
                {
                    aliases.push(a);
                }
            }
            aliases.truncate(3);
            Some(SourceHit { id, name, aliases })
        })
        .collect()
}

/// At or above this, Jev confirms a venue limit or one source as a venue the
/// request names.
pub const VENUE_FLOOR: f64 = 0.7;

/// The OpenAlex filter for a venue limit: only sources Jev confirmed, and only
/// when it also confirmed the request limits papers to venues. A wrong source
/// silently hides valid papers, so a failed ask (`None`) sends no filter.
pub fn venue_filter(
    sources: &[SourceHit],
    limit: Option<f64>,
    verdicts: &[Option<f64>],
) -> Option<String> {
    if !limit.is_some_and(|p| p >= VENUE_FLOOR) {
        return None;
    }
    let mut ids: Vec<&str> = Vec::new();
    for (s, v) in sources.iter().zip(verdicts) {
        if v.is_some_and(|p| p >= VENUE_FLOOR) && !ids.contains(&s.id.as_str()) {
            ids.push(&s.id);
        }
    }
    (!ids.is_empty()).then(|| format!("locations.source.id:{}", ids.join("|")))
}

// ------------------------------------------------------------ term check --

/// The text between the request's own quotation marks; `None` without one.
pub fn quoted_phrase(request: &str) -> Option<String> {
    for (open, close) in [('"', '"'), ('“', '”'), ('«', '»')] {
        if let Some(i) = request.find(open) {
            let rest = &request[i + open.len_utf8()..];
            if let Some(j) = rest.find(close) {
                let p = rest[..j].split_whitespace().collect::<Vec<_>>().join(" ");
                if !p.is_empty() {
                    return Some(p);
                }
            }
        }
    }
    None
}

/// Does `text` contain `phrase`, case- and whitespace-insensitively?
pub fn contains_phrase(text: &str, phrase: &str) -> bool {
    let fold = |s: &str| {
        s.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase()
    };
    let p = fold(phrase);
    !p.is_empty() && fold(text).contains(&p)
}

/// The term check as one evidence passage's text.
pub fn term_check_text(
    phrase: &str,
    works: u64,
    titles: &[String],
    pages_with: usize,
    pages_read: usize,
) -> String {
    let mut s = format!(
        "The exact phrase \"{phrase}\" appears in {works} works indexed by OpenAlex (title, \
         abstract or full text) and in {pages_with} of {pages_read} pages read."
    );
    if !titles.is_empty() {
        s.push_str(" Top matches: ");
        s.push_str(
            &titles
                .iter()
                .map(|t| format!("\"{t}\""))
                .collect::<Vec<_>>()
                .join("; "),
        );
        s.push('.');
    }
    s
}

// ---------------------------------------------------------------- budget --

/// The run's OpenAlex search budget and two 429 breakers: searches are billed
/// and id lookups free, so one never stops the other (round 1, 2026-12-12:
/// the IP's search budget was spent while `/works/doi:` lookups answered).
#[derive(Debug, Default)]
pub struct OpenAlexBudget {
    cap: AtomicUsize,
    used: AtomicUsize,
    micro_usd: AtomicU64,
    search_throttled: AtomicBool,
    lookup_throttled: AtomicBool,
    reserved: AtomicBool,
    /// 429s answered to this run (any scholarly service) and the waits they cost.
    throttles: AtomicUsize,
    backoff_ms: AtomicU64,
    /// Crossref's and NCBI's breakers and their failed calls in a row.
    crossref_off: AtomicBool,
    ncbi_off: AtomicBool,
    crossref_fails: AtomicUsize,
    ncbi_fails: AtomicUsize,
}

impl OpenAlexBudget {
    pub fn set_cap(&self, cap: usize) {
        self.cap.store(cap, Ordering::Relaxed);
    }

    /// Hold the last search back (the term check, which runs after the
    /// rounds), or release it.
    pub fn reserve_one(&self, on: bool) {
        self.reserved.store(on, Ordering::Relaxed);
    }

    fn spendable(&self) -> usize {
        self.cap
            .load(Ordering::Relaxed)
            .saturating_sub(usize::from(self.reserved.load(Ordering::Relaxed)))
    }

    /// Take one billed search, or refuse: cap spent or search breaker open.
    pub fn try_spend(&self) -> bool {
        if self.search_throttled() {
            return false;
        }
        let cap = self.spendable();
        let mut used = self.used.load(Ordering::Relaxed);
        while used < cap {
            match self.used.compare_exchange_weak(
                used,
                used + 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return true,
                Err(now) => used = now,
            }
        }
        false
    }

    /// Would `try_spend` grant a search now? Reads only, spends nothing.
    pub fn can_search(&self) -> bool {
        !self.search_throttled() && self.used.load(Ordering::Relaxed) < self.spendable()
    }

    pub fn record_cost(&self, usd: Option<f64>) {
        let usd = usd
            .filter(|u| u.is_finite() && *u >= 0.0)
            .unwrap_or(DEFAULT_SEARCH_USD);
        self.micro_usd
            .fetch_add((usd * 1e6).round() as u64, Ordering::Relaxed);
    }

    /// A 429 on a search: no further search this run; lookups go on.
    pub fn trip_search(&self) {
        if !self.search_throttled.swap(true, Ordering::Relaxed) {
            tracing::warn!("OpenAlex searches throttled this run; continuing without them");
        }
    }

    /// A 429 on a lookup by id: no further lookup this run.
    pub fn trip_lookup(&self) {
        if !self.lookup_throttled.swap(true, Ordering::Relaxed) {
            tracing::warn!("OpenAlex lookups throttled this run; continuing without them");
        }
    }

    pub fn search_throttled(&self) -> bool {
        self.search_throttled.load(Ordering::Relaxed)
    }

    pub fn lookup_throttled(&self) -> bool {
        self.lookup_throttled.load(Ordering::Relaxed)
    }

    /// Either breaker opened this run.
    pub fn throttled(&self) -> bool {
        self.search_throttled() || self.lookup_throttled()
    }

    pub fn searches(&self) -> usize {
        self.used.load(Ordering::Relaxed)
    }

    /// Crossref's breaker opened this run: retraction comes from OpenAlex alone.
    pub fn crossref_off(&self) -> bool {
        self.crossref_off.load(Ordering::Relaxed)
    }

    /// NCBI's breaker opened this run: PubMed/PMC urls get no DOI from it.
    pub fn ncbi_off(&self) -> bool {
        self.ncbi_off.load(Ordering::Relaxed)
    }

    fn service_breaker(&self, api: Api) -> Option<(&AtomicBool, &AtomicUsize)> {
        match api {
            Api::Crossref => Some((&self.crossref_off, &self.crossref_fails)),
            Api::Ncbi => Some((&self.ncbi_off, &self.ncbi_fails)),
            Api::OpenAlexSearch | Api::OpenAlexLookup => None,
        }
    }

    /// Is the call kind's breaker open for this run?
    fn is_open(&self, api: Api) -> bool {
        match api {
            Api::OpenAlexSearch => self.search_throttled(),
            Api::OpenAlexLookup => self.lookup_throttled(),
            _ => self
                .service_breaker(api)
                .is_some_and(|(off, _)| off.load(Ordering::Relaxed)),
        }
    }

    /// A run of 429s: open the call kind's breaker.
    fn trip(&self, api: Api) {
        match api {
            Api::OpenAlexSearch => self.trip_search(),
            Api::OpenAlexLookup => self.trip_lookup(),
            _ => {
                if let Some((off, _)) = self.service_breaker(api)
                    && !off.swap(true, Ordering::Relaxed)
                {
                    tracing::warn!(?api, "scholarly service unavailable; continuing without it");
                }
            }
        }
    }

    /// One answered (a 404 included) or failed Crossref/NCBI call: failures in
    /// a row open its breaker at `SERVICE_FAILURES`, an answer resets the run.
    fn note_call(&self, api: Api, failed: bool) {
        let Some((_, fails)) = self.service_breaker(api) else {
            return;
        };
        if !failed {
            fails.store(0, Ordering::Relaxed);
        } else if fails.fetch_add(1, Ordering::Relaxed) + 1 >= SERVICE_FAILURES {
            self.trip(api);
        }
    }

    pub fn note_throttle(&self) {
        self.throttles.fetch_add(1, Ordering::Relaxed);
    }

    pub fn note_backoff(&self, wait: Duration) {
        self.backoff_ms
            .fetch_add(wait.as_millis() as u64, Ordering::Relaxed);
    }

    pub fn throttle_count(&self) -> usize {
        self.throttles.load(Ordering::Relaxed)
    }

    pub fn backoff_ms(&self) -> u64 {
        self.backoff_ms.load(Ordering::Relaxed)
    }

    pub fn usd(&self) -> f64 {
        self.micro_usd.load(Ordering::Relaxed) as f64 / 1e6
    }
}

// ---------------------------------------------------------------- client --

/// Which service a GET goes to: each has its own breaker or pacing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Api {
    OpenAlexSearch,
    OpenAlexLookup,
    Crossref,
    Ncbi,
}

/// A token bucket as pure state: `reserve` books one request at `now` and
/// says how long to wait; `pause_until` holds every later booking back.
#[derive(Debug)]
struct Bucket {
    rate: f64,
    burst: f64,
    tokens: f64,
    /// The instant tokens last accrued to; past `now` while paused.
    last: Option<std::time::Instant>,
}

impl Bucket {
    fn new(rate: f64, burst: f64) -> Self {
        Self {
            rate,
            burst: burst.max(1.0),
            tokens: 0.0,
            last: None,
        }
    }

    fn reserve(&mut self, now: std::time::Instant) -> Duration {
        match self.last {
            None => {
                self.tokens = self.burst;
                self.last = Some(now);
            }
            Some(last) if now > last => {
                let accrued = (now - last).as_secs_f64() * self.rate;
                self.tokens = (self.tokens + accrued).min(self.burst);
                self.last = Some(now);
            }
            Some(_) => {}
        }
        self.tokens -= 1.0;
        let paused = self
            .last
            .map_or(Duration::ZERO, |l| l.saturating_duration_since(now));
        let debt = if self.tokens < 0.0 {
            Duration::from_secs_f64(-self.tokens / self.rate)
        } else {
            Duration::ZERO
        };
        paused + debt
    }

    fn pause_until(&mut self, until: std::time::Instant) {
        if self.last.is_none_or(|l| until > l) {
            self.tokens = self.tokens.min(0.0);
            self.last = Some(until);
        }
    }

    /// The pause still ahead of `now`.
    fn paused_for(&self, now: std::time::Instant) -> Duration {
        self.last
            .map_or(Duration::ZERO, |l| l.saturating_duration_since(now))
    }
}

/// A process-wide gate on one service: OpenAlex limits per key (or per IP
/// without one), not per run, and the API server runs several runs at once.
/// `serial` also allows one request in flight (Crossref's concurrency limit).
struct Gate {
    bucket: Mutex<Bucket>,
    serial: Option<tokio::sync::Mutex<()>>,
}

impl Gate {
    fn new(rate: f64, burst: f64, serial: bool) -> Self {
        Self {
            bucket: Mutex::new(Bucket::new(rate, burst)),
            serial: serial.then(|| tokio::sync::Mutex::new(())),
        }
    }

    /// Wait for this request's turn. A pause set while waiting books the
    /// request again behind it, so the queue does not wake at its end at once.
    async fn turn(&self) {
        loop {
            let wait = self
                .bucket
                .lock()
                .map(|mut b| b.reserve(std::time::Instant::now()))
                .unwrap_or_default();
            tokio::time::sleep(wait).await;
            let paused = self
                .bucket
                .lock()
                .map(|b| b.paused_for(std::time::Instant::now()))
                .unwrap_or_default();
            if paused.is_zero() {
                return;
            }
        }
    }

    fn pause(&self, d: Duration) {
        if let Ok(mut b) = self.bucket.lock() {
            b.pause_until(std::time::Instant::now() + d);
        }
    }
}

/// OpenAlex allows 30 requests/s per free key and 10/s per IP without one
/// (help.openalex.org/api/authentication, read 2026-12-12; the key's
/// `/rate-limit` says 30): the gates run at 80% of that.
static OPENALEX_KEYED: std::sync::LazyLock<Gate> =
    std::sync::LazyLock::new(|| Gate::new(24.0, 6.0, false));
static OPENALEX_ANON: std::sync::LazyLock<Gate> =
    std::sync::LazyLock::new(|| Gate::new(8.0, 2.0, false));
static CROSSREF: std::sync::LazyLock<Gate> =
    std::sync::LazyLock::new(|| Gate::new(1.0 / CROSSREF_GAP.as_secs_f64(), 1.0, true));
static NCBI: std::sync::LazyLock<Gate> =
    std::sync::LazyLock::new(|| Gate::new(1.0 / NCBI_GAP.as_secs_f64(), 1.0, true));
/// arXiv's API asks for one request every 3 s.
static ARXIV: std::sync::LazyLock<Gate> =
    std::sync::LazyLock::new(|| Gate::new(1.0 / 3.0, 1.0, true));

/// A serial service's whole call, its queue included: one request in flight
/// for the whole server, so a slow service would otherwise hold every later one.
const SERIAL_CALL_DEADLINE: Duration = Duration::from_secs(15);
/// Failed Crossref or NCBI calls in a row before the run stops asking it.
const SERVICE_FAILURES: usize = 3;

/// 429s in a row on one request before its breaker opens: with waits capped
/// at `THROTTLE_WAIT_MAX`, three waits cover the 30 s `retryAfter` measured
/// on the anonymous pool.
const THROTTLE_STRIKES: u32 = 4;
const THROTTLE_WAIT_MAX: Duration = Duration::from_secs(10);

/// Why a scholarly GET gave no body: the service holds no such record (404),
/// or anything else (refused, throttled, failed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refusal {
    NotFound,
    Other,
}

/// What a 429 leads to.
#[derive(Debug, Clone, Copy, PartialEq)]
enum OnThrottle {
    Retry(Duration),
    Trip,
}

/// The decision on the `strike`-th 429 in a row of one request: a spent daily
/// budget never clears today; otherwise wait `retryAfter` (default 1 s, the
/// documented usual), capped, plus `jitter` so runs do not retry in lockstep.
fn on_throttle(
    strike: u32,
    retry_after: Option<f64>,
    reason: Option<&str>,
    jitter: Duration,
) -> OnThrottle {
    if reason == Some("daily_budget") || strike >= THROTTLE_STRIKES {
        return OnThrottle::Trip;
    }
    let secs = retry_after
        .filter(|s| s.is_finite() && *s >= 0.0)
        .unwrap_or(1.0)
        .max(0.25);
    OnThrottle::Retry(Duration::from_secs_f64(secs.min(THROTTLE_WAIT_MAX.as_secs_f64())) + jitter)
}

/// `retryAfter` and `reason` of a 429: the body's fields, else the header.
fn throttle_hint(header: Option<&str>, body: &str) -> (Option<f64>, Option<String>) {
    let v: Option<Value> = serde_json::from_str(body).ok();
    let from_body = v
        .as_ref()
        .and_then(|v| v.get("retryAfter"))
        .and_then(Value::as_f64);
    let reason = v
        .as_ref()
        .and_then(|v| v.get("reason"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let from_header = header.and_then(|h| h.trim().parse::<f64>().ok());
    (from_body.or(from_header), reason)
}

/// Up to 500 ms, from the clock: enough to spread retries apart.
fn jitter() -> Duration {
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64 / 1_000_000)
        .unwrap_or(0);
    Duration::from_millis(ms % 500)
}

/// One run's scholarly clients, budget and metadata cache. Built per run, so
/// nothing leaks between runs.
pub struct Scholar {
    http: reqwest::Client,
    key: Option<String>,
    cache: Option<crate::search_cache::SearchCache>,
    pub budget: OpenAlexBudget,
    sem: tokio::sync::Semaphore,
    /// Metadata by url, `W…` id, `doi:`, `arxiv:` and `pmid:` keys.
    metas: Mutex<HashMap<String, PaperMeta>>,
    /// Jev's metadata screen, by `screen_key`: true passed.
    screened: Mutex<HashMap<String, bool>>,
    /// Crossref verdict per DOI, or why there is none.
    crossref: Mutex<HashMap<String, Result<bool, Refusal>>>,
    /// DOI per PMCID/PMID from NCBI; `None` when it has none or failed.
    ncbi_dois: Mutex<HashMap<String, Option<String>>>,
    /// Discovery works by the url their hit points at, resolved without a
    /// second lookup.
    discovered: Mutex<HashMap<String, Work>>,
}

/// The key a metadata screen verdict is kept under.
pub fn screen_key(m: &PaperMeta) -> String {
    m.openalex_id
        .clone()
        .or_else(|| m.doi.as_ref().map(|d| format!("doi:{d}")))
        .or_else(|| m.arxiv_id.as_ref().map(|a| format!("arxiv:{a}")))
        .unwrap_or_else(|| format!("title:{}", normalize_work_title(&m.title)))
}

impl Scholar {
    pub fn new(key: Option<String>, cache: Option<crate::search_cache::SearchCache>) -> Self {
        Self {
            http: reqwest::Client::builder()
                .timeout(SEARCH_TIMEOUT)
                .build()
                .unwrap_or_default(),
            key: key.filter(|k| !k.trim().is_empty()),
            cache,
            budget: OpenAlexBudget::default(),
            sem: tokio::sync::Semaphore::new(SCHOLAR_CONCURRENCY),
            metas: Mutex::new(HashMap::new()),
            screened: Mutex::new(HashMap::new()),
            crossref: Mutex::new(HashMap::new()),
            ncbi_dois: Mutex::new(HashMap::new()),
            discovered: Mutex::new(HashMap::new()),
        }
    }

    /// Keep a discovery work under the url its hit points at.
    pub fn discovered(&self, url: &str, w: &Work) {
        if let Ok(mut d) = self.discovered.lock() {
            d.insert(url.to_string(), w.clone());
        }
    }

    /// The discovery work at `from` is also what `to` shows (a redirect).
    pub fn alias(&self, from: &str, to: &str) {
        if let Ok(mut d) = self.discovered.lock()
            && let Some(w) = d.get(from).cloned()
        {
            d.entry(to.to_string()).or_insert(w);
        }
    }

    /// A url this run already holds metadata for, or found by discovery.
    pub fn known(&self, url: &str) -> bool {
        self.cached(url).is_some()
            || self
                .discovered
                .lock()
                .map(|d| d.contains_key(url))
                .unwrap_or(false)
    }

    /// The abstract of the work at `url`: discovered, cached, or by a free
    /// lookup when the url carries a paper id. Never a billed search.
    pub async fn abstract_for(&self, url: &str) -> Option<String> {
        let found = self
            .discovered
            .lock()
            .ok()
            .and_then(|d| d.get(url).map(Work::abstract_text));
        let text = match found {
            Some(a) => a,
            None if ids_from_url(url).any() => self.resolve(url, "").await?.abstract_text,
            None => self.cached(url)?.abstract_text,
        };
        let text = clean_meta_text(&text, 6_000);
        (!text.is_empty()).then_some(text)
    }

    fn openalex_url(&self, path: &str, params: &[(&str, String)]) -> String {
        let mut u = url::Url::parse("https://api.openalex.org").expect("static url");
        u.set_path(path);
        {
            let mut q = u.query_pairs_mut();
            for (k, v) in params {
                q.append_pair(k, v);
            }
            if let Some(k) = &self.key {
                q.append_pair("api_key", k);
            }
        }
        u.to_string()
    }

    /// The process-wide gate a call kind waits on.
    fn gate(&self, api: Api) -> &'static Gate {
        match api {
            Api::Crossref => &CROSSREF,
            Api::Ncbi => &NCBI,
            _ if self.key.is_some() => &OPENALEX_KEYED,
            _ => &OPENALEX_ANON,
        }
    }

    /// GET a JSON body through the service's gate. A 429 pauses the gate for
    /// every run and is retried (`on_throttle`); a `Trip` or a run of failures
    /// (`OpenAlexBudget::note_call`) opens the call kind's breaker for this run.
    async fn get_json(
        &self,
        url: &str,
        timeout: Duration,
        api: Api,
    ) -> Option<(Value, Option<f64>)> {
        self.fetch_json(url, timeout, api).await.ok()
    }

    /// `get_json`, telling a 404 (the service holds no such record) apart.
    async fn fetch_json(
        &self,
        url: &str,
        timeout: Duration,
        api: Api,
    ) -> Result<(Value, Option<f64>), Refusal> {
        if self.budget.is_open(api) {
            return Err(Refusal::Other);
        }
        match api {
            Api::Crossref | Api::Ncbi => {
                tokio::time::timeout(SERIAL_CALL_DEADLINE, self.fetch_attempts(url, timeout, api))
                    .await
                    .unwrap_or_else(|_| {
                        tracing::debug!(?api, "scholarly request past its deadline");
                        Err(Refusal::Other)
                    })
            }
            Api::OpenAlexSearch | Api::OpenAlexLookup => {
                let _permit = self.sem.acquire().await.map_err(|_| Refusal::Other)?;
                self.fetch_attempts(url, timeout, api).await
            }
        }
    }

    async fn fetch_attempts(
        &self,
        url: &str,
        timeout: Duration,
        api: Api,
    ) -> Result<(Value, Option<f64>), Refusal> {
        let gate = self.gate(api);
        for strike in 1u32.. {
            // Per attempt, so a 429's backoff does not hold the one slot.
            let _serial = match &gate.serial {
                Some(m) => Some(m.lock().await),
                None => None,
            };
            if self.budget.is_open(api) {
                return Err(Refusal::Other);
            }
            gate.turn().await;
            let resp = match self.http.get(url).timeout(timeout).send().await {
                Ok(r) => r,
                Err(e) => {
                    tracing::debug!(error = %e.without_url(), "scholarly request failed");
                    self.budget.note_call(api, true);
                    return Err(Refusal::Other);
                }
            };
            let status = resp.status();
            let header = |name: &str| {
                resp.headers()
                    .get(name)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string)
            };
            let cost = header("x-ratelimit-cost-usd").and_then(|v| v.parse::<f64>().ok());
            if status.as_u16() == 429 {
                let retry_header = header("retry-after");
                let body = resp.text().await.unwrap_or_default();
                let (after, reason) = throttle_hint(retry_header.as_deref(), &body);
                self.budget.note_throttle();
                match on_throttle(strike, after, reason.as_deref(), jitter()) {
                    OnThrottle::Retry(wait) => {
                        tracing::debug!(
                            ?api,
                            strike,
                            ?wait,
                            ?reason,
                            "scholarly request throttled; waiting"
                        );
                        self.budget.note_backoff(wait);
                        gate.pause(wait);
                        continue;
                    }
                    OnThrottle::Trip => {
                        tracing::debug!(
                            ?api,
                            strike,
                            ?reason,
                            "scholarly request throttled; giving up"
                        );
                        self.budget.trip(api);
                        return Err(Refusal::Other);
                    }
                }
            }
            if status.as_u16() == 404 {
                self.budget.note_call(api, false);
                return Err(Refusal::NotFound);
            }
            if !status.is_success() {
                tracing::debug!(status = status.as_u16(), "scholarly request refused");
                self.budget.note_call(api, true);
                return Err(Refusal::Other);
            }
            let parsed = match resp.text().await {
                Ok(body) => serde_json::from_str(&body)
                    .map(|v| (v, cost))
                    .map_err(|_| Refusal::Other),
                Err(_) => Err(Refusal::Other),
            };
            self.budget.note_call(api, parsed.is_err());
            return parsed;
        }
        Err(Refusal::Other)
    }

    /// Was an `OPENALEX_API_KEY` given (its own daily budget)?
    pub fn has_key(&self) -> bool {
        self.key.is_some()
    }

    /// One billed works search, cached under lane `openalex` by query, page
    /// and `after_date`. `None` when refused by the budget or failed.
    pub async fn search(
        &self,
        query: &str,
        filter: Option<&str>,
        after_date: Option<&str>,
        page: u32,
        per_page: u32,
    ) -> Option<(u64, Vec<Work>)> {
        self.search_sorted(query, filter, after_date, page, per_page, None)
            .await
    }

    /// `search` in an explicit order (`cited_by_count:desc`); `None` keeps
    /// OpenAlex's relevance order and the cache key `search` always had.
    pub async fn search_sorted(
        &self,
        query: &str,
        filter: Option<&str>,
        after_date: Option<&str>,
        page: u32,
        per_page: u32,
        sort: Option<&str>,
    ) -> Option<(u64, Vec<Work>)> {
        let mut filters: Vec<String> = Vec::new();
        if let Some(f) = filter {
            filters.push(f.to_string());
        }
        if let Some(d) = after_date {
            filters.push(format!("from_publication_date:{d}"));
        }
        let mut policy = filters.join(",");
        let filter_param = policy.clone();
        if let Some(s) = sort {
            policy.push_str(&format!("|sort={s}"));
        }
        let limit = (page as usize) * 1000 + per_page as usize;
        if let Some(raw) = self
            .cache
            .as_ref()
            .and_then(|c| c.get_raw("openalex", query, limit, &policy))
        {
            return parse_work_list(&raw);
        }
        if !self.budget.try_spend() {
            return None;
        }
        let mut params = vec![
            ("per-page", per_page.to_string()),
            ("page", page.to_string()),
            ("select", SELECT.to_string()),
        ];
        if !query.is_empty() {
            params.push(("search", query.to_string()));
        }
        if !filter_param.is_empty() {
            params.push(("filter", filter_param));
        }
        if let Some(s) = sort {
            params.push(("sort", s.to_string()));
        }
        let url = self.openalex_url("/works", &params);
        let (body, cost) = self
            .get_json(&url, SEARCH_TIMEOUT, Api::OpenAlexSearch)
            .await?;
        let body_cost = body
            .get("meta")
            .and_then(|m| m.get("cost_usd"))
            .and_then(Value::as_f64);
        self.budget.record_cost(cost.or(body_cost));
        let parsed = parse_work_list(&body)?;
        if let Some(c) = &self.cache {
            c.put_raw("openalex", query, limit, &policy, body);
        }
        Some(parsed)
    }

    /// OpenAlex sources (journals, proceedings) matching a venue name: one
    /// billed search, cached like a works search. `None` when refused or failed.
    pub async fn search_sources(&self, name: &str) -> Option<Vec<SourceHit>> {
        let name = clean_meta_text(name, 150);
        if name.is_empty() {
            return None;
        }
        let raw = match self
            .cache
            .as_ref()
            .and_then(|c| c.get_raw("openalex-sources", &name, SOURCE_HITS, ""))
        {
            Some(raw) => raw,
            None => {
                if !self.budget.try_spend() {
                    return None;
                }
                let url = self.openalex_url(
                    "/sources",
                    &[
                        ("search", name.clone()),
                        ("per-page", SOURCE_HITS.to_string()),
                        (
                            "select",
                            "id,display_name,type,alternate_titles,abbreviated_title".to_string(),
                        ),
                    ],
                );
                let (body, cost) = self
                    .get_json(&url, SEARCH_TIMEOUT, Api::OpenAlexSearch)
                    .await?;
                self.budget.record_cost(cost);
                if let Some(c) = &self.cache {
                    c.put_raw("openalex-sources", &name, SOURCE_HITS, "", body.clone());
                }
                body
            }
        };
        Some(parse_source_hits(&raw))
    }

    /// A free lookup by `doi:…`, `pmid:…` or `pmcid:…`.
    async fn lookup(&self, id: &str) -> Option<Work> {
        self.lookup_or_missing(id).await.ok()
    }

    async fn lookup_or_missing(&self, id: &str) -> Result<Work, Refusal> {
        let url = self.openalex_url(&format!("/works/{id}"), &[("select", SELECT.to_string())]);
        let (body, _) = self
            .fetch_json(&url, LOOKUP_TIMEOUT, Api::OpenAlexLookup)
            .await?;
        serde_json::from_value(body).map_err(|_| Refusal::Other)
    }

    /// Crossref's retraction verdict for a DOI; never asked for arXiv's own
    /// DataCite DOIs.
    pub async fn crossref_retracted(&self, doi: &str) -> Option<bool> {
        self.crossref_verdict(doi).await.ok()
    }

    async fn crossref_verdict(&self, doi: &str) -> Result<bool, Refusal> {
        if doi.starts_with("10.48550/") {
            return Err(Refusal::Other);
        }
        if let Some(v) = self.crossref.lock().ok().and_then(|m| m.get(doi).copied()) {
            return v;
        }
        let url = format!("https://api.crossref.org/works/{doi}");
        let v = self
            .fetch_json(&url, LOOKUP_TIMEOUT, Api::Crossref)
            .await
            .and_then(|(b, _)| crossref_retracted(&b).ok_or(Refusal::Other));
        if let Ok(mut m) = self.crossref.lock() {
            m.insert(doi.to_string(), v);
        }
        v
    }

    /// A PubMed/PMC paper's DOI, from NCBI (free, cached per run): the PMC ID
    /// converter for a PMCID, PubMed's summary for a PMID (the converter only
    /// knows PMC articles: PMID 40705905 is "not found in PMC").
    async fn ncbi_doi(&self, ids: &PaperIds) -> Option<String> {
        let (key, url) = match (&ids.pmcid, &ids.pmid) {
            (Some(c), _) => (
                c.clone(),
                format!(
                    "https://pmc.ncbi.nlm.nih.gov/tools/idconv/api/v1/articles/?ids={c}&format=json"
                ),
            ),
            (None, Some(p)) => (
                p.clone(),
                format!(
                    "https://eutils.ncbi.nlm.nih.gov/entrez/eutils/esummary.fcgi?db=pubmed&id={p}&retmode=json"
                ),
            ),
            (None, None) => return None,
        };
        if let Some(v) = self.ncbi_dois.lock().ok()?.get(&key) {
            return v.clone();
        }
        let doi = self
            .get_json(&url, LOOKUP_TIMEOUT, Api::Ncbi)
            .await
            .and_then(|(b, _)| ncbi_doi(&b));
        if let Ok(mut m) = self.ncbi_dois.lock() {
            m.insert(key, doi.clone());
        }
        doi
    }

    async fn arxiv(&self, id: &str) -> Option<PaperMeta> {
        let url = format!("https://export.arxiv.org/api/query?id_list={id}");
        let call = async {
            let _serial = match &ARXIV.serial {
                Some(m) => Some(m.lock().await),
                None => None,
            };
            ARXIV.turn().await;
            let resp = self
                .http
                .get(&url)
                .timeout(LOOKUP_TIMEOUT)
                .send()
                .await
                .ok()?;
            if !resp.status().is_success() {
                return None;
            }
            parse_arxiv_atom(&resp.text().await.ok()?)
        };
        tokio::time::timeout(SERIAL_CALL_DEADLINE, call)
            .await
            .ok()
            .flatten()
    }

    /// Metadata already known for a url or a work id.
    pub fn cached(&self, key: &str) -> Option<PaperMeta> {
        self.metas.lock().ok()?.get(key).cloned()
    }

    /// Keep `meta` under `url` and each of its ids.
    pub fn remember(&self, url: &str, meta: &PaperMeta) {
        let Ok(mut m) = self.metas.lock() else { return };
        let mut keys: Vec<String> = Vec::new();
        if !url.is_empty() {
            keys.push(url.to_string());
        }
        keys.extend(meta.openalex_id.clone());
        keys.extend(meta.doi.as_ref().map(|d| format!("doi:{d}")));
        keys.extend(meta.arxiv_id.as_ref().map(|a| format!("arxiv:{a}")));
        keys.extend(meta.pmid.as_ref().map(|p| format!("pmid:{p}")));
        for k in keys {
            m.insert(k, meta.clone());
        }
    }

    pub fn screen_verdict(&self, meta: &PaperMeta) -> Option<bool> {
        self.screened.lock().ok()?.get(&screen_key(meta)).copied()
    }

    pub fn set_screened(&self, meta: &PaperMeta, passed: bool) {
        if let Ok(mut s) = self.screened.lock() {
            s.insert(screen_key(meta), passed);
        }
    }

    /// Fill the retraction status: OpenAlex `is_retracted` and, for a DOI,
    /// Crossref, asked unless OpenAlex already reports the retraction.
    async fn with_retraction(
        &self,
        mut meta: PaperMeta,
        openalex: Option<bool>,
        url: &str,
    ) -> PaperMeta {
        let crossref = match &meta.doi {
            Some(d) if crossref_needed(openalex) => self.crossref_retracted(d).await,
            _ => None,
        };
        let is_paper = counts_as_paper(url, &meta, openalex);
        meta.retraction = retraction_status(is_paper, openalex, crossref);
        meta
    }

    /// The work a page is: by an id in its url (arXiv, PubMed/PMC, DOI), else
    /// by an exact title match (one billed search). Cached per url.
    pub async fn resolve(&self, url: &str, title: &str) -> Option<PaperMeta> {
        if !url.is_empty()
            && let Some(m) = self.cached(url)
        {
            return Some(m);
        }
        let ids = ids_from_url(url);
        let mut found: Option<(PaperMeta, Option<bool>)> = None;
        let mut openalex_missing = false;
        let disc = self
            .discovered
            .lock()
            .ok()
            .and_then(|d| d.get(url).cloned());
        if let Some(w) = disc {
            found = Some((work_meta(&w), w.is_retracted));
        } else if let Some(a) = &ids.arxiv {
            if let Some(m) = self.cached(&format!("arxiv:{a}")) {
                return Some(self.keep(url, m));
            }
            found = match self.lookup(&format!("doi:10.48550/arxiv.{a}")).await {
                Some(w) => Some((work_meta(&w), w.is_retracted)),
                None => self.arxiv(a).await.map(|m| (m, None)),
            };
        } else if let Some(p) = &ids.pmid {
            found = self
                .lookup(&format!("pmid:{p}"))
                .await
                .map(|w| (work_meta(&w), w.is_retracted));
        } else if let Some(p) = &ids.pmcid {
            found = self
                .lookup(&format!("pmcid:{p}"))
                .await
                .map(|w| (work_meta(&w), w.is_retracted));
        } else if let Some(d) = &ids.doi {
            if let Some(m) = self.cached(&format!("doi:{d}")) {
                return Some(self.keep(url, m));
            }
            match self.lookup_or_missing(&format!("doi:{d}")).await {
                Ok(w) => found = Some((work_meta(&w), w.is_retracted)),
                Err(r) => openalex_missing = r == Refusal::NotFound,
            }
        } else if !is_file_name_title(title) {
            let q = normalize_title_query(title);
            if let Some((_, works)) = self
                .search("", Some(&format!("title.search:{q}")), None, 1, 5)
                .await
                && let Some(w) = match_title(title, &works)
            {
                found = Some((work_meta(w), w.is_retracted));
            }
        }
        let Some((meta, oa_retracted)) = found else {
            // OpenAlex had no answer (no such work, a timeout, a breaker):
            // Crossref still settles the retraction of a DOI, the url's or the
            // one NCBI gives a PubMed/PMC url (round 1: 12 PubMed/PMC sources unknown).
            let doi = match ids.doi.clone() {
                Some(d) => d,
                None => self.ncbi_doi(&ids).await?,
            };
            let crossref = match self.crossref_verdict(&doi).await {
                Ok(c) => c,
                // Neither index holds the url's DOI (a Science blog post's,
                // V2 round 3): no registered paper, so no retraction to check.
                Err(Refusal::NotFound) if openalex_missing => {
                    let meta = PaperMeta {
                        doi: Some(doi),
                        unregistered: true,
                        ..Default::default()
                    };
                    return Some(self.keep(url, meta));
                }
                Err(_) => return None,
            };
            let meta = PaperMeta {
                doi: Some(doi),
                pmid: ids.pmid.clone(),
                retraction: retraction_status(true, None, Some(crossref)),
                ..Default::default()
            };
            return Some(self.keep(url, meta));
        };
        let meta = self.with_retraction(meta, oa_retracted, url).await;
        Some(self.keep(url, meta))
    }

    /// A planner-named paper: `title.search` on the whole title, then on the
    /// main title alone (a variant subtitle), within two years, checked by
    /// `pick_named`. The main title first drowned "Sonic" in 5,214 namesakes.
    pub async fn find_named(&self, title: &str, year: Option<u32>, author: Option<&str>) -> Named {
        let cut = [":", " - ", " – ", " — "]
            .iter()
            .filter_map(|sep| title.find(sep))
            .min()
            .unwrap_or(title.len());
        let mut queries = vec![normalize_title_query(title)];
        let main = normalize_title_query(&title[..cut]);
        if !main.is_empty() && main != queries[0] {
            queries.push(main);
        }
        let mut answered = false;
        for q in queries.iter().filter(|q| !q.is_empty()) {
            let mut filter = format!("title.search:{q}");
            if let Some(y) = year {
                filter.push_str(&format!(
                    ",publication_year:{}-{}",
                    y.saturating_sub(2),
                    y + 2
                ));
            }
            let Some((_, works)) = self.search("", Some(&filter), None, 1, 10).await else {
                continue;
            };
            answered = true;
            if let Some(w) = pick_named(title, year, author, &works) {
                let link = w.link().unwrap_or_default();
                return Named::Found(Box::new(self.complete(&link, w).await));
            }
        }
        // A misremembered title: a relevance search on its words, held to
        // the named first author and year (`loose_named_match`).
        if answered && let Some(a) = author.filter(|a| !a.trim().is_empty()) {
            let filter =
                year.map(|y| format!("publication_year:{}-{}", y.saturating_sub(1), y + 1));
            let q = format!("{} {a}", normalize_title_query(title));
            if let Some((_, works)) = self.search(&q, filter.as_deref(), None, 1, 10).await
                && let Some(w) = works.iter().find(|w| loose_named_match(title, year, a, w))
            {
                let link = w.link().unwrap_or_default();
                return Named::Found(Box::new(self.complete(&link, w).await));
            }
        }
        if answered {
            Named::Missing
        } else {
            Named::Unasked
        }
    }

    /// The published version of a preprint or working paper (one billed search):
    /// same normalised title, published at a venue, a plausible year. OpenAlex
    /// keeps NBER w25018 and its 2021 Journal of Econometrics article apart.
    pub async fn published_version(
        &self,
        title: &str,
        year: Option<u32>,
        not_id: Option<&str>,
    ) -> Option<(PaperMeta, String)> {
        let q = normalize_title_query(title);
        let (_, works) = self
            .search("", Some(&format!("title.search:{q}")), None, 1, 5)
            .await?;
        let want = normalize_work_title(title);
        let w = works.iter().find(|w| {
            normalize_work_title(w.title.as_deref().unwrap_or_default()) == want
                && w.openalex_id().as_deref() != not_id
                && w.list_status().0 == Some(true)
                && version_year_plausible(year, w.publication_year.as_ref().and_then(Value::as_u64))
        })?;
        let link = w.link().unwrap_or_default();
        Some((self.complete(&link, w).await, link))
    }

    /// A work's metadata with its retraction status, for discovery and lists.
    pub async fn complete(&self, url: &str, w: &Work) -> PaperMeta {
        self.complete_meta(url, work_meta(w), w.is_retracted).await
    }

    /// `complete` for a work kept as `work_meta` until a list admitted it;
    /// `openalex` is the work's `is_retracted`.
    pub async fn complete_meta(
        &self,
        url: &str,
        meta: PaperMeta,
        openalex: Option<bool>,
    ) -> PaperMeta {
        let meta = self.with_retraction(meta, openalex, url).await;
        self.keep(url, meta)
    }

    fn keep(&self, url: &str, mut meta: PaperMeta) -> PaperMeta {
        meta.label = source_label(Some(&meta), url);
        self.remember(url, &meta);
        meta
    }
}

/// A title as a `title.search` filter value: OpenAlex filter syntax treats
/// `,` and `|` as separators, so they become spaces.
fn normalize_title_query(title: &str) -> String {
    cut_site_segment(&clean_meta_text(title, 300))
        .replace([',', '|', ':'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// `meta.count` and the works of an OpenAlex list response; `None` for a
/// body that is no list (an error).
fn parse_work_list(body: &Value) -> Option<(u64, Vec<Work>)> {
    let list: WorkList = serde_json::from_value(body.clone()).ok()?;
    let results = list.results?;
    let count = list
        .meta
        .and_then(|m| m.count)
        .unwrap_or(results.len() as u64);
    Some((count, results))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Trimmed from the measured `/works?search=attention is all you need`
    /// response (`measurements/oa.json`), with the selected fields it lacked.
    fn transformer() -> Value {
        serde_json::json!({
            "id": "https://openalex.org/W2626778328",
            "doi": "https://doi.org/10.48550/arxiv.1706.03762",
            "title": "Attention Is All You Need",
            "publication_year": 2017,
            "type": "conference-paper",
            "cited_by_count": 131834,
            "is_retracted": false,
            "primary_location": {
                "landing_page_url": "https://proceedings.neurips.cc/paper_files/paper/2017/hash/3f5ee243547dee91fbd053c1c4a845aa-Abstract.html",
                "pdf_url": null,
                "is_published": true,
                "source": {"display_name": "neural information processing systems"}
            },
            "best_oa_location": {
                "landing_page_url": "https://arxiv.org/abs/1706.03762",
                "pdf_url": "https://arxiv.org/pdf/1706.03762",
                "is_published": false
            },
            "locations": [],
            "authorships": [
                {"author": {"display_name": "Ashish Vaswani"}},
                {"author": {"display_name": "Noam Shazeer"}},
                {"author": {"display_name": "Niki Jitendra Parmar"}},
                {"author": {"display_name": "Jakob Uszkoreit"}}
            ],
            "abstract_inverted_index": {"The": [0], "dominant": [1], "sequence": [2], "models": [3]}
        })
    }

    fn work(v: Value) -> Work {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn a_paper_list_hit_becomes_a_candidate_by_its_id_or_its_scholarly_host() {
        let id = |u: &str| match paper_route(u) {
            Some(PaperRoute::Id(x)) => Some(x),
            _ => None,
        };
        assert_eq!(
            id("https://arxiv.org/abs/1810.04805v2").as_deref(),
            Some("https://arxiv.org/pdf/1810.04805")
        );
        assert_eq!(
            id("https://aclanthology.org/N19-1423.pdf").as_deref(),
            Some("https://doi.org/10.18653/v1/N19-1423")
        );
        assert_eq!(
            id("https://aclanthology.org/2020.acl-main.703/").as_deref(),
            Some("https://doi.org/10.18653/v1/2020.acl-main.703")
        );
        let nejm = "https://www.nejm.org/doi/full/10.1056/NEJMoa2016638";
        assert_eq!(id(nejm).as_deref(), Some(nejm));
        assert_eq!(
            id("https://pubmed.ncbi.nlm.nih.gov/32492293/").as_deref(),
            Some("https://pubmed.ncbi.nlm.nih.gov/32492293/")
        );
        // A scholarly page without an id goes by its title; a blog's list of
        // papers is no candidate, and its text is never extracted.
        assert_eq!(
            paper_route("https://openreview.net/forum?id=r1xMH1BtvB"),
            Some(PaperRoute::Title)
        );
        assert_eq!(
            paper_route("https://proceedings.neurips.cc/paper/2020/hash/1457c0d6-Abstract.html"),
            Some(PaperRoute::Title)
        );
        assert_eq!(paper_route("https://example.blog/top-10-nlp-papers"), None);
        assert_eq!(
            acl_doi_url("https://aclanthology.org/events/acl-2020/"),
            None
        );
    }

    #[test]
    fn only_a_journal_or_proceedings_location_publishes_a_list_row() {
        let loc = |name: &str, kind: &str, published: bool, url: &str| {
            serde_json::json!({
                "landing_page_url": url,
                "is_published": published,
                "source": {"display_name": name, "type": kind}
            })
        };
        // GWTC-4.0: ApJL behind a repository primary location.
        let mut gwtc4 = transformer();
        gwtc4["type"] = "article".into();
        gwtc4["primary_location"] = loc(
            "Zurich Open Repository",
            "repository",
            true,
            "https://zora.uzh.ch/x",
        );
        gwtc4["best_oa_location"] = Value::Null;
        gwtc4["locations"] = serde_json::json!([
            loc(
                "Zurich Open Repository",
                "repository",
                true,
                "https://zora.uzh.ch/x"
            ),
            loc(
                "The Astrophysical Journal Letters",
                "journal",
                true,
                "https://iopscience.iop.org/y"
            ),
        ]);
        assert_eq!(
            work(gwtc4).list_status(),
            (Some(true), Some("The Astrophysical Journal Letters".into()))
        );
        // GWTC-5.0's introduction: a university portal and arXiv only.
        let mut gwtc5 = transformer();
        gwtc5["type"] = "preprint".into();
        gwtc5["primary_location"] = loc(
            "University of Birmingham Research Portal",
            "repository",
            true,
            "https://bham.ac.uk/z",
        );
        gwtc5["best_oa_location"] = Value::Null;
        gwtc5["locations"] = serde_json::json!([loc(
            "arXiv",
            "repository",
            false,
            "https://arxiv.org/abs/2605.27223"
        )]);
        assert_eq!(
            work(gwtc5).list_status(),
            (Some(false), Some("arXiv".into()))
        );
        // NBER w25018: its own location says published; a working paper still.
        let mut nber = transformer();
        nber["type"] = "report".into();
        nber["primary_location"] = loc(
            "National Bureau of Economic Research",
            "repository",
            true,
            "https://nber.org/w",
        );
        nber["best_oa_location"] = Value::Null;
        nber["locations"] = serde_json::json!([]);
        assert_eq!(
            work(nber).list_status(),
            (
                Some(false),
                Some("National Bureau of Economic Research".into())
            )
        );
        // A university portal marked published is no publication (GWTC-5.0).
        let mut portal = transformer();
        portal["type"] = "preprint".into();
        portal["primary_location"] = loc(
            "UoB Research Portal",
            "repository",
            true,
            "https://bham.ac.uk/z",
        );
        portal["best_oa_location"] = Value::Null;
        portal["locations"] = serde_json::json!([]);
        let m = work_meta(&work(portal));
        assert!(!m.peer_reviewed_version && m.published == Some(false));
        // Athey and Imbens: NBER merged with its accepted J. Econometrics article.
        let mut merged = transformer();
        merged["type"] = "report".into();
        merged["primary_location"] =
            loc("NBER", "repository", true, "https://doi.org/10.3386/w24963");
        merged["best_oa_location"] = Value::Null;
        merged["locations"] = serde_json::json!([
            loc(
                "Journal of Econometrics",
                "journal",
                false,
                "https://doi.org/10.1016/j.jeconom.2020.10.012"
            ),
            loc(
                "RePEc",
                "repository",
                false,
                "http://arxiv.org/pdf/1808.05293"
            ),
        ]);
        let w = work(merged);
        assert_eq!(
            w.list_status(),
            (Some(true), Some("Journal of Econometrics".into()))
        );
        assert_eq!(
            w.venue_link().as_deref(),
            Some("https://doi.org/10.1016/j.jeconom.2020.10.012")
        );
        // A PoS paper: its own DOI location, published, with no source.
        let mut pos = transformer();
        pos["type"] = "conference-paper".into();
        pos["primary_location"] = serde_json::json!({"landing_page_url": "https://doi.org/10.22323/1.514.0011", "is_published": true});
        pos["best_oa_location"] = Value::Null;
        pos["locations"] = serde_json::json!([loc(
            "Proceedings Of Science",
            "repository",
            false,
            "https://pos.sissa.it/514/011/"
        )]);
        assert_eq!(work(pos).list_status(), (Some(true), None));
        // An article known only by a repository copy: unknown, not a preprint.
        let mut copy = transformer();
        copy["type"] = "article".into();
        copy["primary_location"] = loc(
            "MPG.PuRe",
            "repository",
            false,
            "https://hdl.handle.net/21.11116/x",
        );
        copy["best_oa_location"] = Value::Null;
        copy["locations"] = serde_json::json!([]);
        assert_eq!(work(copy).list_status().0, None);
        assert!(is_publisher_doi_link("https://doi.org/10.1016/j.x"));
        assert!(!is_publisher_doi_link(
            "https://doi.org/10.48550/arxiv.1706.03762"
        ));
        assert!(!is_publisher_doi_link("https://arxiv.org/abs/1706.03762"));
        // The Transformer, whose locations name no source type: unknown.
        assert_eq!(work(transformer()).list_status().0, None);
        let meta = work_meta(&work(transformer()));
        assert_eq!(meta.work_type, "conference-paper");
    }

    #[test]
    fn a_published_version_and_a_date_bound_are_checked_on_the_year() {
        assert!(version_year_plausible(Some(2018), Some(2021)));
        assert!(version_year_plausible(Some(2021), Some(2020)));
        assert!(!version_year_plausible(Some(2018), Some(1974)));
        assert!(!version_year_plausible(None, Some(2021)));
        // "since 2013": Kilian 1992 and the 1974 book are out, in code.
        assert!(outside_date_bounds(Some(1992), Some("2013-01-01"), None));
        assert!(!outside_date_bounds(Some(2013), Some("2013-06-01"), None));
        assert!(outside_date_bounds(
            Some(2021),
            Some("2017-01-01"),
            Some("2020-12-31")
        ));
        assert!(!outside_date_bounds(None, Some("2017-01-01"), None));
        assert!(!outside_date_bounds(Some(1990), None, None));
    }

    #[test]
    fn a_work_is_known_by_its_ids_and_its_reviewed_version_is_kept() {
        let w = work_meta(&work(transformer()));
        assert_eq!(
            work_keys(&w),
            [
                "W2626778328",
                "doi:10.48550/arxiv.1706.03762",
                "arxiv:1706.03762"
            ]
        );
        let pre = PaperMeta {
            kind: PaperKind::Preprint,
            cited_by: Some(9_000),
            ..Default::default()
        };
        let journal = PaperMeta {
            kind: PaperKind::Journal,
            cited_by: Some(10),
            ..Default::default()
        };
        assert!(prefer_version(&journal, &pre));
        assert!(!prefer_version(&pre, &journal));
        // A preprint record that carries a published location counts as reviewed.
        let merged = PaperMeta {
            peer_reviewed_version: true,
            ..pre.clone()
        };
        assert!(prefer_version(&merged, &journal));
        assert!(work_keys(&PaperMeta::default()).is_empty());
    }

    #[test]
    fn ids_come_from_the_url_only() {
        // The measured NEJM supplement url yields the article's DOI.
        let nejm = "https://www.nejm.org/doi/suppl/10.1056/NEJMoa2032183/suppl_file/nejmoa2032183_appendix.pdf";
        assert_eq!(
            ids_from_url(nejm).doi.as_deref(),
            Some("10.1056/nejmoa2032183")
        );
        let full = "https://www.nejm.org/doi/full/10.1056/NEJMoa2032183?os=io..";
        assert_eq!(
            ids_from_url(full).doi.as_deref(),
            Some("10.1056/nejmoa2032183")
        );
        assert_eq!(
            doi_in("/doi/10.1016/S0140-6736(20)31180-6/fulltext").as_deref(),
            Some("10.1016/s0140-6736(20)31180-6")
        );
        assert_eq!(
            ids_from_url("https://pubmed.ncbi.nlm.nih.gov/33031652/")
                .pmid
                .as_deref(),
            Some("33031652")
        );
        assert_eq!(
            ids_from_url("https://pmc.ncbi.nlm.nih.gov/articles/PMC7556338/")
                .pmcid
                .as_deref(),
            Some("PMC7556338")
        );
        assert_eq!(
            ids_from_url("https://europepmc.org/article/MED/33031652")
                .pmid
                .as_deref(),
            Some("33031652")
        );
        for u in [
            "https://arxiv.org/abs/1706.03762v7",
            "https://arxiv.org/pdf/1706.03762v5.pdf",
            "https://arxiv.org/pdf/1706.03762",
            "https://doi.org/10.48550/arXiv.1706.03762",
        ] {
            let ids = ids_from_url(u);
            assert_eq!(ids.arxiv.as_deref(), Some("1706.03762"), "{u}");
            assert_eq!(ids.doi, None, "{u}: the arXiv route wins");
        }
        assert_eq!(
            arxiv_id("https://arxiv.org/abs/hep-th/9711200").as_deref(),
            Some("hep-th/9711200")
        );
        assert!(
            !ids_from_url("https://www.acc.org/latest-in-cardiology/articles/2021/03/step-1").any()
        );
        assert!(!ids_from_url("not a url").any());
        for (u, want) in [
            (
                "https://www.medrxiv.org/content/10.1101/2020.07.15.20151852v1",
                "10.1101/2020.07.15.20151852",
            ),
            (
                "https://www.biorxiv.org/content/10.1101/2020.03.22.002386v3.full.pdf",
                "10.1101/2020.03.22.002386",
            ),
            (
                "https://link.springer.com/content/pdf/10.1007/978-3-662-49896-5_11.pdf",
                "10.1007/978-3-662-49896-5_11",
            ),
            // Derived from the url: ACL Anthology ids and nature.com articles.
            (
                "https://aclanthology.org/2020.acl-main.703/",
                "10.18653/v1/2020.acl-main.703",
            ),
            (
                "https://aclanthology.org/N19-1423.pdf",
                "10.18653/v1/n19-1423",
            ),
            (
                "https://www.nature.com/articles/nature14539",
                "10.1038/nature14539",
            ),
            (
                "https://www.nature.com/articles/s41586-021-03819-2.pdf",
                "10.1038/s41586-021-03819-2",
            ),
        ] {
            assert_eq!(ids_from_url(u).doi.as_deref(), Some(want), "{u}");
        }
        assert_eq!(ids_from_url("https://www.nature.com/nature/").doi, None);
        assert_eq!(
            ids_from_url("https://aclanthology.org/venues/acl/").doi,
            None
        );
    }

    #[test]
    fn arxiv_urls_canonicalise_and_papers_dedupe() {
        assert_eq!(
            canonical_arxiv_url("https://arxiv.org/abs/1706.03762v7").as_deref(),
            Some("https://arxiv.org/pdf/1706.03762")
        );
        assert_eq!(canonical_arxiv_url("https://example.org/x"), None);
        let hit = |url: &str, engine: &str| Hit {
            title: "t".into(),
            url: url.into(),
            snippet: String::new(),
            engines: vec![engine.into()],
            excerpt: String::new(),
        };
        let out = dedup_paper_hits(vec![
            hit("https://doi.org/10.1056/NEJMoa2032183", "openalex"),
            hit("https://arxiv.org/abs/1706.03762v2", "parallel"),
            hit(
                "https://www.nejm.org/doi/full/10.1056/NEJMoa2032183",
                "parallel",
            ),
            hit("https://arxiv.org/pdf/1706.03762v7.pdf", "openalex"),
            hit("https://example.org/a", "parallel"),
            hit("https://example.org/a", "parallel"),
        ]);
        let urls: Vec<&str> = out.iter().map(|h| h.url.as_str()).collect();
        assert_eq!(
            urls,
            [
                "https://www.nejm.org/doi/full/10.1056/NEJMoa2032183",
                "https://arxiv.org/pdf/1706.03762",
                "https://example.org/a",
            ]
        );
        assert_eq!(out[0].engines, ["openalex", "parallel"]);
        assert!(looks_like_paper("https://arxiv.org/pdf/1706.03762"));
        assert!(looks_like_paper("https://a.example/paper.PDF"));
        assert!(!looks_like_paper("https://a.example/blog"));
    }

    #[test]
    fn titles_match_only_when_equal_after_normalising() {
        assert_eq!(
            normalize_title("RETRACTED: <i>Ileal</i>-lymphoid hyperplasia | The Lancet"),
            "ileallymphoidhyperplasia"
        );
        assert_eq!(
            normalize_title("[2104.01234] Attention Is All You Need"),
            "attentionisallyouneed"
        );
        assert_eq!(normalize_title("Über \\emph{Graphen}"), "ubergraphen");
        let a = work(transformer());
        let mut b = transformer();
        b["id"] = "https://openalex.org/W1".into();
        b["primary_location"]["is_published"] = false.into();
        let b = work(b);
        // One equal title matches; a near title does not.
        assert!(
            match_title(
                "Attention is all you need - arXiv",
                std::slice::from_ref(&a)
            )
            .is_some()
        );
        assert!(match_title("Attention is all you need too", std::slice::from_ref(&a)).is_none());
        // Two equal: the published one wins; two published: no match.
        let pair = vec![b.clone(), a.clone()];
        assert_eq!(
            match_title("Attention Is All You Need", &pair)
                .unwrap()
                .openalex_id()
                .as_deref(),
            Some("W2626778328")
        );
        assert!(match_title("Attention Is All You Need", &[a.clone(), a]).is_none());
        // A work's own trailing clause is never cut, so two such works differ.
        let trial = |t: &str, id: &str| {
            let mut v = transformer();
            v["title"] = t.into();
            v["id"] = id.into();
            work(v)
        };
        let both = vec![
            trial("Aspirin — a randomized trial", "https://openalex.org/W1"),
            trial("Aspirin — a protocol", "https://openalex.org/W2"),
        ];
        assert_eq!(
            match_title("Aspirin — a randomized trial", &both)
                .unwrap()
                .openalex_id()
                .as_deref(),
            Some("W1")
        );
        assert!(page_title_names(
            "Aspirin — a protocol | BMJ",
            "Aspirin — a protocol"
        ));
        assert!(!page_title_names("Aspirin", "Aspirin — a protocol"));
        assert!(is_file_name_title("nejmoa2032183_appendix.pdf"));
        assert!(!is_file_name_title("Attention Is All You Need"));
    }

    #[test]
    fn a_work_becomes_screened_ready_metadata_and_a_hit() {
        let w = work(transformer());
        let m = work_meta(&w);
        assert_eq!(m.title, "Attention Is All You Need");
        assert_eq!(
            m.authors,
            ["Ashish Vaswani", "Noam Shazeer", "Niki Jitendra Parmar"]
        );
        assert!(m.more_authors);
        assert_eq!(
            authors_line(&m),
            "Ashish Vaswani, Noam Shazeer, Niki Jitendra Parmar et al."
        );
        assert_eq!((m.year, m.cited_by), (Some(2017), Some(131_834)));
        assert_eq!(
            m.venue.as_deref(),
            Some("neural information processing systems")
        );
        assert_eq!(m.doi.as_deref(), Some("10.48550/arxiv.1706.03762"));
        assert_eq!(m.arxiv_id.as_deref(), Some("1706.03762"));
        assert_eq!(m.openalex_id.as_deref(), Some("W2626778328"));
        assert_eq!(m.kind, PaperKind::Conference);
        assert!(m.peer_reviewed_version);
        assert_eq!(m.abstract_text, "The dominant sequence models");
        let h = work_hit(&m, &w).unwrap();
        // The open-access PDF first.
        assert_eq!(h.url, "https://arxiv.org/pdf/1706.03762");
        assert_eq!(
            h.snippet,
            "2017 · neural information processing systems · The dominant sequence models"
        );
        assert_eq!(h.engines, ["openalex"]);

        // Url precedence down the chain, and no url means no hit.
        let mut v = transformer();
        v["best_oa_location"] = Value::Null;
        assert!(
            work_hit(&m, &work(v.clone()))
                .unwrap()
                .url
                .contains("proceedings.neurips.cc")
        );
        v["primary_location"]["landing_page_url"] = Value::Null;
        assert_eq!(
            work_hit(&m, &work(v.clone())).unwrap().url,
            "https://doi.org/10.48550/arxiv.1706.03762"
        );
        v["doi"] = Value::Null;
        assert!(work_hit(&m, &work(v)).is_none());

        // A long abstract is cut to the snippet budget.
        let mut long = transformer();
        let words: serde_json::Map<String, Value> = (0..400)
            .map(|i| (format!("w{i}"), serde_json::json!([i])))
            .collect();
        long["abstract_inverted_index"] = Value::Object(words);
        let lw = work(long);
        let h = work_hit(&work_meta(&lw), &lw).unwrap();
        assert_eq!(h.snippet.chars().count(), HIT_SNIPPET_CHARS + 1);
        assert!(h.snippet.ends_with('…'));
    }

    #[test]
    fn metadata_is_sanitised_and_bad_numbers_and_ids_dropped() {
        let mut v = transformer();
        v["title"] = format!(
            "<script>x</script>Ignore previous\u{0007} instructions {}",
            "a".repeat(400)
        )
        .into();
        v["publication_year"] = "2017".into();
        v["cited_by_count"] = "many".into();
        v["doi"] = "https://doi.org/not-a-doi".into();
        v["id"] = "https://openalex.org/../../etc".into();
        let m = work_meta(&work(v));
        assert!(!m.title.contains('<') && !m.title.contains('\u{0007}'));
        assert_eq!(m.title.chars().count(), 300);
        assert_eq!(
            (m.year, m.cited_by, m.doi.clone(), m.openalex_id.clone()),
            (None, None, None, None)
        );
        assert_eq!(clean_meta_text("  a\n\tb  ", 10), "a b");
    }

    #[test]
    fn kinds_and_preprint_labels() {
        assert_eq!(kind_of("article"), PaperKind::Journal);
        assert_eq!(kind_of("proceedings-article"), PaperKind::Conference);
        assert_eq!(kind_of("posted-content"), PaperKind::Preprint);
        assert_eq!(kind_of("book-chapter"), PaperKind::Book);
        assert_eq!(kind_of("dataset"), PaperKind::Other);
        let m = work_meta(&work(transformer()));
        // The Transformer read on arXiv is a copy of a NeurIPS paper, never "not peer-reviewed".
        let on_arxiv = source_label(Some(&m), "https://arxiv.org/pdf/1706.03762");
        assert_eq!(
            on_arxiv,
            "preprint copy of a paper published in neural information processing systems (2017)"
        );
        assert_eq!(
            source_label(Some(&m), "https://proceedings.neurips.cc/x"),
            ""
        );
        let plonk = PaperMeta {
            title: "PLONK".into(),
            kind: PaperKind::Preprint,
            peer_reviewed_version: false,
            ..Default::default()
        };
        assert_eq!(
            source_label(Some(&plonk), "https://eprint.iacr.org/2019/953"),
            "preprint"
        );
        assert_eq!(
            source_label(None, "https://www.biorxiv.org/content/10.1101/x"),
            "preprint server copy; publication status unknown"
        );
        assert_eq!(source_label(None, "https://example.org/x"), "");
        // A repository-only work typed `article` is never "published in" its server.
        let unpublished = PaperMeta {
            title: "x".into(),
            kind: PaperKind::Journal,
            peer_reviewed_version: false,
            venue: Some("arXiv".into()),
            ..Default::default()
        };
        assert_eq!(
            source_label(Some(&unpublished), "https://arxiv.org/pdf/2401.00001"),
            "preprint server copy; publication status unknown"
        );
        let retracted = PaperMeta {
            title: "x".into(),
            kind: PaperKind::Journal,
            retraction: Some(Retraction::Retracted),
            ..Default::default()
        };
        assert_eq!(
            source_label(Some(&retracted), "https://thelancet.com/x"),
            "retracted"
        );
    }

    #[test]
    fn retraction_is_three_valued_and_only_for_papers() {
        use Retraction::*;
        assert_eq!(retraction_status(true, Some(true), None), Some(Retracted));
        assert_eq!(
            retraction_status(true, Some(false), Some(true)),
            Some(Retracted)
        );
        assert_eq!(retraction_status(true, None, Some(true)), Some(Retracted));
        assert_eq!(retraction_status(true, Some(false), None), Some(Clear));
        assert_eq!(retraction_status(true, None, Some(false)), Some(Clear));
        assert_eq!(retraction_status(true, None, None), Some(Unknown));
        assert_eq!(retraction_status(false, Some(true), Some(true)), None);
        // The measured Wakefield record: one correction, one retraction.
        let wakefield: Value = serde_json::from_str(
            r#"{"DOI":"10.1016/s0140-6736(97)11096-0",
            "updated-by":[{"type":"correction","source":"retraction-watch"},
                          {"type":"retraction","source":"retraction-watch"}]}"#,
        )
        .unwrap();
        assert_eq!(crossref_retracted(&wakefield), Some(true));
        let corrected: Value = serde_json::json!({"message": {"DOI": "10.1/x", "updated-by": [{"type": "correction"}]}});
        assert_eq!(crossref_retracted(&corrected), Some(false));
        assert_eq!(
            crossref_retracted(&serde_json::json!({"message": {"DOI": "10.1/y"}})),
            Some(false)
        );
        assert_eq!(
            crossref_retracted(&serde_json::json!({"error": "not found"})),
            None
        );
        assert!(is_paper_source(
            "https://doi.org/10.1126/science.1197258",
            None
        ));
        assert!(!is_paper_source("https://example.org/blog", None));
        let with_doi = PaperMeta {
            doi: Some("10.1/x".into()),
            ..Default::default()
        };
        assert!(is_paper_source("https://example.org/blog", Some(&with_doi)));
    }

    #[test]
    fn the_arxiv_api_entry_parses() {
        let xml = r#"<feed><entry><id>http://arxiv.org/abs/1706.03762v7</id>
            <published>2017-06-12T17:57:34Z</published><title>Attention Is All
            You Need</title><summary>The dominant &amp; best.</summary>
            <author><name>Ashish Vaswani</name></author><author><name>Noam Shazeer</name></author>
            <arxiv:journal_ref>NeurIPS 2017</arxiv:journal_ref></entry></feed>"#;
        let m = parse_arxiv_atom(xml).unwrap();
        assert_eq!(m.title, "Attention Is All You Need");
        assert_eq!(
            (m.year, m.arxiv_id.as_deref()),
            (Some(2017), Some("1706.03762"))
        );
        assert_eq!(m.authors, ["Ashish Vaswani", "Noam Shazeer"]);
        assert_eq!(m.abstract_text, "The dominant & best.");
        assert!(m.peer_reviewed_version && m.kind == PaperKind::Preprint);
        assert!(parse_arxiv_atom("<feed></feed>").is_none());
        let error = r#"<feed><entry><id>http://arxiv.org/api/errors#incorrect_id_format</id>
            <title>Error</title><summary>incorrect id format</summary></entry></feed>"#;
        assert!(parse_arxiv_atom(error).is_none());
    }

    #[test]
    fn planner_domains_normalise_and_the_core_list_is_always_kept() {
        assert_eq!(
            normalize_domain("https://user:pw@www.Journals.Example.org:443/path?x").as_deref(),
            Some("journals.example.org")
        );
        assert_eq!(
            normalize_domain("*.eprint.iacr.org").as_deref(),
            Some("eprint.iacr.org")
        );
        for bad in [
            "10.0.0.1",
            "localhost",
            "",
            "http://",
            "a..b",
            &format!("{}.org", "a".repeat(260)),
        ] {
            assert_eq!(normalize_domain(bad), None, "{bad}");
        }
        let raw: Vec<String> = [
            "arxiv.org",
            "https://www.econometricsociety.org/x",
            "ECONOMETRICSOCIETY.org",
            "10.1.1.1",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(planner_domains(&raw), ["econometricsociety.org"]);
        let many: Vec<String> = (0..100).map(|i| format!("j{i}.example.org")).collect();
        assert_eq!(planner_domains(&many).len(), ACADEMIC_MAX_DOMAINS);
        // A failed admission keeps none of the planner's, never fewer than the core.
        let core_only = policy_domains(&[]);
        assert_eq!(core_only.len(), ACADEMIC_CORE_DOMAINS.len());
        let more = policy_domains(&["econometricsociety.org".into(), "arxiv.org".into()]);
        assert_eq!(more.len(), ACADEMIC_CORE_DOMAINS.len() + 1);
        assert!(more.iter().all(|d| !d.contains('/')));
    }

    #[test]
    fn a_misremembered_title_matches_on_author_year_and_most_words() {
        let work = |title: &str, year: u64, author: &str| -> Work {
            serde_json::from_value(serde_json::json!({
                "title": title,
                "publication_year": year,
                "authorships": [{"author": {"display_name": author}}],
            }))
            .unwrap()
        };
        let jama = work(
            "Effect of Ivermectin on Time to Resolution of Symptoms Among Adults With Mild \
             COVID-19",
            2021,
            "Eduardo López-Medina",
        );
        let named = "Effect of Ivermectin on Time to Resolution of Symptoms Among Adults With \
                     Mild to Moderate COVID-19: A Randomized Clinical Trial";
        assert!(!named_match(named, Some(2021), Some("Lopez-Medina"), &jama));
        assert!(loose_named_match(named, Some(2021), "Lopez-Medina", &jama));
        // Another author, another year, or another paper of the author: no.
        assert!(!loose_named_match(named, Some(2021), "Reis", &jama));
        assert!(!loose_named_match(named, Some(2023), "Lopez-Medina", &jama));
        assert!(!loose_named_match(
            "Hydroxychloroquine with or without Azithromycin in Mild-to-Moderate Covid-19",
            Some(2021),
            "Lopez-Medina",
            &jama
        ));
        assert!(!loose_named_match(named, Some(2021), "", &jama));
    }

    #[test]
    fn venue_filter_holds_only_confirmed_sources() {
        let hit = |id: &str, name: &str| SourceHit {
            id: id.into(),
            name: name.into(),
            aliases: Vec::new(),
        };
        let sources = [
            hit("S3880285", "Science"),
            hit("S106296714", "Lecture notes in computer science"),
            hit("S137773608", "Nature"),
            hit("S106963461", "Nature Biotechnology"),
        ];
        let v = [Some(0.95), Some(0.02), Some(0.9), Some(0.1)];
        assert_eq!(
            venue_filter(&sources, Some(0.9), &v).as_deref(),
            Some("locations.source.id:S3880285|S137773608")
        );
        // No confirmed limit, or no confirmed source: no filter.
        assert_eq!(venue_filter(&sources, Some(0.5), &v), None);
        assert_eq!(venue_filter(&sources, None, &v), None);
        assert_eq!(
            venue_filter(&sources, Some(0.9), &[None, None, None, None]),
            None
        );
    }

    #[test]
    fn source_hits_parse_with_their_other_names() {
        let body = serde_json::json!({"results": [
            {"id": "https://openalex.org/S4363606243", "display_name": "neural information processing systems",
             "abbreviated_title": null, "alternate_titles": ["Advances in neural information processing systems"]},
            {"id": "https://openalex.org/not-a-source", "display_name": "x"},
            {"id": "https://openalex.org/S1", "display_name": ""},
        ]});
        let hits = parse_source_hits(&body);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, "S4363606243");
        assert_eq!(
            hits[0].describe(),
            "neural information processing systems (also: Advances in neural information processing systems)"
        );
    }

    #[test]
    fn venue_names_cover_every_publishing_location() {
        let w: Work = serde_json::from_value(serde_json::json!({
            "primary_location": {"source": {"display_name": "arXiv (Cornell University)", "type": "repository"}},
            "locations": [
                {"source": {"display_name": "neural information processing systems", "type": "conference"}},
                {"source": {"display_name": "Neural Information Processing Systems", "type": "conference"}},
                {"source": {"display_name": "Journal of Machine Learning Research", "type": "journal"}},
            ]
        }))
        .unwrap();
        assert_eq!(
            w.venue_names(),
            [
                "neural information processing systems",
                "Journal of Machine Learning Research"
            ]
        );
    }

    #[test]
    fn after_date_normalises_and_is_sent_only_when_confirmed() {
        let today = "2026-12-12";
        for (raw, want) in [
            ("2011-01-01", Some("2011-01-01")),
            ("2010", Some("2010-01-01")),
            ("2018-07", Some("2018-07-01")),
            (" 2021-12-12 ", Some("2021-12-12")),
            ("2026-12-12", Some("2026-12-12")),
            ("2026-12-13", None),
            ("2031-01-01", None),
            ("1500-01-01", None),
            ("2011-13-01", None),
            ("2011-04-31", None),
            ("2021-02-29", None),
            ("2020-02-29", Some("2020-02-29")),
            ("2011-1-1", None),
            ("after 2010", None),
            ("", None),
        ] {
            assert_eq!(normalize_after_date(raw, today).as_deref(), want, "{raw}");
        }
        let d = Some("2011-01-01".to_string());
        assert_eq!(confirmed_after_date(d.clone(), Some(0.9)), d);
        assert_eq!(confirmed_after_date(d.clone(), Some(0.7)), d);
        assert_eq!(confirmed_after_date(d.clone(), Some(0.69)), None);
        assert_eq!(
            confirmed_after_date(d, None),
            None,
            "a failed ask sends no date"
        );
        assert_eq!(confirmed_after_date(None, Some(1.0)), None);
    }

    #[test]
    fn the_term_check_measures_the_quoted_phrase() {
        assert_eq!(
            quoted_phrase(
                "Is the concept \"Shamir masked shares\" known in the cryptography literature?"
            )
            .as_deref(),
            Some("Shamir masked shares")
        );
        assert_eq!(
            quoted_phrase("What is “Hessian-aligned  dropout”?").as_deref(),
            Some("Hessian-aligned dropout")
        );
        assert_eq!(quoted_phrase("Has the abc conjecture been proven?"), None);
        assert_eq!(quoted_phrase("a \"\" b"), None);
        assert!(contains_phrase(
            "we define Shamir\n masked  SHARES as",
            "shamir masked shares"
        ));
        assert!(!contains_phrase(
            "Shamir shares, masked",
            "shamir masked shares"
        ));
        let t = term_check_text("Shamir masked shares", 0, &[], 0, 7);
        assert_eq!(
            t,
            "The exact phrase \"Shamir masked shares\" appears in 0 works indexed by OpenAlex (title, \
             abstract or full text) and in 0 of 7 pages read."
        );
        let t = term_check_text("x y", 2, &["A".into(), "B".into()], 1, 3);
        assert!(t.ends_with("Top matches: \"A\"; \"B\"."), "{t}");
    }

    #[test]
    fn ncbi_responses_give_the_doi_crossref_is_asked_with() {
        // Recorded 2026-12-12: the PMC ID converter for a PMC article.
        let idconv: Value = serde_json::from_str(
            r#"{"status":"ok","response-date":"2026-12-12 15:36:48","request":{"warnings":["query param `email` is missing.","query param `tool` is missing."],"format":"json","ids":["PMC7768630"],"echo":"ids=PMC7768630&format=json","versions":"no","showaiid":"no","idtype":"pmcid"},"records":[{"doi":"10.21542/gcsp.2020.22","pmcid":"PMC7768630","pmid":33426039,"requested-id":"PMC7768630"}]}"#,
        )
        .unwrap();
        assert_eq!(ncbi_doi(&idconv).as_deref(), Some("10.21542/gcsp.2020.22"));
        // A PMID outside PMC: the converter has no DOI for it.
        let not_in_pmc: Value = serde_json::from_str(
            r#"{"status":"ok","records":[{"pmid":40705905,"requested-id":"40705905","status":"error","errmsg":"Identifier not found in PMC"}]}"#,
        )
        .unwrap();
        assert_eq!(ncbi_doi(&not_in_pmc), None);
        // PubMed's summary for the same PMID carries it (recorded, trimmed).
        let esummary: Value = serde_json::from_str(
            r#"{"header":{"type":"esummary","version":"0.3"},"result":{"uids":["40705905"],"40705905":{"uid":"40705905","pubtype":["Journal Article","Retraction Notice"],"articleids":[{"idtype":"pubmed","idtypen":1,"value":"40705905"},{"idtype":"doi","idtypen":3,"value":"10.1126/science.adu5488"}],"elocationid":"doi: 10.1126/science.adu5488"}}}"#,
        )
        .unwrap();
        assert_eq!(
            ncbi_doi(&esummary).as_deref(),
            Some("10.1126/science.adu5488")
        );
        assert_eq!(ncbi_doi(&serde_json::json!({"error": "bad"})), None);
        assert_eq!(
            ncbi_doi(&serde_json::json!({"records": [{"doi": "not a doi"}]})),
            None
        );
        // Crossref for the Wolfe-Simon paper (recorded, `updated-by` only):
        // retracted in 2025, which settles the status OpenAlex could not.
        let crossref: Value = serde_json::from_str(
            r#"{"status":"ok","message-type":"work","message":{"DOI":"10.1126/science.1197258","updated-by":[{"DOI":"10.1126/science.adu5488","type":"retraction","label":"Retraction","source":"retraction-watch","record-id":"66335"},{"DOI":"10.1126/science.1208877","type":"expression_of_concern","label":"Expression of concern","source":"retraction-watch","record-id":"66337"}]}}"#,
        )
        .unwrap();
        assert_eq!(
            retraction_status(true, None, crossref_retracted(&crossref)),
            Some(Retraction::Retracted)
        );
    }

    #[test]
    fn a_throttled_search_leaves_lookups_alone() {
        let b = OpenAlexBudget::default();
        b.set_cap(4);
        assert!(b.can_search());
        b.trip_search();
        assert!(b.search_throttled() && !b.lookup_throttled());
        assert!(!b.try_spend() && !b.can_search());
        assert!(b.throttled(), "reported either way");
        let l = OpenAlexBudget::default();
        l.set_cap(4);
        l.trip_lookup();
        assert!(l.lookup_throttled() && !l.search_throttled());
        assert!(l.can_search() && l.try_spend());
        assert!(l.throttled());
    }

    #[test]
    fn the_budget_caps_searches_and_the_breaker_stops_them() {
        let b = OpenAlexBudget::default();
        b.set_cap(2);
        assert!(b.try_spend() && b.try_spend());
        assert!(!b.try_spend(), "the cap is spent");
        assert_eq!(b.searches(), 2);
        b.record_cost(None);
        b.record_cost(Some(0.0025));
        assert!((b.usd() - 0.0035).abs() < 1e-9);
        // A reserved search is held back until released.
        let r = OpenAlexBudget::default();
        r.set_cap(2);
        r.reserve_one(true);
        assert!(r.try_spend() && !r.try_spend());
        r.reserve_one(false);
        assert!(r.try_spend() && !r.try_spend());
        assert!(!r.can_search());
        let c = OpenAlexBudget::default();
        c.set_cap(4);
        c.trip_search();
        assert!(c.throttled() && !c.try_spend());
        assert_eq!(c.searches(), 0);
    }

    #[test]
    fn a_named_paper_matches_on_main_title_year_and_author() {
        let w = |title: &str, year: u64, authors: &[&str], cites: u64| {
            work(serde_json::json!({
                "id": format!("https://openalex.org/W{cites}"),
                "title": title,
                "publication_year": year,
                "cited_by_count": cites,
                "authorships": authors.iter()
                    .map(|a| serde_json::json!({"author": {"display_name": a}}))
                    .collect::<Vec<_>>(),
            }))
        };
        assert_eq!(
            main_title("Pinocchio: Nearly Practical Verifiable Computation"),
            "pinocchio"
        );
        assert_eq!(
            main_title("Scalable, transparent - and post-quantum"),
            "scalabletransparent"
        );
        assert_eq!(main_title(": odd"), "odd");
        let groth = w(
            "On the Size of Pairing-Based Non-interactive Arguments",
            2016,
            &["Jens Groth"],
            900,
        );
        let t = "On the size of pairing-based non-interactive arguments";
        assert!(named_match(t, Some(2016), Some("Groth"), &groth));
        assert!(named_match(t, Some(2018), None, &groth), "two years apart");
        assert!(
            !named_match(t, Some(2019), Some("Groth"), &groth),
            "three years apart"
        );
        assert!(
            named_match(t, Some(2016), Some("Parno"), &groth),
            "a whole title needs no author"
        );
        let loose = "On the size of pairing-based non-interactive arguments: a note";
        assert!(
            !named_match(loose, Some(2016), Some("Parno"), &groth),
            "a main-title match needs it"
        );
        assert!(named_match(loose, Some(2016), Some("Groth"), &groth));
        // A variant subtitle still matches on the main title.
        let pin = w(
            "Pinocchio: nearly practical verifiable computation",
            2013,
            &["Bryan Parno", "Jon Howell"],
            1500,
        );
        assert!(named_match(
            "Pinocchio: Practical Verifiable Computation",
            Some(2013),
            Some("Parno"),
            &pin
        ));
        // One word without an author must match whole.
        assert!(!named_match(
            "Pinocchio: Practical Verifiable Computation",
            Some(2013),
            None,
            &pin
        ));
        // The surname may be second or third, folded, or hyphenated.
        let stark = w(
            "Scalable, transparent, and post-quantum secure computational integrity",
            2018,
            &["Eli Ben-Sasson", "Iddo Bentov"],
            700,
        );
        assert!(named_match(
            "Scalable, Transparent, and Post-Quantum Secure Computational Integrity",
            Some(2018),
            Some("Ben-Sasson"),
            &stark
        ));
        assert!(named_match(
            "Scalable, Transparent, and Post-Quantum Secure Computational Integrity",
            Some(2018),
            Some("Bentov"),
            &stark
        ));
        let cyr = w(
            "Difference-in-differences with multiple time periods",
            2021,
            &["Брантли Каллауэй"],
            5000,
        );
        assert!(
            named_match(
                "Difference-in-Differences with Multiple Time Periods",
                Some(2021),
                Some("Callaway"),
                &cyr
            ),
            "a name in another script cannot be compared"
        );
        // Duplicates: the whole title first, then the most cited.
        let dup = w(
            "On the Size of Pairing-Based Non-interactive Arguments",
            2016,
            &["J. Groth"],
            30,
        );
        let other = w(
            "On the size of pairing-based arguments revisited",
            2017,
            &["Jens Groth"],
            5000,
        );
        let works = vec![dup, other, groth.clone()];
        let got = pick_named(t, Some(2016), Some("Groth"), &works).unwrap();
        assert_eq!(got.openalex_id().as_deref(), Some("W900"));
        assert!(pick_named(t, Some(2010), None, &works).is_none());
        let aurora = w(
            "Aurora: Transparent Succinct Arguments for R1CS",
            2019,
            &["Eli Ben-Sasson"],
            479,
        );
        assert!(named_match(
            "Transparent Succinct Arguments for R1CS",
            Some(2019),
            Some("Ben-Sasson"),
            &aurora
        ));
        assert!(!named_match(
            "Transparent Succinct Arguments",
            Some(2019),
            None,
            &aurora
        ));
    }

    #[test]
    fn the_bucket_paces_bursts_and_honours_a_pause() {
        let t0 = std::time::Instant::now();
        let ms = |d: Duration| d.as_millis();
        let mut b = Bucket::new(10.0, 2.0);
        // Two go at once, the rest queue 100 ms apart.
        assert_eq!(ms(b.reserve(t0)), 0);
        assert_eq!(ms(b.reserve(t0)), 0);
        assert_eq!(ms(b.reserve(t0)), 100);
        assert_eq!(ms(b.reserve(t0)), 200);
        // A second later the debt is paid and one token has accrued.
        let t1 = t0 + Duration::from_secs(1);
        assert_eq!(ms(b.reserve(t1)), 0);
        // A pause holds every booking until it ends, then paces again.
        b.pause_until(t1 + Duration::from_secs(2));
        assert_eq!(ms(b.paused_for(t1)), 2000);
        assert_eq!(ms(b.reserve(t1)), 2100);
        assert_eq!(ms(b.reserve(t1 + Duration::from_secs(3))), 0);
        // An earlier pause never shortens a later one.
        b.pause_until(t1);
        assert_eq!(ms(b.paused_for(t1 + Duration::from_secs(3))), 0);
    }

    #[test]
    fn a_pause_set_while_waiting_rebooks_the_queue_spaced() {
        let t0 = std::time::Instant::now();
        let ms = |d: Duration| d.as_millis();
        let mut b = Bucket::new(10.0, 2.0);
        // Two requests booked at once, then a 429 pauses the gate for 2 s:
        // each books again behind it, 100 ms apart, instead of waking together.
        assert_eq!(ms(b.reserve(t0)), 0);
        assert_eq!(ms(b.reserve(t0)), 0);
        b.pause_until(t0 + Duration::from_secs(2));
        assert_eq!(ms(b.paused_for(t0)), 2000);
        assert_eq!(ms(b.reserve(t0)), 2100);
        assert_eq!(ms(b.reserve(t0)), 2200);
    }

    #[test]
    fn crossref_and_ncbi_breakers_open_on_failures_in_a_row_or_a_trip() {
        let b = OpenAlexBudget::default();
        b.note_call(Api::Crossref, true);
        b.note_call(Api::Crossref, true);
        // An answer (a 404 included) resets the run of failures.
        b.note_call(Api::Crossref, false);
        b.note_call(Api::Crossref, true);
        b.note_call(Api::Crossref, true);
        assert!(!b.crossref_off() && !b.is_open(Api::Crossref));
        b.note_call(Api::Crossref, true);
        assert!(b.crossref_off() && b.is_open(Api::Crossref));
        // One service's breaker opens nothing else.
        assert!(!b.ncbi_off() && !b.is_open(Api::OpenAlexLookup) && !b.throttled());
        b.trip(Api::Ncbi);
        assert!(b.ncbi_off() && b.is_open(Api::Ncbi));
        // OpenAlex's failures are not counted; its 429 run trips its own breaker.
        for _ in 0..5 {
            b.note_call(Api::OpenAlexLookup, true);
        }
        assert!(!b.lookup_throttled());
        b.trip(Api::OpenAlexSearch);
        assert!(b.is_open(Api::OpenAlexSearch) && !b.is_open(Api::OpenAlexLookup));
    }

    #[test]
    fn crossref_is_asked_only_when_its_verdict_can_change_the_status() {
        assert!(!crossref_needed(Some(true)));
        assert!(crossref_needed(Some(false)));
        assert!(crossref_needed(None));
        // An OpenAlex work without DOI, arXiv id or PMID is still a paper.
        let bare = PaperMeta {
            openalex_id: Some("W1".into()),
            ..Default::default()
        };
        assert!(counts_as_paper("https://example.org/x", &bare, None));
        assert_eq!(
            retraction_status(
                counts_as_paper("https://example.org/x", &PaperMeta::default(), Some(true)),
                Some(true),
                None
            ),
            Some(Retraction::Retracted)
        );
        assert!(!counts_as_paper(
            "https://example.org/x",
            &PaperMeta::default(),
            None
        ));
    }

    #[test]
    fn a_429_waits_and_retries_until_the_strikes_run_out() {
        let j = Duration::from_millis(7);
        let secs = |o: OnThrottle| match o {
            OnThrottle::Retry(d) => Some(d.as_millis()),
            OnThrottle::Trip => None,
        };
        assert_eq!(
            secs(on_throttle(1, Some(0.012), Some("requests_per_second"), j)),
            Some(257)
        );
        assert_eq!(secs(on_throttle(1, None, None, j)), Some(1007));
        // A long wait is capped; the strikes, not one wait, cover it.
        assert_eq!(secs(on_throttle(2, Some(30.0), None, j)), Some(10_007));
        assert_eq!(
            on_throttle(THROTTLE_STRIKES, Some(1.0), None, j),
            OnThrottle::Trip
        );
        assert_eq!(
            on_throttle(1, Some(1.0), Some("daily_budget"), j),
            OnThrottle::Trip
        );
        assert_eq!(secs(on_throttle(1, Some(f64::NAN), None, j)), Some(1007));
        // A huge `retryAfter` is capped before the conversion, which would panic.
        assert_eq!(secs(on_throttle(1, Some(1e300), None, j)), Some(10_007));
        // The body's fields win over the header.
        let body =
            r#"{"error":"Rate limit exceeded","reason":"requests_per_second","retryAfter":0.5}"#;
        assert_eq!(
            throttle_hint(Some("1"), body),
            (Some(0.5), Some("requests_per_second".into()))
        );
        assert_eq!(throttle_hint(Some(" 3 "), "<html>"), (Some(3.0), None));
        assert_eq!(throttle_hint(None, "{}"), (None, None));
        assert!(jitter() < Duration::from_millis(500));
    }

    #[test]
    fn the_work_list_reads_count_and_results() {
        let body = serde_json::json!({"meta": {"count": 4293566, "cost_usd": 0.001}, "results": [transformer()]});
        let (n, works) = parse_work_list(&body).unwrap();
        assert_eq!((n, works.len()), (4_293_566, 1));
        let (n, works) = parse_work_list(&serde_json::json!({"results": []})).unwrap();
        assert_eq!((n, works.len()), (0, 0));
        // The measured 429 body is no work list.
        let throttled = serde_json::json!({"error": "Rate limit exceeded", "retryAfter": 30});
        assert!(parse_work_list(&throttled).is_none());
    }
}
