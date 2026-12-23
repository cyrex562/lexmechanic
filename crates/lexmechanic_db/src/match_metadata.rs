//! The "Match metadata" job (tranche 36): propose better titles, authors,
//! publishers, dates, series and languages for books whose metadata is junk,
//! from what their file names say and from what the online catalogs know about
//! their ISBN. Everything goes to the review queue ([`crate::proposals`]);
//! nothing is written to a book unless the caller asked for auto-accept.
//!
//! # Two sources
//!
//! - **`filename`**: [`crate::filename_metadata::parse`] on the book's file name
//!   and folders. Scores are 0.6 at most.
//! - **`catalog`**: for a book with an ISBN (on the book, or in a pending
//!   `identifiers:isbn` proposal from "Find ISBNs"), Open Library, then Google
//!   Books ([`catalog`]). Proposal sources are `catalog:openlibrary` and
//!   `catalog:google`.
//!
//! # Which fields, and when
//!
//! `only_junk` (the default) limits the **filename** source to books whose
//! title or author is junk ([`crate::junk_metadata`], a title that is just the
//! file name, no author or `Unknown`), and within such a book to the fields
//! that are junk or empty. The **catalog** source looks up every book with an
//! ISBN; a catalog value is proposed when it differs from the book's and the
//! book's value is junk or empty, **or** the catalog's score is High (0.8) and
//! agrees with the book's own name (so a good value is replaced only by
//! something that is very probably better).
//!
//! # Scoring (beets-style: evidence adds up, disagreement subtracts)
//!
//! A catalog value starts from how much the ISBN is trusted: an ISBN already on
//! the book is full strength, one from a pending proposal counts at that
//! proposal's own score (the text-harvest score carries through). That gives
//! 0.45 to 0.75. Then the catalog's title is compared with the book's current
//! title and its file names ([`crate::dedupe::title_keys`], so subtitles,
//! articles and editions do not matter):
//!
//! - they agree (similarity 0.5 or more): up to +0.2, so an ISBN that checks out
//!   against the file name reaches High;
//! - they disagree (under 0.2) while there *is* something to compare with: the
//!   score is cut to 45%. A catalog title sharing nothing with the file name
//!   usually means a wrong ISBN, such as one from a bibliography;
//! - nothing to compare with (junk title, junk file name): no change.
//!
//! Fields the catalog is less sure of are discounted: languages 0.9, publisher
//! 0.8 (an edition's, not necessarily this one's), publication date 0.75 (Open
//! Library gives the first edition's year). Those two can therefore fill an
//! empty field but never replace one that has a value. A guess from the file name alone
//! never exceeds 0.6. The catalog gives no series, so none is proposed from it.
//!
//! # Several sources for one field
//!
//! One pending proposal per `(book, field)`. When sources disagree the higher
//! score wins and the others are kept as `alternatives` in its evidence (the
//! reviewer can pick one); when they agree on the value the score gets +0.1 and
//! `agreed_with` lists them. A pending proposal from an earlier run is treated
//! the same way: a newer, lower-scoring value is added to *its* alternatives
//! instead of replacing it.
//!
//! # Evidence
//!
//! `{source, matched_on, why, alternatives, ..}` and for the catalog also
//! `{isbn, isbn_origin, catalog_title, distance}` (`distance` is 1 minus the
//! title similarity, absent when nothing was compared), so the Review row shows
//! *why*.
//!
//! # Resuming
//!
//! Like [`crate::find_isbns`]: a book each source has finished with is
//! remembered in the sidecar and skipped next time (`rescan` forgets that). A
//! book the catalog could not be asked about (quota used up, no network) is
//! **not** remembered, so the next run tries it again, and a book with no ISBN
//! yet is looked at again next time too, because "Find ISBNs" may have found one.
//!
//! Lexmechanic-specific: calibre has no equivalent.

pub mod catalog;

use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::Result;
use serde::Serialize;
use serde_json::{json, Value};

use crate::cache::Cache;
use crate::filename_metadata::{self, name_key, words_key};
use crate::junk_metadata::is_junk_title;
use crate::proposals::{self, canon, NewProposal, Proposal, ProposalStore, Selection};
use crate::scan_pipeline::{JobControl, PipelineOptions};
use catalog::{Answer, CatalogClient, CatalogConfig, CatalogStats};

/// The job's names in the store's `examined` table.
pub const JOB_FILENAME: &str = "match-metadata:filename";
pub const JOB_CATALOG: &str = "match-metadata:catalog";
/// The `source` of proposals made from file names.
pub const SOURCE_FILENAME: &str = "filename";
/// Auto-accept needs this much of a lead over the next candidate for the field.
pub const AUTO_ACCEPT_GAP: f32 = crate::find_isbns::AUTO_ACCEPT_GAP;
/// A score at or above this is High: enough to replace a value that is not junk.
pub const HIGH: f32 = 0.8;
/// Books per batch when the catalog is on (a lookup is a second of waiting).
const CATALOG_BATCH: usize = 25;
/// Alternatives kept on a proposal's evidence.
const MAX_ALTERNATIVES: usize = 4;

#[derive(Debug, Clone)]
pub struct MatchMetadataOptions {
    /// Only these books; `None` is the whole library.
    pub book_ids: Option<Vec<i32>>,
    /// Guess from file names and folders.
    pub filename: bool,
    /// Look up ISBNs in the catalogs.
    pub catalog: bool,
    /// Limit filename guesses to books whose title or author is junk.
    pub only_junk: bool,
    /// Auto-accept proposals scoring at least this, with a clear lead.
    pub auto_accept_above: Option<f32>,
    /// Look at books a previous run finished with, too.
    pub rescan: bool,
    /// The `filename_pattern` preference (see [`filename_metadata`]); `None` or the default is ignored.
    pub filename_pattern: Option<String>,
    pub catalog_config: CatalogConfig,
}

impl Default for MatchMetadataOptions {
    fn default() -> Self {
        MatchMetadataOptions { book_ids: None, filename: true, catalog: true, only_junk: true, auto_accept_above: None, rescan: false, filename_pattern: None, catalog_config: CatalogConfig::default() }
    }
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct MatchMetadataReport {
    pub run_id: String,
    /// Books in scope.
    pub in_scope: usize,
    /// Skipped because an earlier run finished with them.
    pub already_examined: usize,
    /// Books looked at this run.
    pub examined: usize,
    /// Proposals recorded.
    pub proposed: usize,
    /// Of those, accepted by the auto-accept threshold.
    pub auto_accepted: usize,
    /// Recorded per source.
    pub by_source: BTreeMap<String, usize>,
    /// Already pending (same value) or rejected before.
    pub not_proposed_again: usize,
    /// A pending proposal from an earlier run scored higher; this run's value became its alternative.
    pub kept_existing: usize,
    /// Left out by `only_junk`: neither title nor author is junk.
    pub skipped_not_junk: usize,
    /// Filename source: the name says nothing usable.
    pub no_guess: usize,
    /// Catalog source: no ISBN to look up.
    pub no_isbn: usize,
    pub catalog: CatalogStats,
    pub cancelled: bool,
}

/// A book as the job sees it.
#[derive(Debug, Clone, Default)]
pub struct BookView {
    pub id: i32,
    pub title: String,
    pub authors: Vec<String>,
    pub publisher: Option<String>,
    /// `None` when the book has no publication date.
    pub pubdate: Option<String>,
    pub series: Option<String>,
    pub languages: Vec<String>,
    pub isbns: Vec<String>,
    /// Paths of its files relative to the library, `folder/name.ext`.
    pub files: Vec<String>,
}

impl BookView {
    fn stems(&self) -> Vec<String> {
        self.files.iter().map(|f| f.rsplit(['/', '\\']).next().unwrap_or(f).to_string()).collect()
    }

    /// The title is junk, or is just the file name.
    pub fn title_is_junk(&self) -> bool {
        if is_junk_title(&self.title) {
            return true;
        }
        let mine = crate::retitle::humanize_stem(&self.title).to_lowercase();
        self.stems().iter().any(|s| crate::retitle::humanize_stem(s).to_lowercase() == mine)
    }

    /// No author, or only placeholders.
    pub fn author_is_junk(&self) -> bool {
        self.authors.iter().all(|a| crate::dedupe::is_unknown_author(a))
    }

    fn current(&self, field: &str) -> Value {
        match field {
            "title" => Value::String(self.title.clone()),
            "authors" => Value::Array(self.authors.iter().cloned().map(Value::String).collect()),
            "publisher" => self.publisher.clone().map_or(Value::Null, Value::String),
            "pubdate" => self.pubdate.clone().map_or(Value::Null, Value::String),
            "series" => self.series.clone().map_or(Value::Null, Value::String),
            "languages" => Value::Array(self.languages.iter().cloned().map(Value::String).collect()),
            _ => Value::Null,
        }
    }

    /// Whether `field` is empty or junk, so a guess may fill it without `only_junk` objecting.
    fn field_is_bad(&self, field: &str) -> bool {
        match field {
            "title" => self.title_is_junk(),
            "authors" => self.author_is_junk(),
            "publisher" => self.publisher.is_none(),
            "pubdate" => self.pubdate.is_none(),
            "series" => self.series.is_none(),
            "languages" => self.languages.is_empty(),
            _ => false,
        }
    }
}

/// `isbn` as 10 or 13 digits if its check digit is right.
pub fn valid_isbn(raw: &str) -> Option<String> {
    let s: String = raw.chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_uppercase();
    let digits: Vec<u32> = s.chars().map(|c| if c == 'X' { 10 } else { c.to_digit(10).unwrap_or(99) }).collect();
    match digits.len() {
        13 if digits.iter().all(|d| *d < 10) => {
            let sum: u32 = digits.iter().enumerate().map(|(i, d)| if i % 2 == 0 { *d } else { d * 3 }).sum();
            (sum % 10 == 0).then_some(s)
        }
        10 if digits[..9].iter().all(|d| *d < 10) && digits[9] <= 10 => {
            let sum: u32 = digits.iter().enumerate().map(|(i, d)| d * (10 - i as u32)).sum();
            (sum % 11 == 0).then_some(s)
        }
        _ => None,
    }
}

/// How alike two titles are, 0..1, or `None` when either carries no information
/// (see [`crate::dedupe::title_keys`]). 1.0 for the same title once articles,
/// punctuation, editions and brackets are ignored; 0.9 when one is the other
/// without its subtitle; otherwise the share of words they have in common.
pub fn title_similarity(a: &str, b: &str) -> Option<f32> {
    let (ka, kb) = (crate::dedupe::title_keys(a)?, crate::dedupe::title_keys(b)?);
    if ka.exact == kb.exact || ka.core == kb.core {
        return Some(1.0);
    }
    let (sa, sb) = (ka.short.clone().unwrap_or_else(|| ka.core.clone()), kb.short.clone().unwrap_or_else(|| kb.core.clone()));
    if sa == kb.core || sb == ka.core || sa == sb {
        return Some(0.9);
    }
    let words = |s: &str| -> HashSet<String> { s.split(' ').filter(|w| w.chars().count() > 1).map(str::to_string).collect() };
    let (wa, wb) = (words(&ka.core), words(&kb.core));
    let common = wa.intersection(&wb).count() as f32;
    if wa.is_empty() || wb.is_empty() {
        return Some(0.0);
    }
    let jaccard = common / wa.union(&wb).count() as f32;
    // One title inside the other: a file name that also carries the author.
    let contained = common / wa.len().min(wb.len()) as f32 * 0.85;
    Some(jaccard.max(contained))
}

/// What the book's own name says, to check a catalog title against: its title
/// and the file names, with the junk left out.
fn reference_titles(book: &BookView) -> Vec<String> {
    let mut out = Vec::new();
    if !book.title_is_junk() {
        out.push(book.title.clone());
    }
    for stem in book.stems() {
        let stem = crate::retitle::humanize_stem(&crate::retitle::strip_author_suffix(&stem, &book.authors));
        if !stem.is_empty() && !filename_metadata::is_junk_stem(&stem) && crate::retitle::looks_like_title(&stem) {
            out.push(stem);
        }
    }
    out
}

/// The best agreement between `catalog_title` and what the book's name says, and
/// what it was compared with; `None` when there is nothing to compare with.
fn agreement(book: &BookView, catalog_title: &str) -> Option<(f32, String)> {
    reference_titles(book).into_iter().filter_map(|r| title_similarity(catalog_title, &r).map(|s| (s, r))).max_by(|a, b| a.0.total_cmp(&b.0))
}

/// The score of a catalog value for a book, and the sentence that says why.
///
/// `strength` is how far the ISBN is trusted (0..1); `similarity` the catalog
/// title's agreement with the book's name, if there is one to compare with.
pub fn catalog_score(strength: f32, similarity: Option<f32>) -> (f32, &'static str) {
    let base = 0.45 + 0.3 * strength.clamp(0.0, 1.0);
    match similarity {
        Some(s) if s >= 0.5 => ((base + 0.2 * s).min(0.98), "the catalog title agrees with this book's title or file name"),
        Some(s) if s < 0.2 => (base * 0.45, "the catalog title shares nothing with this book's title or file name: the ISBN may belong to another book"),
        Some(_) => (base, "the catalog title partly matches this book's title or file name"),
        None => (base, "nothing in this book's name to check the catalog title against"),
    }
}

/// An ISBN and how far to trust it.
struct IsbnEvidence {
    isbn: String,
    origin: &'static str,
    strength: f32,
}

fn isbn_for(book: &BookView, pending: &HashMap<(i32, String), Proposal>) -> Option<IsbnEvidence> {
    if let Some(isbn) = book.isbns.iter().find_map(|i| valid_isbn(i)) {
        return Some(IsbnEvidence { isbn, origin: "book", strength: 1.0 });
    }
    let p = pending.get(&(book.id, "identifiers:isbn".to_string()))?;
    let isbn = valid_isbn(p.new_value.as_str()?)?;
    Some(IsbnEvidence { isbn, origin: "pending proposal", strength: p.score as f32 })
}

/// A value one source proposes for one field of one book.
#[derive(Debug, Clone)]
struct Cand {
    field: String,
    value: Value,
    score: f32,
    source: String,
    /// The evidence object, without `alternatives` and `agreed_with`.
    evidence: Value,
}

fn pubdate_iso(raw: &str) -> Option<String> {
    let c = regex::Regex::new(r"^(\d{4})(?:-(\d{2}))?(?:-(\d{2}))?").ok()?.captures(raw.trim())?;
    let year: i32 = c[1].parse().ok()?;
    let month: u32 = c.get(2).and_then(|m| m.as_str().parse().ok()).unwrap_or(1);
    let day: u32 = c.get(3).and_then(|m| m.as_str().parse().ok()).unwrap_or(1);
    if !(1000..=2100).contains(&year) {
        return None;
    }
    let date = chrono::NaiveDate::from_ymd_opt(year, month, day).or_else(|| chrono::NaiveDate::from_ymd_opt(year, month, 1)).or_else(|| chrono::NaiveDate::from_ymd_opt(year, 1, 1))?;
    Some(format!("{}T00:00:00+00:00", date.format("%Y-%m-%d")))
}

/// What the catalog says that is worth proposing for `book`. See the module doc.
fn catalog_candidates(book: &BookView, source: &str, candidate: &lexmechanic_ebooks::metadata::sources::MetadataCandidate, evidence: &IsbnEvidence) -> Vec<Cand> {
    let catalog_title = candidate.title.clone().unwrap_or_default();
    let compared = agreement(book, &catalog_title);
    let (base, reason) = catalog_score(evidence.strength, compared.as_ref().map(|c| c.0));
    let mut ev = json!({
        "source": format!("catalog:{source}"),
        "isbn": evidence.isbn,
        "isbn_origin": evidence.origin,
        "matched_on": "isbn",
        "catalog_title": catalog_title,
        "why": format!("ISBN {} ({}) found in {}; {reason}", evidence.isbn, evidence.origin, if source == catalog::OPEN_LIBRARY { "Open Library" } else { "Google Books" }),
    });
    if let Some((similarity, with)) = &compared {
        ev["distance"] = json!(((1.0 - similarity) * 100.0).round() / 100.0);
        ev["compared_with"] = json!(with);
    }
    let mut out = Vec::new();
    let mut push = |field: &str, value: Value, discount: f32| {
        let score = (base * discount).min(0.98);
        // A value that is not junk is replaced only by a High one.
        if !book.field_is_bad(field) && score < HIGH {
            return;
        }
        out.push(Cand { field: field.to_string(), value, score, source: format!("catalog:{source}"), evidence: ev.clone() });
    };

    let title = catalog_title.trim();
    if !title.is_empty() && !is_junk_title(title) && title != book.title.trim() {
        push("title", json!(title), 1.0);
    }
    let authors: Vec<String> = candidate.authors.iter().map(|a| a.trim().to_string()).filter(|a| !a.is_empty() && !crate::dedupe::is_unknown_author(a) && !a.contains('&')).collect();
    if !authors.is_empty() {
        let same: HashSet<String> = authors.iter().map(|a| name_key(a)).collect();
        let mine: HashSet<String> = book.authors.iter().map(|a| name_key(a)).collect();
        if same != mine {
            push("authors", json!(authors), 1.0);
        }
    }
    if let Some(publisher) = candidate.publisher.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
        if book.publisher.as_deref().map(words_key) != Some(words_key(publisher)) {
            push("publisher", json!(publisher), 0.8);
        }
    }
    if let Some(date) = candidate.pubdate.as_deref().and_then(pubdate_iso) {
        let same_year = book.pubdate.as_deref().is_some_and(|d| d.get(..4) == date.get(..4));
        if !same_year {
            push("pubdate", json!(date), 0.75);
        }
    }
    if let Some(lang) = candidate.language.as_deref().and_then(lexmechanic_utils::localization::canonicalize_lang) {
        if book.languages != vec![lang.clone()] {
            push("languages", json!([lang]), 0.9);
        }
    }
    out
}

/// The filename source's candidates for `book`, gated by `only_junk`.
fn filename_candidates(book: &BookView, ctx: &filename_metadata::Context, only_junk: bool) -> Vec<Cand> {
    let Some(path) = book.files.first() else { return Vec::new() };
    let folders = filename_metadata::folders_of(path);
    let guesses = filename_metadata::parse(path, &folders, ctx);
    let mut out = Vec::new();
    let series_ok = book.series.is_none() || !only_junk;
    for g in guesses {
        let field = g.field.as_str();
        let allowed = match field {
            "series_index" => series_ok && guesses_has_series(&out),
            "series" => series_ok,
            other => !only_junk || book.field_is_bad(other),
        };
        if !allowed {
            continue;
        }
        let current = if field == "series_index" { Value::Null } else { book.current(field) };
        if field != "series_index" && canon(field, &current) == canon(field, &g.value) {
            continue;
        }
        out.push(Cand { field: g.field.clone(), value: g.value.clone(), score: g.score, source: SOURCE_FILENAME.to_string(), evidence: json!({"source": SOURCE_FILENAME, "matched_on": "filename", "file": path, "why": g.why}) });
    }
    out
}

fn guesses_has_series(out: &[Cand]) -> bool {
    out.iter().any(|c| c.field == "series")
}

/// One field's outcome: the winner, the values it beat, and how far it led.
struct Decision {
    book_id: i32,
    winner: Cand,
    alternatives: Vec<Value>,
    agreed_with: Vec<String>,
    gap: f32,
}

/// Picks one candidate per field. See "Several sources for one field".
fn arbitrate(book_id: i32, cands: Vec<Cand>) -> Vec<Decision> {
    let mut by_field: Vec<(String, Vec<Cand>)> = Vec::new();
    for c in cands {
        match by_field.iter_mut().find(|(f, _)| *f == c.field) {
            Some((_, list)) => list.push(c),
            None => by_field.push((c.field.clone(), vec![c])),
        }
    }
    let mut out = Vec::new();
    for (field, mut list) in by_field {
        list.sort_by(|a, b| b.score.total_cmp(&a.score));
        let mut winner = list.remove(0);
        let mut alternatives = Vec::new();
        let mut agreed_with = Vec::new();
        let mut best_other = 0.0f32;
        for other in list {
            if canon(&field, &other.value) == canon(&field, &winner.value) {
                agreed_with.push(other.source);
            } else {
                best_other = best_other.max(other.score);
                let why = other.evidence.get("why").cloned().unwrap_or(Value::Null);
                alternatives.push(json!({"value": other.value, "score": other.score, "source": other.source, "why": why}));
            }
        }
        if !agreed_with.is_empty() {
            winner.score = (winner.score + 0.1).min(0.98);
        }
        let gap = if alternatives.is_empty() { 1.0 } else { winner.score - best_other };
        out.push(Decision { book_id, winner, alternatives, agreed_with, gap });
    }
    out
}

/// Everything the job reads about the books, in a few queries.
fn load_books(cache: &Cache, scope: Option<&HashSet<i32>>) -> Result<(Vec<BookView>, Vec<String>, Vec<String>)> {
    let conn = cache.backend.conn.lock().unwrap();
    let mut books: BTreeMap<i32, BookView> = BTreeMap::new();
    {
        let mut stmt = conn.prepare("SELECT id, title, pubdate FROM books ORDER BY id")?;
        for row in stmt.query_map([], |r| Ok((r.get::<_, i32>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?)))? {
            let (id, title, pubdate) = row?;
            if scope.is_some_and(|s| !s.contains(&id)) {
                continue;
            }
            let pubdate = pubdate.filter(|d| !d.is_empty() && !d.starts_with("0101-01-01"));
            books.insert(id, BookView { id, title, pubdate, ..Default::default() });
        }
    }
    let mut each = |sql: &str, apply: &mut dyn FnMut(&mut BookView, String, Option<String>)| -> Result<()> {
        let mut stmt = conn.prepare(sql)?;
        for row in stmt.query_map([], |r| Ok((r.get::<_, i32>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2).unwrap_or(None))))? {
            let (book, a, b) = row?;
            if let Some(view) = books.get_mut(&book) {
                apply(view, a, b);
            }
        }
        Ok(())
    };
    each("SELECT l.book, a.name, NULL FROM books_authors_link l JOIN authors a ON a.id = l.author ORDER BY l.id", &mut |v, a, _| v.authors.push(a))?;
    each("SELECT l.book, p.name, NULL FROM books_publishers_link l JOIN publishers p ON p.id = l.publisher", &mut |v, a, _| v.publisher = Some(a))?;
    each("SELECT l.book, s.name, NULL FROM books_series_link l JOIN series s ON s.id = l.series", &mut |v, a, _| v.series = Some(a))?;
    each("SELECT l.book, g.lang_code, NULL FROM books_languages_link l JOIN languages g ON g.id = l.lang_code ORDER BY l.item_order", &mut |v, a, _| v.languages.push(a))?;
    each("SELECT book, val, NULL FROM identifiers WHERE type = 'isbn' AND TRIM(val) <> ''", &mut |v, a, _| v.isbns.push(a))?;
    // `path` is in the books table, the file name and format in `data`.
    let mut folders: HashMap<i32, String> = HashMap::new();
    {
        let mut stmt = conn.prepare("SELECT id, path FROM books")?;
        for row in stmt.query_map([], |r| Ok((r.get::<_, i32>(0)?, r.get::<_, String>(1).unwrap_or_default())))? {
            let (id, path) = row?;
            folders.insert(id, path);
        }
    }
    each("SELECT book, name, format FROM data ORDER BY id", &mut |v, name, format| {
        let ext = format.unwrap_or_default().to_lowercase();
        let file = if ext.is_empty() { name } else { format!("{name}.{ext}") };
        v.files.push(file);
    })?;
    for (id, view) in books.iter_mut() {
        let folder = folders.get(id).map(|f| f.trim_matches(['/', '\\'])).unwrap_or("");
        if !folder.is_empty() {
            for f in &mut view.files {
                *f = format!("{folder}/{f}");
            }
        }
    }
    let names = |sql: &str| -> Result<Vec<String>> {
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    };
    let authors = names("SELECT name FROM authors")?;
    let publishers = names("SELECT name FROM publishers")?;
    Ok((books.into_values().collect(), authors, publishers))
}

/// Runs the job. See the module doc.
pub fn match_metadata(cache: &Cache, options: &PipelineOptions, control: &JobControl, request: &MatchMetadataOptions) -> Result<MatchMetadataReport> {
    use std::sync::atomic::Ordering;
    control.set_phase("matching metadata");
    let started = std::time::Instant::now();
    let library = cache.backend.library_path.clone();
    let store = ProposalStore::open(&library)?;
    let run_id = proposals::new_run_id("match");
    let mut report = MatchMetadataReport { run_id: run_id.clone(), ..Default::default() };
    if !request.filename && !request.catalog {
        anyhow::bail!("choose at least one source: filename or catalog");
    }

    let scope: Option<HashSet<i32>> = request.book_ids.as_ref().map(|ids| ids.iter().copied().collect());
    let (books, known_authors, known_publishers) = load_books(cache, scope.as_ref())?;
    report.in_scope = books.len();
    let mut ctx = filename_metadata::Context::new(&known_authors, &known_publishers);
    if let Some(pattern) = request.filename_pattern.as_deref() {
        ctx = ctx.with_user_pattern(pattern).map_err(|e| anyhow::anyhow!("your filename pattern is not a valid regular expression: {e}"))?;
    }

    if request.rescan {
        store.clear_examined(JOB_FILENAME)?;
        store.clear_examined(JOB_CATALOG)?;
    }
    let (done_filename, done_catalog) = (store.examined(JOB_FILENAME)?, store.examined(JOB_CATALOG)?);
    let todo: Vec<&BookView> = books.iter().filter(|b| (request.filename && !done_filename.contains(&b.id)) || (request.catalog && !done_catalog.contains(&b.id))).collect();
    report.already_examined = report.in_scope - todo.len();
    control.total.store(todo.len() as u64, Ordering::Relaxed);
    if todo.is_empty() {
        return Ok(report);
    }

    let mut client = CatalogClient::new(&store, request.catalog_config.clone());
    let batch = if request.catalog { options.batch_size.clamp(1, CATALOG_BATCH) } else { options.batch_size.max(1) };

    for chunk in todo.chunks(batch) {
        if control.is_cancelled() {
            break;
        }
        let ids: Vec<i32> = chunk.iter().map(|b| b.id).collect();
        let pending = store.pending_for_books(&ids)?;
        let mut decisions: Vec<Decision> = Vec::new();
        let mut marks_filename: Vec<(i32, String)> = Vec::new();
        let mut marks_catalog: Vec<(i32, String)> = Vec::new();

        for book in chunk {
            if control.is_cancelled() {
                break;
            }
            report.examined += 1;
            control.enriched.fetch_add(1, Ordering::Relaxed);
            let mut cands: Vec<Cand> = Vec::new();

            if request.filename && !done_filename.contains(&book.id) {
                if request.only_junk && !book.title_is_junk() && !book.author_is_junk() {
                    report.skipped_not_junk += 1;
                } else {
                    let guesses = filename_candidates(book, &ctx, request.only_junk);
                    if guesses.is_empty() {
                        report.no_guess += 1;
                    }
                    marks_filename.push((book.id, if guesses.is_empty() { "no_guess" } else { "guessed" }.to_string()));
                    cands.extend(guesses);
                }
            }

            if request.catalog && !done_catalog.contains(&book.id) {
                match isbn_for(book, &pending) {
                    None => report.no_isbn += 1,
                    Some(evidence) => match client.lookup(&evidence.isbn, control)? {
                        Answer::Found { source, candidate, .. } => {
                            cands.extend(catalog_candidates(book, source, &candidate, &evidence));
                            marks_catalog.push((book.id, "found".to_string()));
                        }
                        Answer::NotFound => marks_catalog.push((book.id, "not_found".to_string())),
                        Answer::Skipped => {}
                    },
                }
            }
            decisions.extend(arbitrate(book.id, cands));
        }

        // Against what earlier runs left pending.
        let mut new: Vec<NewProposal> = Vec::new();
        let mut gaps: Vec<f32> = Vec::new();
        for d in decisions {
            let mut alternatives = d.alternatives;
            if let Some(existing) = pending.get(&(d.book_id, d.winner.field.clone())) {
                if canon(&d.winner.field, &existing.new_value) == canon(&d.winner.field, &d.winner.value) {
                    report.not_proposed_again += 1;
                    continue;
                }
                if existing.score >= f64::from(d.winner.score) {
                    store.add_alternative(existing.id, json!({"value": d.winner.value, "score": d.winner.score, "source": d.winner.source, "why": d.winner.evidence.get("why").cloned().unwrap_or(Value::Null)}))?;
                    report.kept_existing += 1;
                    continue;
                }
                alternatives.push(json!({"value": existing.new_value, "score": existing.score, "source": existing.source, "why": existing.evidence.get("why").cloned().unwrap_or(Value::Null)}));
            }
            alternatives.sort_by(|a, b| b["score"].as_f64().unwrap_or(0.0).total_cmp(&a["score"].as_f64().unwrap_or(0.0)));
            alternatives.truncate(MAX_ALTERNATIVES);
            let mut evidence = d.winner.evidence.clone();
            evidence["alternatives"] = Value::Array(alternatives);
            if !d.agreed_with.is_empty() {
                evidence["agreed_with"] = json!(d.agreed_with);
            }
            let old_value = books_current(chunk, d.book_id, &d.winner.field, cache);
            new.push(NewProposal { run_id: run_id.clone(), book_id: d.book_id, field: d.winner.field.clone(), old_value, new_value: d.winner.value.clone(), source: d.winner.source.clone(), evidence, score: d.winner.score });
            gaps.push(d.gap);
        }

        let added = store.add(&new)?;
        report.proposed += added.added;
        report.not_proposed_again += added.skipped_rejected + added.skipped_pending;
        control.added.fetch_add(added.added as u64, Ordering::Relaxed);
        for &i in &added.added_index {
            *report.by_source.entry(new[i].source.clone()).or_insert(0) += 1;
        }
        store.mark_examined(JOB_FILENAME, &marks_filename)?;
        store.mark_examined(JOB_CATALOG, &marks_catalog)?;

        if let Some(threshold) = request.auto_accept_above {
            let ids: Vec<i64> = added.added_ids.iter().zip(&added.added_index).filter(|(_, &i)| new[i].score >= threshold && gaps[i] >= AUTO_ACCEPT_GAP).map(|(id, _)| *id).collect();
            if !ids.is_empty() {
                let accepted = proposals::accept(cache, &store, &Selection::Ids(ids), &HashMap::new(), "auto")?;
                report.auto_accepted += accepted.applied;
            }
        }
        options.batch_done(control);
    }

    report.catalog = client.stats.clone();
    control.add_time("match_metadata", started.elapsed());
    report.cancelled = control.is_cancelled();
    Ok(report)
}

/// The value the book holds now, for a proposal's `old_value`.
fn books_current(chunk: &[&BookView], book_id: i32, field: &str, cache: &Cache) -> Value {
    match chunk.iter().find(|b| b.id == book_id) {
        Some(book) if field != "series_index" => book.current(field),
        _ => proposals::current_value(cache, book_id, field).unwrap_or(Value::Null),
    }
}

#[cfg(test)]
mod tests {
    use super::catalog::tests_support::*;
    use super::*;
    use crate::proposals::{Filter, Status};
    use crate::scan_pipeline::PipelineOptions;

    fn library() -> (tempfile::TempDir, Cache) {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::new(dir.path()).unwrap();
        (dir, cache)
    }

    fn add(dir: &std::path::Path, cache: &Cache, file_stem: &str, title: &str, authors: &[&str], isbn: &str) -> i32 {
        std::fs::write(dir.join(format!("{file_stem}.pdf")), format!("%PDF-1.4 {file_stem}")).unwrap();
        let mut meta = lexmechanic_ebooks::metadata::MetaInformation::default();
        meta.title = title.to_string();
        meta.authors = authors.iter().map(|a| a.to_string()).collect();
        let id = cache.register_book_in_place(&format!("{file_stem}.pdf"), &meta).unwrap();
        if !isbn.is_empty() {
            cache.set_field(id, "identifiers", &format!("isbn:{isbn}")).unwrap();
        }
        id
    }

    fn options() -> PipelineOptions {
        PipelineOptions::with_workers(1)
    }

    fn filename_only() -> MatchMetadataOptions {
        MatchMetadataOptions { catalog: false, ..Default::default() }
    }

    fn pending(store: &ProposalStore) -> Vec<Proposal> {
        store.list(&Filter { status: Some(Status::Pending), ..Default::default() }, 0, 100).unwrap().items
    }

    fn by_field(items: &[Proposal], book: i32) -> HashMap<String, Proposal> {
        items.iter().filter(|p| p.book_id == book).map(|p| (p.field.clone(), p.clone())).collect()
    }

    const RED_TIDE_ISBN: &str = "9780306406157";

    #[test]
    fn isbns_are_checked_and_titles_compared_by_their_keys() {
        assert_eq!(valid_isbn("978-0-306-40615-7").as_deref(), Some(RED_TIDE_ISBN));
        assert_eq!(valid_isbn("0-306-40615-2").as_deref(), Some("0306406152"));
        assert_eq!(valid_isbn("9780306406158"), None, "bad check digit");
        assert_eq!(valid_isbn("12345"), None);

        assert_eq!(title_similarity("The Hobbit", "Hobbit, The"), Some(1.0));
        assert_eq!(title_similarity("Dune: The Graphic Novel", "Dune"), Some(0.9));
        assert!(title_similarity("Red Tide", "Crawford Kevin Red Tide").unwrap() >= 0.5, "a file name that also carries the author still agrees");
        assert!(title_similarity("Red Tide", "Programming Rust").unwrap() < 0.2);
        assert_eq!(title_similarity("Untitled", "Dune"), None, "a junk title says nothing");
    }

    #[test]
    fn agreement_raises_and_disagreement_lowers_the_catalog_score() {
        let (agree, _) = catalog_score(1.0, Some(1.0));
        let (silent, _) = catalog_score(1.0, None);
        let (partial, _) = catalog_score(1.0, Some(0.3));
        let (wrong, why) = catalog_score(1.0, Some(0.0));
        assert!(agree >= HIGH, "an ISBN on the book that agrees with its name is High: {agree}");
        assert!(silent < HIGH && silent > partial - 0.01, "nothing to check against stays Medium: {silent}");
        assert!(wrong < 0.4, "a catalog title that shares nothing with the file name is Low: {wrong}");
        assert!(why.contains("ISBN may belong to another book"));
        // The ISBN's own trust carries through.
        assert!(catalog_score(0.5, Some(1.0)).0 < agree);
        assert!(catalog_score(0.5, None).0 < silent);
    }

    #[test]
    fn filename_guesses_become_proposals_and_only_junk_is_respected() {
        let (dir, cache) = library();
        let junk = add(dir.path(), &cache, "Crawford_Kevin_-_Red_Tide", "Untitled", &["Unknown"], "");
        let fine = add(dir.path(), &cache, "Frank Herbert - Dune Messiah (1969)", "Dune Messiah", &["Frank Herbert"], "");
        let named_like_file = add(dir.path(), &cache, "Dragon_Heist_Adventure_Guide", "Dragon_Heist_Adventure_Guide", &[], "");
        // Makes "Kevin Crawford" a known author, so the name can be read either way round.
        add(dir.path(), &cache, "Silent Legion - Kevin Crawford", "Silent Legion", &["Kevin Crawford"], "");

        let report = match_metadata(&cache, &options(), &JobControl::new(), &filename_only()).unwrap();
        assert_eq!((report.in_scope, report.examined, report.skipped_not_junk), (4, 4, 2), "{report:?}");
        let store = ProposalStore::open(dir.path()).unwrap();
        let items = pending(&store);
        assert!(items.iter().all(|p| p.book_id != fine), "a book with a good title and author is left alone: {items:?}");
        assert!(items.iter().all(|p| p.source == "filename" && p.score <= 0.6001 && p.run_id == report.run_id), "{items:?}");

        let j = by_field(&items, junk);
        assert_eq!(j["title"].new_value, json!("Red Tide"));
        assert_eq!(j["title"].old_value, json!("Untitled"));
        assert_eq!(j["authors"].new_value, json!(["Kevin Crawford"]), "the library's spelling of the name");
        assert_eq!(j["authors"].old_value, json!(["Unknown"]));
        assert_eq!(j["title"].evidence["matched_on"], "filename");
        assert!(j["title"].evidence["why"].as_str().unwrap().len() > 3);
        // The title is the file name: junk, so it is proposed a humanized one.
        let n = by_field(&items, named_like_file);
        assert_eq!(n["title"].new_value, json!("Dragon Heist Adventure Guide"));
        assert_eq!(cache.field_for(junk, "title").unwrap().unwrap(), "Untitled", "nothing was written");

        // Without only_junk the other book's missing publication year is proposed too.
        let all = match_metadata(&cache, &options(), &JobControl::new(), &MatchMetadataOptions { only_junk: false, rescan: true, ..filename_only() }).unwrap();
        assert_eq!(all.skipped_not_junk, 0);
        let fine_fields = by_field(&pending(&store), fine);
        assert_eq!(fine_fields["pubdate"].new_value, json!("1969-01-01T00:00:00+00:00"));
        assert!(!fine_fields.contains_key("title"), "an equal title is no proposal");

        // A rerun without rescan has nothing to do.
        let again = match_metadata(&cache, &options(), &JobControl::new(), &filename_only()).unwrap();
        assert_eq!((again.examined, again.already_examined), (0, 4));
    }

    #[test]
    fn accepting_the_filename_proposals_fixes_the_book_and_undo_restores_it() {
        let (dir, cache) = library();
        let junk = add(dir.path(), &cache, "Kevin Crawford - Red Tide", "Untitled", &["Unknown"], "");
        add(dir.path(), &cache, "Silent Legion", "Silent Legion", &["Kevin Crawford"], "");
        let report = match_metadata(&cache, &options(), &JobControl::new(), &MatchMetadataOptions { auto_accept_above: Some(0.5), ..filename_only() }).unwrap();
        assert_eq!(report.auto_accepted, 2, "title and author: {report:?}");
        assert_eq!(cache.field_for(junk, "title").unwrap().unwrap(), "Red Tide");
        assert_eq!(cache.author_names_for_book(junk).unwrap(), vec!["Kevin Crawford"]);
        let store = ProposalStore::open(dir.path()).unwrap();
        let batch = store.list(&Filter { status: Some(Status::Accepted), ..Default::default() }, 0, 10).unwrap().items[0].batch.clone().unwrap();
        proposals::undo(&cache, &store, &batch).unwrap();
        assert_eq!(cache.field_for(junk, "title").unwrap().unwrap(), "Untitled");
        assert_eq!(cache.author_names_for_book(junk).unwrap(), vec!["Unknown"]);
    }

    fn fake_pair(ol_body: impl Fn(&str) -> String + Send + 'static, google_body: impl Fn(&str) -> String + Send + 'static) -> (FakeCatalog, FakeCatalog, CatalogConfig) {
        let ol = fake_catalog(None, ol_body);
        let g = fake_catalog(None, google_body);
        let config = CatalogConfig { open_library_url: Some(ol.url.clone()), google_url: Some(g.url.clone()), open_library_interval: std::time::Duration::ZERO };
        (ol, g, config)
    }

    #[test]
    fn a_catalog_match_proposes_every_field_with_evidence_and_scores_by_agreement() {
        let (dir, cache) = library();
        // `agrees`: the ISBN's book is the one the file name describes. `wrong`: the ISBN came from a bibliography.
        let agrees = add(dir.path(), &cache, "Red Tide - Kevin Crawford", "Untitled", &["Unknown"], RED_TIDE_ISBN);
        let wrong = add(dir.path(), &cache, "Programming Rust", "Untitled", &["Unknown"], "9780804429573");
        let (ol, _g, config) = fake_pair(
            |isbn| if isbn == RED_TIDE_ISBN { open_library_doc("Red Tide", "Kevin Crawford", "Sine Nomine Publishing", 2012) } else { open_library_doc("Gardening Basics", "Pat Green", "Leaf Press", 1999) },
            |_| "{}".to_string(),
        );
        let report = match_metadata(&cache, &options(), &JobControl::new(), &MatchMetadataOptions { filename: false, catalog_config: config.clone(), ..Default::default() }).unwrap();
        assert_eq!((report.catalog.requests, report.catalog.cache_hits), (2, 0), "{report:?}");
        assert_eq!(report.by_source.get("catalog:openlibrary").copied(), Some(report.proposed));

        let store = ProposalStore::open(dir.path()).unwrap();
        let items = pending(&store);
        let a = by_field(&items, agrees);
        for field in ["title", "authors", "publisher", "pubdate", "languages"] {
            assert!(a.contains_key(field), "{field}: {a:?}");
        }
        assert_eq!(a["title"].new_value, json!("Red Tide"));
        assert_eq!(a["authors"].new_value, json!(["Kevin Crawford"]));
        assert_eq!(a["publisher"].new_value, json!("Sine Nomine Publishing"));
        assert_eq!(a["pubdate"].new_value, json!("2012-01-01T00:00:00+00:00"));
        assert_eq!(a["languages"].new_value, json!(["eng"]));
        assert!(a["title"].score >= f64::from(HIGH), "the file name agrees: {}", a["title"].score);
        assert!(a["publisher"].score < a["title"].score, "a publisher is the edition's, not surely this one's");
        let ev = &a["title"].evidence;
        assert_eq!((ev["source"].as_str(), ev["isbn"].as_str(), ev["matched_on"].as_str(), ev["catalog_title"].as_str()), (Some("catalog:openlibrary"), Some(RED_TIDE_ISBN), Some("isbn"), Some("Red Tide")));
        assert!(ev["distance"].as_f64().unwrap() <= 0.5 && ev["why"].as_str().unwrap().contains("agrees"), "{ev}");

        // The wrong ISBN's catalog title shares nothing with the file name: Low.
        let w = by_field(&items, wrong);
        assert!(w["title"].score < 0.4, "{}", w["title"].score);
        assert!(w["title"].evidence["why"].as_str().unwrap().contains("another book"));
        assert_eq!(w["title"].evidence["catalog_title"], "Gardening Basics");

        // A rerun with rescan finds every answer in the cache.
        let before = ol.requests.load(std::sync::atomic::Ordering::SeqCst);
        let rerun = match_metadata(&cache, &options(), &JobControl::new(), &MatchMetadataOptions { filename: false, rescan: true, catalog_config: config, ..Default::default() }).unwrap();
        assert_eq!((rerun.catalog.requests, rerun.catalog.cache_hits), (0, 2), "{rerun:?}");
        assert_eq!(ol.requests.load(std::sync::atomic::Ordering::SeqCst), before);
        assert_eq!(rerun.proposed, 0, "the same values are still pending");
    }

    #[test]
    fn a_good_value_is_replaced_only_by_a_high_one() {
        let (dir, cache) = library();
        // Good title and author; the catalog agrees on the title but has another publisher/date/language.
        let a = add(dir.path(), &cache, "Red Tide", "Red Tide", &["Kevin Crawford"], RED_TIDE_ISBN);
        cache.set_field(a, "publisher", "Sine Nomine").unwrap();
        let (_ol, _g, config) = fake_pair(|_| open_library_doc("Red Tide", "Kevin Crawford", "Other House", 2012), |_| "{}".to_string());
        match_metadata(&cache, &options(), &JobControl::new(), &MatchMetadataOptions { filename: false, catalog_config: config, ..Default::default() }).unwrap();
        let items = pending(&ProposalStore::open(dir.path()).unwrap());
        let f = by_field(&items, a);
        assert!(!f.contains_key("publisher"), "an existing publisher is not replaced by a discounted one: {f:?}");
        assert!(!f.contains_key("title") && !f.contains_key("authors"), "same values are no proposals");
        assert!(f.contains_key("pubdate") && f.contains_key("languages"), "empty fields are filled: {f:?}");
    }

    #[test]
    fn a_pending_isbn_proposal_is_looked_up_with_its_own_score() {
        let (dir, cache) = library();
        let a = add(dir.path(), &cache, "Red Tide - Kevin Crawford", "Untitled", &[], "");
        ProposalStore::open(dir.path())
            .unwrap()
            .add(&[NewProposal { run_id: "fix-1".into(), book_id: a, field: "identifiers:isbn".into(), old_value: Value::Null, new_value: json!(RED_TIDE_ISBN), source: "pdf-text".into(), evidence: json!({}), score: 0.5 }])
            .unwrap();
        let (_ol, _g, config) = fake_pair(|_| open_library_doc("Red Tide", "Kevin Crawford", "Sine Nomine", 2012), |_| "{}".to_string());
        match_metadata(&cache, &options(), &JobControl::new(), &MatchMetadataOptions { filename: false, catalog_config: config, ..Default::default() }).unwrap();
        let items = pending(&ProposalStore::open(dir.path()).unwrap());
        let title = &by_field(&items, a)["title"];
        assert_eq!(title.evidence["isbn_origin"], "pending proposal");
        let on_book = 0.45 + 0.3 + 0.2;
        assert!(title.score < on_book - 0.05, "a half-trusted ISBN gives less than one on the book: {}", title.score);
        assert!(title.score >= 0.45 + 0.15 + 0.15, "but agreement still raises it: {}", title.score);
    }

    #[test]
    fn filename_and_catalog_compete_per_field_and_the_loser_is_an_alternative() {
        let (dir, cache) = library();
        let a = add(dir.path(), &cache, "Crawford_Kevin_-_Red_Tide", "Untitled", &["Unknown"], RED_TIDE_ISBN);
        add(dir.path(), &cache, "Silent Legion", "Silent Legion", &["Kevin Crawford"], "");
        // The catalog spells the title differently from the file name and agrees on nothing but the author.
        let (_ol, _g, config) = fake_pair(|_| open_library_doc("Red Tide: A Sector Guide", "Kevin Crawford", "Sine Nomine", 2012), |_| "{}".to_string());
        let report = match_metadata(&cache, &options(), &JobControl::new(), &MatchMetadataOptions { catalog_config: config, ..Default::default() }).unwrap();
        let store = ProposalStore::open(dir.path()).unwrap();
        let items = pending(&store);
        assert_eq!(items.iter().filter(|p| p.book_id == a && p.field == "title").count(), 1, "one pending proposal per field: {items:?}");
        let f = by_field(&items, a);
        assert_eq!(f["title"].source, "catalog:openlibrary", "the higher score wins");
        assert_eq!(f["title"].new_value, json!("Red Tide: A Sector Guide"));
        let alts = f["title"].evidence["alternatives"].as_array().unwrap();
        assert!(alts.iter().any(|x| x["source"] == "filename" && x["value"] == json!("Red Tide")), "{alts:?}");
        // Both name Kevin Crawford: the sources agree, which raises the score and is recorded.
        let authors = &f["authors"];
        assert_eq!(authors.new_value, json!(["Kevin Crawford"]));
        assert_eq!(authors.evidence["agreed_with"], json!(["filename"]), "{authors:?}");
        assert!(authors.score > 0.8, "agreement raises the score: {}", authors.score);
        assert!(report.proposed >= 3);

        // The alternative can be accepted instead.
        let mut chosen = HashMap::new();
        chosen.insert(f["title"].id, json!("Red Tide"));
        assert_eq!(proposals::accept(&cache, &store, &Selection::Ids(vec![f["title"].id]), &chosen, "user").unwrap().applied, 1);
        assert_eq!(cache.field_for(a, "title").unwrap().unwrap(), "Red Tide");
    }

    #[test]
    fn a_pending_proposal_from_an_earlier_run_that_scores_higher_keeps_its_place() {
        let (dir, cache) = library();
        let a = add(dir.path(), &cache, "Red Tide - Kevin Crawford", "Untitled", &["Unknown"], RED_TIDE_ISBN);
        add(dir.path(), &cache, "Silent Legion", "Silent Legion", &["Kevin Crawford"], "");
        // Run 1: the filename source only.
        match_metadata(&cache, &options(), &JobControl::new(), &filename_only()).unwrap();
        let store = ProposalStore::open(dir.path()).unwrap();
        let first = by_field(&pending(&store), a)["title"].clone();
        // Run 2: a catalog that disagrees with the file name, so it scores lower than 0.5.
        let (_ol, _g, config) = fake_pair(|_| open_library_doc("Gardening Basics", "Pat Green", "Leaf Press", 1999), |_| "{}".to_string());
        let report = match_metadata(&cache, &options(), &JobControl::new(), &MatchMetadataOptions { filename: false, catalog_config: config, ..Default::default() }).unwrap();
        assert!(report.kept_existing >= 1, "{report:?}");
        let now = by_field(&pending(&store), a)["title"].clone();
        assert_eq!((now.id, now.new_value.clone()), (first.id, first.new_value.clone()), "the better, older proposal stays");
        assert!(now.evidence["alternatives"].as_array().unwrap().iter().any(|x| x["value"] == json!("Gardening Basics") && x["source"] == "catalog:openlibrary"));
    }

    #[test]
    fn a_google_quota_stops_google_is_reported_and_the_book_is_looked_up_again_next_time() {
        let (dir, cache) = library();
        let a = add(dir.path(), &cache, "Red Tide - Kevin Crawford", "Untitled", &["Unknown"], RED_TIDE_ISBN);
        let ol = fake_catalog(None, |_| r#"{"docs":[]}"#.to_string());
        let g429 = fake_catalog(Some(429), |_| String::new());
        let config = CatalogConfig { open_library_url: Some(ol.url.clone()), google_url: Some(g429.url.clone()), open_library_interval: std::time::Duration::ZERO };
        let report = match_metadata(&cache, &options(), &JobControl::new(), &MatchMetadataOptions { filename: false, catalog_config: config, ..Default::default() }).unwrap();
        assert!(report.catalog.google_quota_exceeded, "{report:?}");
        assert_eq!((report.proposed, report.catalog.failed), (0, 0));
        // Not marked as examined: with Google back, the same book is looked up.
        let g = fake_catalog(None, |_| google_item("Red Tide", "Kevin Crawford"));
        let config = CatalogConfig { open_library_url: Some(ol.url.clone()), google_url: Some(g.url.clone()), open_library_interval: std::time::Duration::ZERO };
        let next = match_metadata(&cache, &options(), &JobControl::new(), &MatchMetadataOptions { filename: false, catalog_config: config, ..Default::default() }).unwrap();
        assert_eq!(next.already_examined, 0, "{next:?}");
        let items = pending(&ProposalStore::open(dir.path()).unwrap());
        let f = by_field(&items, a);
        assert_eq!(f["title"].source, "catalog:google");
    }

    #[test]
    fn auto_accept_writes_a_clear_catalog_match_and_scope_limits_the_books() {
        let (dir, cache) = library();
        let a = add(dir.path(), &cache, "Red Tide - Kevin Crawford", "Untitled", &["Unknown"], RED_TIDE_ISBN);
        let b = add(dir.path(), &cache, "Programming Rust", "Untitled", &["Unknown"], "9780804429573");
        let (_ol, _g, config) = fake_pair(|_| open_library_doc("Red Tide", "Kevin Crawford", "Sine Nomine", 2012), |_| "{}".to_string());
        let report = match_metadata(&cache, &options(), &JobControl::new(), &MatchMetadataOptions { book_ids: Some(vec![a]), filename: false, auto_accept_above: Some(0.8), catalog_config: config, ..Default::default() }).unwrap();
        assert_eq!(report.in_scope, 1);
        assert!(report.auto_accepted >= 2, "{report:?}");
        assert_eq!(cache.field_for(a, "title").unwrap().unwrap(), "Red Tide");
        assert_eq!(cache.author_names_for_book(a).unwrap(), vec!["Kevin Crawford"]);
        assert_eq!(cache.field_for(b, "title").unwrap().unwrap(), "Untitled", "out of scope");
        // Publisher (discounted below 0.8) stays pending for review.
        let items = pending(&ProposalStore::open(dir.path()).unwrap());
        assert!(by_field(&items, a).contains_key("publisher"));
    }

    #[test]
    fn a_cancel_stops_before_looking_at_anything_and_a_job_needs_a_source() {
        let (dir, cache) = library();
        add(dir.path(), &cache, "Kevin Crawford - Red Tide", "Untitled", &[], "");
        let control = JobControl::new();
        control.cancel();
        let report = match_metadata(&cache, &options(), &control, &filename_only()).unwrap();
        assert!(report.cancelled);
        assert_eq!(report.examined, 0);
        assert!(match_metadata(&cache, &options(), &JobControl::new(), &MatchMetadataOptions { filename: false, catalog: false, ..Default::default() }).is_err());
    }

    #[test]
    fn the_users_filename_pattern_is_used_and_a_bad_one_is_reported() {
        let (dir, cache) = library();
        let a = add(dir.path(), &cache, "Lee, Ann; Star Saga 4; The Long Night", "Untitled", &["Unknown"], "");
        let options_with = |pattern: &str| MatchMetadataOptions { filename_pattern: Some(pattern.to_string()), ..filename_only() };
        assert!(match_metadata(&cache, &options(), &JobControl::new(), &options_with("(unclosed")).is_err());
        match_metadata(&cache, &options(), &JobControl::new(), &options_with(r"(?P<author>[^;]+); (?P<series>.+?) (?P<series_index>\d+); (?P<title>.+)")).unwrap();
        let f = by_field(&pending(&ProposalStore::open(dir.path()).unwrap()), a);
        assert_eq!(f["title"].new_value, json!("The Long Night"));
        assert_eq!((f["series"].new_value.clone(), f["series_index"].new_value.clone()), (json!("Star Saga"), json!(4.0)));
    }
}
