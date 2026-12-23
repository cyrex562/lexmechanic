//! Metadata guessed from a file's name and folders (tranche 36).
//!
//! A mixed NAS collection is full of books whose title is the file name and
//! whose author is "Unknown", while the name says more: `Crawford_Kevin_-_Red_Tide.pdf`,
//! `[Sine Nomine] Worlds Without Number.pdf`. [`parse`] reads that. It is a
//! **pure function** (no library access: what the library knows about is passed
//! in a [`Context`]), so it is testable with a table of names.
//!
//! # What it returns
//!
//! A list of [`FieldGuess`]es (`title`, `authors`, `series`, `series_index`,
//! `publisher`, `pubdate`), each with a score and a `why` for the Review row.
//! **A file name is weak evidence**, so no guess scores above
//! [`FILENAME_SCORE_CAP`] (0.6, "Medium"): only a catalog match agreeing with
//! the name can reach High (see [`crate::match_metadata`]). A name that says
//! nothing (`scan0001`, `Document (3)`, `IMG_0042`, `Untitled`) returns no
//! guesses at all.
//!
//! # Patterns
//!
//! After underscores (and dots, in a name with no spaces) become spaces, and a
//! copy counter or a scraper's tag (`(3)`, `(z-lib.org)`) is dropped:
//!
//! - `Title - Author`, `Author - Title`, `Title (Author)`, `Title by Author`
//! - `Author - Series 03 - Title`, and `Title - Subtitle - Author`
//! - `[Publisher] Title`, `Publisher - Title`
//! - `Title (2019)`: the year becomes `pubdate`
//! - `Title vol 2`, `Title, Vol. 3`: `series` and `series_index` (low: a volume
//!   marker does not say the series name is the title's start)
//! - `Title 2e`, `Title, 3rd Edition`: the edition **stays in the title**
//!
//! # Author or title?
//!
//! In `A - B` the side that looks like a person's name is the author
//! ([`Context::name_likeness`]): two to four capitalized words or initials, no
//! digits, no title words (`Guide`, `Without`, `Edition` ...), and above all a
//! name already in the library (in either order, `Crawford Kevin` or `Kevin
//! Crawford`) or the name of the book's author folder. When **both** sides look
//! like names (`Jane Doe - Mystery Title`) the guess is kept but scored low
//! (0.2) instead of guessed high; when **neither** does (`D&D 5e - Player's
//! Handbook`) the whole name is the title.
//!
//! # Folders
//!
//! A folder that is the name of an author or a publisher already in the library
//! is evidence (`Kevin Crawford/Red Tide (12)/...`, `Sine Nomine/...`). Calibre's
//! own `Title (id)` folders are skipped.
//!
//! # Your own pattern
//!
//! The `filename_pattern` preference, a regex with named groups `title`,
//! `author`, `series`, `series_index`, `publisher` and `published`, applied the
//! way calibre's "read metadata from file name" does (searched in the name with
//! underscores as spaces). It counts only when changed from the shipped default,
//! which is far too eager to be evidence (it would call every `A - B` a title
//! and author). A match returns just what the pattern captured, at 0.6.
//!
//! Lexmechanic-specific scoring; the pattern follows calibre's
//! `metadata_from_filename`.

use std::collections::{HashMap, HashSet};

use lazy_static::lazy_static;
use regex::Regex;
use serde_json::{json, Value};

/// The highest score a guess from a file name alone can have.
pub const FILENAME_SCORE_CAP: f32 = 0.6;
/// A side must look at least this much like a name to be called the author.
const NAME_FLOOR: f32 = 0.4;
/// How much better one side must look like a name than the other to win.
const NAME_MARGIN: f32 = 0.2;
/// The score of a guess that could go either way.
const AMBIGUOUS: f32 = 0.2;

/// One thing the name says about a book.
#[derive(Debug, Clone, PartialEq)]
pub struct FieldGuess {
    /// `title`, `authors` (a JSON list), `series`, `series_index` (a number),
    /// `publisher`, `pubdate` (an RFC 3339 timestamp).
    pub field: String,
    pub value: Value,
    pub score: f32,
    /// What matched, for the reviewer.
    pub why: String,
}

impl FieldGuess {
    fn new(field: &str, value: Value, score: f32, why: impl Into<String>) -> FieldGuess {
        FieldGuess { field: field.to_string(), value, score: score.clamp(0.0, FILENAME_SCORE_CAP), why: why.into() }
    }
}

/// What the library already knows, so a name can be recognized.
#[derive(Default)]
pub struct Context {
    /// Author names in the library, by [`name_key`] (so `Crawford Kevin` finds `Kevin Crawford`).
    authors: HashMap<String, String>,
    /// Publisher names in the library, by lowercase words.
    publishers: HashMap<String, String>,
    user_pattern: Option<Regex>,
}

/// The words of `name`, lowercase, sorted: the same for `Kevin Crawford`,
/// `Crawford, Kevin` and `crawford kevin`, and for `J. R. R. Tolkien` and `J.R.R. Tolkien`.
pub(crate) fn name_key(name: &str) -> String {
    let mut words: Vec<String> = name.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_lowercase).collect();
    words.sort();
    words.join(" ")
}

pub(crate) fn words_key(name: &str) -> String {
    name.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_lowercase).collect::<Vec<_>>().join(" ")
}

impl Context {
    /// A context that knows these author and publisher names (usually every one in the library).
    pub fn new<A: AsRef<str>, P: AsRef<str>>(authors: impl IntoIterator<Item = A>, publishers: impl IntoIterator<Item = P>) -> Context {
        let mut ctx = Context::default();
        for a in authors {
            let a = a.as_ref().trim();
            if a.is_empty() || crate::dedupe::is_unknown_author(a) {
                continue;
            }
            ctx.authors.entry(name_key(a)).or_insert_with(|| a.to_string());
        }
        for p in publishers {
            let p = p.as_ref().trim();
            let key = words_key(p);
            if key.is_empty() || key == "unknown" {
                continue;
            }
            ctx.publishers.entry(key).or_insert_with(|| p.to_string());
        }
        ctx
    }

    /// Adds the user's `filename_pattern`. The shipped default and an empty
    /// pattern are ignored (see the module doc); an invalid one is an error.
    pub fn with_user_pattern(mut self, pattern: &str) -> Result<Context, regex::Error> {
        let pattern = pattern.trim();
        if pattern.is_empty() || pattern == lexmechanic_utils::config::GlobalPrefs::default().filename_pattern {
            return Ok(self);
        }
        self.user_pattern = Some(Regex::new(pattern)?);
        Ok(self)
    }

    fn known_author(&self, name: &str) -> Option<&str> {
        self.authors.get(&name_key(name)).map(String::as_str)
    }

    fn known_publisher(&self, name: &str) -> Option<&str> {
        self.publishers.get(&words_key(name)).map(String::as_str)
    }
}

lazy_static! {
    static ref EXTENSION: Regex = Regex::new(r"(?i)\.(pdf|epub|mobi|azw3?|djvu?|cbz|cbr|cb7|txt|rtf|docx?|fb2|lit|chm|html?|odt|prc|kfx)$").unwrap();
    static ref COPY_COUNTER: Regex = Regex::new(r"(?i)(?:\s*[-\s]\s*copy)?\s*\(\d{1,3}\)\s*$").unwrap();
    static ref COPY_WORD: Regex = Regex::new(r"(?i)\s+-\s+copy\s*$").unwrap();
    static ref LEADING_BRACKET: Regex = Regex::new(r"^\s*[\[\(]([^\]\)]{1,60})[\]\)]\s*[-–—]*\s*").unwrap();
    static ref TRAILING_BRACKET: Regex = Regex::new(r"\s*[\[\(]([^\]\)]{0,60})[\]\)]\s*$").unwrap();
    static ref SEPARATOR: Regex = Regex::new(r"\s+[-–—]+\s+").unwrap();
    static ref BY_AUTHOR: Regex = Regex::new(r"^(?P<title>.+?)\s+by\s+(?P<author>\S.*)$").unwrap();
    static ref NAME_JOIN: Regex = Regex::new(r"\s*;\s*|\s*&\s*|\s+and\s+").unwrap();
    static ref YEAR: Regex = Regex::new(r"^(?:19|20)\d{2}$").unwrap();
    static ref SERIES_PART: Regex = Regex::new(r"(?i)^(?P<name>.+?)[\s,:#]*(?:book|vol(?:ume)?\.?|part|no\.?|#)?\s*0*(?P<n>\d{1,3})$").unwrap();
    static ref VOLUME: Regex = Regex::new(r"(?i)^(?P<base>.+?)[,:]?\s+(?:vol(?:ume)?\.?|book|part|no\.|#)\s*(?P<n>\d{1,3}|[ivx]{1,4})$").unwrap();
    static ref NOISE: Regex = Regex::new(r"(?i)^(?:z-?lib(?:rary)?(?:\.org)?|libgen(?:\.\w+)?|ocr(?:'?d)?|retail|pdf|epub|mobi|scan(?:ned)?|bookmarked|searchable|hq|ebook|fixed|optimi[sz]ed|compressed|\d{1,3}|copy(?: \d+)?|www\..+|.+\.(?:com|org|net|info|io))$").unwrap();
    static ref INTERNAL_NAME: Regex = Regex::new(r"(?i)^(?:scan(?:ned)?|img|image|page|pages|doc|document|file|book|untitled|new|copy|download|downloads|output|dsc|photo|pic|print|export|ebook|noname|no name)[\s_.\-]*\d*$").unwrap();
    static ref COMMA_NAME: Regex = Regex::new(r"^(?P<last>[^,\s]+),\s*(?P<first>\S.*)$").unwrap();
    static ref CALIBRE_FOLDER: Regex = Regex::new(r"\(\d+\)\s*$").unwrap();
}

/// Words that mark a phrase as a title rather than a person.
const TITLE_WORDS: &[&str] = &[
    "the", "of", "and", "a", "an", "to", "in", "on", "for", "with", "from", "at", "guide", "handbook", "manual", "book", "books", "rules", "rulebook", "edition", "revised", "core", "adventure", "adventures", "campaign", "setting", "module", "supplement", "players", "player's", "dungeon",
    "dungeons", "dragons", "world", "worlds", "without", "number", "tales", "chronicles", "complete", "essential", "ultimate", "advanced", "basic", "volume", "vol", "part", "programming", "introduction", "learning", "journal", "magazine", "issue", "cookbook", "encyclopedia", "dictionary",
    "bestiary", "monster", "monsters", "compendium", "collection", "anthology", "atlas", "primer", "reference", "workbook", "edition,", "series", "trilogy",
];

/// Lower-case particles inside a name.
const PARTICLES: &[&str] = &["van", "von", "de", "del", "della", "di", "da", "du", "la", "le", "bin", "ibn", "al", "el", "der", "den", "ten", "ter", "st", "st."];

fn is_year(s: &str) -> bool {
    YEAR.is_match(s.trim())
}

fn year_iso(year: &str) -> Value {
    json!(format!("{}-01-01T00:00:00+00:00", year.trim()))
}

/// Whether one word can be part of a name: capitalized (or a particle, an initial, a suffix).
fn name_like_word(w: &str) -> bool {
    let mut chars = w.chars();
    let Some(first) = chars.next() else { return false };
    if PARTICLES.contains(&w.to_lowercase().as_str()) {
        return true;
    }
    first.is_uppercase() && w.chars().all(|c| c.is_alphabetic() || matches!(c, '\'' | '’' | '-' | '.'))
}

fn is_initial(w: &str) -> bool {
    let t = w.trim_end_matches('.');
    !t.is_empty() && t.split('.').all(|p| p.chars().count() == 1 && p.chars().all(char::is_uppercase))
}

/// What reading a phrase as authors gave.
struct NameRead {
    /// How much like a person's name it looks, 0..1.
    likeness: f32,
    /// The names, in the library's spelling when it knows them.
    names: Vec<String>,
    /// Every name is one the library (or the folder) knows.
    known: bool,
}

impl Context {
    /// How much `text` looks like one or more person's names.
    ///
    /// `folder_authors` are the [`name_key`]s of the book's author folders.
    fn read_names(&self, text: &str, folder_authors: &HashSet<String>) -> NameRead {
        let text = text.trim();
        let parts: Vec<&str> = NAME_JOIN.split(text).map(str::trim).filter(|p| !p.is_empty()).collect();
        if parts.is_empty() {
            return NameRead { likeness: 0.0, names: Vec::new(), known: false };
        }
        let mut likeness = 1.0f32;
        let mut names = Vec::new();
        let mut known = true;
        for part in parts {
            let (score, name, part_known) = self.read_one_name(part, folder_authors);
            likeness = likeness.min(score);
            known &= part_known;
            names.push(name);
        }
        NameRead { likeness, names, known }
    }

    fn read_one_name(&self, part: &str, folder_authors: &HashSet<String>) -> (f32, String, bool) {
        let mut name = part.trim().to_string();
        // `Crawford, Kevin` is `Kevin Crawford`, but `Programming Rust, 2nd Edition` is not a name.
        if let Some(c) = COMMA_NAME.captures(&name) {
            let (last, first) = (c["last"].to_string(), c["first"].to_string());
            let first_words: Vec<&str> = first.split_whitespace().collect();
            if (1..=3).contains(&first_words.len()) && first_words.iter().all(|w| name_like_word(w)) && name_like_word(&last) {
                name = format!("{first} {last}");
            }
        }
        if let Some(known) = self.known_author(&name) {
            return (0.9, known.to_string(), true);
        }
        if folder_authors.contains(&name_key(&name)) {
            return (0.95, name, true);
        }
        if name.chars().any(|c| c.is_ascii_digit()) {
            return (0.0, name, false);
        }
        let words: Vec<&str> = name.split_whitespace().collect();
        let n = words.len();
        if n == 0 || n > 4 {
            return (0.05, name, false);
        }
        if !words.iter().all(|w| name_like_word(w)) {
            return (0.05, name, false);
        }
        if n == 1 {
            return (0.15, name, false);
        }
        let mut score: f32 = if n == 4 { 0.4 } else { 0.45 };
        if words.iter().any(|w| is_initial(w)) || words.last().is_some_and(|w| matches!(w.to_lowercase().trim_end_matches('.'), "jr" | "sr" | "iii" | "ii")) {
            score += 0.1;
        }
        if words.iter().any(|w| TITLE_WORDS.contains(&w.to_lowercase().as_str())) {
            score = (score - 0.25).max(0.1);
        }
        (score, name, false)
    }
}

pub(crate) fn is_junk_stem(stem: &str) -> bool {
    let s = stem.trim();
    s.is_empty() || !s.chars().any(char::is_alphabetic) || INTERNAL_NAME.is_match(s) || crate::junk_metadata::is_junk_title(s) || s.chars().filter(|c| c.is_alphanumeric()).count() < 2
}

/// The file name without its extension, with separators turned into spaces and
/// copy counters removed. See the module doc.
fn clean_stem(file_name: &str) -> String {
    let mut s = EXTENSION.replace(file_name.trim(), "").into_owned();
    s = s.replace('_', " ");
    if !s.contains(' ') && s.matches('.').count() >= 2 {
        s = s.replace('.', " ");
    }
    s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    loop {
        let next = COPY_COUNTER.replace(&s, "").trim().to_string();
        let next = COPY_WORD.replace(&next, "").trim().to_string();
        if next == s {
            break;
        }
        s = next;
    }
    s
}

fn split_path(path: &str) -> (Vec<String>, String) {
    let mut parts: Vec<String> = path.split(['/', '\\']).map(str::trim).filter(|p| !p.is_empty() && *p != ".").map(str::to_string).collect();
    let file = parts.pop().unwrap_or_default();
    (parts, file)
}

/// The folders of `path`, outermost first, without the file name.
pub fn folders_of(path: &str) -> Vec<String> {
    split_path(path).0
}

/// What the name `rel_path` (relative to the library, `/` or `\` separated) and
/// its `folder_names` say about the book. See the module doc. `folder_names` is
/// normally [`folders_of`]`(rel_path)`, outermost first.
pub fn parse(rel_path: &str, folder_names: &[String], ctx: &Context) -> Vec<FieldGuess> {
    let (_, file) = split_path(rel_path);
    let stem = clean_stem(&file);

    if let Some(user) = ctx.user_pattern.as_ref().and_then(|re| user_pattern_guesses(re, &stem)) {
        return user;
    }
    if is_junk_stem(&stem) {
        return Vec::new();
    }

    // The author and publisher folders, and their evidence.
    let mut folder_authors: HashSet<String> = HashSet::new();
    let mut folder_author: Option<String> = None;
    let mut folder_publisher: Option<String> = None;
    for folder in folder_names.iter().rev() {
        if CALIBRE_FOLDER.is_match(folder) {
            continue;
        }
        if folder_author.is_none() {
            if let Some(a) = ctx.known_author(folder) {
                folder_author = Some(a.to_string());
                folder_authors.insert(name_key(a));
            }
        }
        if folder_publisher.is_none() {
            folder_publisher = ctx.known_publisher(folder).map(str::to_string);
        }
    }

    let mut title: Option<(String, f32, String)> = None;
    let mut authors: Option<(Vec<String>, f32, String)> = None;
    let mut publisher: Option<(String, f32, String)> = None;
    let mut pubdate: Option<(Value, f32, String)> = None;
    let mut series: Option<(String, f32, String)> = None;
    let mut series_index: Option<(f64, f32, String)> = None;

    let mut rest = stem.clone();

    // `[Publisher] Title`
    if let Some(c) = LEADING_BRACKET.captures(&rest) {
        let inner = c[1].trim().to_string();
        let end = c.get(0).map_or(0, |m| m.end());
        let remaining = rest[end..].trim().to_string();
        if !remaining.is_empty() && !NOISE.is_match(&inner) {
            let mut take = true;
            if is_year(&inner) {
                pubdate = Some((year_iso(&inner), 0.45, format!("the year [{inner}] before the title")));
            } else if let Some(p) = ctx.known_publisher(&inner) {
                publisher = Some((p.to_string(), 0.6, format!("[{inner}] before the title is a publisher in your library")));
            } else if let Some(a) = ctx.known_author(&inner) {
                authors = Some((vec![a.to_string()], 0.55, format!("[{inner}] before the title is an author in your library")));
            } else if !inner.chars().any(|c| c.is_ascii_digit()) && inner.chars().any(char::is_alphabetic) {
                publisher = Some((inner.clone(), 0.45, format!("[{inner}] before the title")));
            } else {
                take = false;
            }
            if take {
                rest = remaining;
            }
        }
    }

    // Trailing `(2019)`, `(Author)`, `(z-lib.org)`.
    for _ in 0..4 {
        let Some(c) = TRAILING_BRACKET.captures(&rest) else { break };
        let inner = c[1].trim().to_string();
        let start = c.get(0).map_or(rest.len(), |m| m.start());
        let before = rest[..start].trim().to_string();
        if before.is_empty() {
            break;
        }
        if is_year(&inner) {
            if pubdate.is_none() {
                pubdate = Some((year_iso(&inner), 0.45, format!("the year ({inner}) after the title")));
            }
        } else if NOISE.is_match(&inner) {
            // A tag a scraper added.
        } else if let Some(p) = ctx.known_publisher(&inner) {
            if publisher.is_none() {
                publisher = Some((p.to_string(), 0.55, format!("({inner}) after the title is a publisher in your library")));
            }
        } else {
            let read = ctx.read_names(&inner, &folder_authors);
            if authors.is_none() && read.likeness >= NAME_FLOOR {
                let score = 0.25 + 0.4 * read.likeness;
                authors = Some((read.names, score, format!("({inner}) after the title looks like an author's name")));
            } else {
                break;
            }
        }
        rest = before;
    }

    // The core: `A - B`, `A - B - C`, `Title by Author`, or just a title.
    let parts: Vec<String> = SEPARATOR.split(&rest).map(|p| p.trim().to_string()).filter(|p| !p.is_empty() && !NOISE.is_match(p)).collect();
    fn set_title(text: String, score: f32, why: &str, title: &mut Option<(String, f32, String)>) {
        *title = Some((text, score, why.to_string()));
    }
    match parts.len() {
        0 => {}
        1 => {
            let only = &parts[0];
            match BY_AUTHOR.captures(only).filter(|c| authors.is_none() && ctx.read_names(&c["author"], &folder_authors).likeness >= NAME_FLOOR) {
                Some(c) => {
                    let read = ctx.read_names(&c["author"], &folder_authors);
                    set_title(c["title"].trim().to_string(), 0.45, "the text before \"by\"", &mut title);
                    authors = Some((read.names, 0.25 + 0.4 * read.likeness, format!("\"by {}\" in the file name", c["author"].trim())));
                }
                None => set_title(only.clone(), 0.4, "the file name", &mut title),
            }
        }
        2 => {
            let (left, right) = (&parts[0], &parts[1]);
            if publisher.is_none() && ctx.known_publisher(left).is_some() && ctx.known_publisher(right).is_none() {
                publisher = Some((ctx.known_publisher(left).unwrap_or(left).to_string(), 0.55, format!("{left:?} before the title is a publisher in your library")));
                set_title(right.clone(), 0.5, "the file name after the publisher", &mut title);
            } else if publisher.is_none() && ctx.known_publisher(right).is_some() && ctx.known_publisher(left).is_none() {
                publisher = Some((ctx.known_publisher(right).unwrap_or(right).to_string(), 0.55, format!("{right:?} after the title is a publisher in your library")));
                set_title(left.clone(), 0.5, "the file name before the publisher", &mut title);
            } else if authors.is_some() {
                // The author was given in brackets; the dash is part of the title.
                set_title(rest.clone(), 0.45, "the file name", &mut title);
            } else {
                let (l, r) = (ctx.read_names(left, &folder_authors), ctx.read_names(right, &folder_authors));
                let both_names = l.likeness >= NAME_FLOOR && r.likeness >= NAME_FLOOR;
                if l.likeness < NAME_FLOOR && r.likeness < NAME_FLOOR {
                    set_title(rest.clone(), 0.4, "the file name", &mut title);
                } else if both_names && (l.likeness - r.likeness).abs() < NAME_MARGIN {
                    // Could go either way; the library's own `Title - Author` order is the guess.
                    set_title(left.clone(), AMBIGUOUS, "both sides of the dash look like names", &mut title);
                    authors = Some((r.names, AMBIGUOUS, format!("{right:?} could be the author or the title: both sides look like names")));
                } else if l.likeness > r.likeness {
                    set_title(right.clone(), if l.known { 0.55 } else { 0.5 }, "after \"Author - \"", &mut title);
                    authors = Some((l.names, 0.25 + 0.4 * l.likeness, if l.known { format!("{left:?} before the dash is an author in your library") } else { format!("{left:?} before the dash looks like a name") }));
                } else {
                    set_title(left.clone(), if r.known { 0.55 } else { 0.5 }, "before \" - Author\"", &mut title);
                    authors = Some((r.names, 0.25 + 0.4 * r.likeness, if r.known { format!("{right:?} after the dash is an author in your library") } else { format!("{right:?} after the dash looks like a name") }));
                }
            }
        }
        n => {
            let first = ctx.read_names(&parts[0], &folder_authors);
            let last = ctx.read_names(&parts[n - 1], &folder_authors);
            let first_wins = first.likeness >= NAME_FLOOR && (last.likeness < NAME_FLOOR || first.likeness - last.likeness >= NAME_MARGIN);
            let last_wins = last.likeness >= NAME_FLOOR && (first.likeness < NAME_FLOOR || last.likeness - first.likeness >= NAME_MARGIN);
            let series_hit = SERIES_PART.captures(&parts[1]).filter(|_| n == 3 && first_wins && authors.is_none());
            if let Some(c) = series_hit {
                let index: f64 = c["n"].parse().unwrap_or(1.0);
                series = Some((c["name"].trim().to_string(), 0.4, format!("{:?} between author and title ends in a number", parts[1])));
                series_index = Some((index, 0.4, format!("the number in {:?}", parts[1])));
                authors = Some((first.names, 0.25 + 0.4 * first.likeness, format!("{:?} at the start of \"Author - Series 03 - Title\"", parts[0])));
                set_title(parts[2].clone(), 0.5, "the last part of \"Author - Series 03 - Title\"", &mut title);
            } else if authors.is_none() && last_wins {
                set_title(parts[..n - 1].join(" - "), 0.5, "everything before the author at the end", &mut title);
                authors = Some((last.names, 0.25 + 0.4 * last.likeness, if last.known { format!("{:?} at the end is an author in your library", parts[n - 1]) } else { format!("{:?} at the end looks like a name", parts[n - 1]) }));
            } else if authors.is_none() && first_wins {
                set_title(parts[1..].join(" - "), 0.5, "everything after the author at the start", &mut title);
                authors = Some((first.names, 0.25 + 0.4 * first.likeness, if first.known { format!("{:?} at the start is an author in your library", parts[0]) } else { format!("{:?} at the start looks like a name", parts[0]) }));
            } else {
                set_title(rest.clone(), 0.3, "the file name", &mut title);
            }
        }
    }

    // A title that is a catalogue code (`MR1494.ch4`) is not worth proposing.
    if let Some((t, _, _)) = &title {
        if !crate::retitle::looks_like_title(t) {
            title = None;
        }
    }

    // `Title, Vol. 2`
    if let Some((t, _, _)) = &title {
        if series.is_none() {
            if let Some(c) = VOLUME.captures(t) {
                let n = &c["n"];
                let index = n.parse::<f64>().ok().or_else(|| roman(n));
                if let Some(index) = index {
                    series = Some((c["base"].trim().to_string(), 0.35, format!("\"{}\" looks like volume {index} of {:?}", c.get(0).map_or("", |m| m.as_str()), c["base"].trim())));
                    series_index = Some((index, 0.35, "the volume number in the title".to_string()));
                }
            }
        }
    }

    // Folders.
    if let Some(folder) = &folder_author {
        match &mut authors {
            Some((names, score, why)) if names.iter().any(|n| name_key(n) == name_key(folder)) => {
                *score = (*score + 0.1).min(FILENAME_SCORE_CAP);
                why.push_str(" and the author folder agrees");
            }
            Some(_) => {}
            None => authors = Some((vec![folder.clone()], 0.5, "the folder name is an author in your library".to_string())),
        }
    }
    if let Some(folder) = &folder_publisher {
        match &mut publisher {
            Some((name, score, why)) if words_key(name) == words_key(folder) => {
                *score = (*score + 0.1).min(FILENAME_SCORE_CAP);
                why.push_str(" and the publisher folder agrees");
            }
            Some(_) => {}
            None => publisher = Some((folder.clone(), 0.45, "the folder name is a publisher in your library".to_string())),
        }
    }

    let mut out = Vec::new();
    if let Some((t, s, why)) = title {
        out.push(FieldGuess::new("title", json!(t), s, why));
    }
    if let Some((a, s, why)) = authors {
        if !a.is_empty() {
            out.push(FieldGuess::new("authors", json!(a), s, why));
        }
    }
    if let Some((v, s, why)) = series {
        out.push(FieldGuess::new("series", json!(v), s, why));
    }
    if let Some((v, s, why)) = series_index {
        out.push(FieldGuess::new("series_index", json!(v), s, why));
    }
    if let Some((v, s, why)) = publisher {
        out.push(FieldGuess::new("publisher", json!(v), s, why));
    }
    if let Some((v, s, why)) = pubdate {
        out.push(FieldGuess::new("pubdate", v, s, why));
    }
    out
}

fn roman(s: &str) -> Option<f64> {
    match s.to_lowercase().as_str() {
        "i" => Some(1.0),
        "ii" => Some(2.0),
        "iii" => Some(3.0),
        "iv" => Some(4.0),
        "v" => Some(5.0),
        "vi" => Some(6.0),
        "vii" => Some(7.0),
        "viii" => Some(8.0),
        "ix" => Some(9.0),
        "x" => Some(10.0),
        _ => None,
    }
}

/// Guesses from the user's own pattern, or `None` when it does not match or
/// captures nothing usable.
fn user_pattern_guesses(re: &Regex, stem: &str) -> Option<Vec<FieldGuess>> {
    let c = re.captures(stem)?;
    let group = |name: &str| c.name(name).map(|m| m.as_str().trim().to_string()).filter(|s| !s.is_empty());
    let why = |what: &str| format!("{what} from your filename pattern");
    let mut out = Vec::new();
    if let Some(t) = group("title") {
        out.push(FieldGuess::new("title", json!(t), 0.6, why("title")));
    }
    if let Some(a) = group("author") {
        let names: Vec<String> = NAME_JOIN.split(&a).map(|n| n.trim().to_string()).filter(|n| !n.is_empty()).collect();
        if !names.is_empty() {
            out.push(FieldGuess::new("authors", json!(names), 0.6, why("author")));
        }
    }
    if let Some(s) = group("series") {
        out.push(FieldGuess::new("series", json!(s), 0.6, why("series")));
    }
    if let Some(i) = group("series_index").and_then(|i| i.parse::<f64>().ok()) {
        out.push(FieldGuess::new("series_index", json!(i), 0.6, why("series number")));
    }
    if let Some(p) = group("publisher") {
        out.push(FieldGuess::new("publisher", json!(p), 0.6, why("publisher")));
    }
    if let Some(y) = group("published").and_then(|p| p.split(|c: char| !c.is_ascii_digit()).find(|part| is_year(part)).map(str::to_string)) {
        out.push(FieldGuess::new("pubdate", year_iso(&y), 0.6, why("year")));
    }
    (!out.is_empty()).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> Context {
        Context::new(["Kevin Crawford", "Frank Herbert", "J. R. R. Tolkien", "Unknown"], ["Sine Nomine", "Wizards of the Coast", "O'Reilly"])
    }

    fn guess(path: &str) -> HashMap<String, FieldGuess> {
        parse(path, &folders_of(path), &ctx()).into_iter().map(|g| (g.field.clone(), g)).collect()
    }

    fn title(g: &HashMap<String, FieldGuess>) -> Option<&str> {
        g.get("title").and_then(|t| t.value.as_str())
    }

    fn authors(g: &HashMap<String, FieldGuess>) -> Vec<String> {
        g.get("authors").and_then(|a| a.value.as_array()).map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default()
    }

    /// `(file name, title, authors)`; `None` title means no title guess.
    #[allow(clippy::type_complexity)]
    const TABLE: &[(&str, Option<&str>, &[&str])] = &[
        ("Stars Without Number - Revised Edition - Kevin Crawford.pdf", Some("Stars Without Number - Revised Edition"), &["Kevin Crawford"]),
        ("[Sine Nomine] Worlds Without Number.pdf", Some("Worlds Without Number"), &[]),
        ("D&D 5e - Player's Handbook (2014).pdf", Some("D&D 5e - Player's Handbook"), &[]),
        ("Crawford_Kevin_-_Red_Tide.pdf", Some("Red Tide"), &["Kevin Crawford"]),
        ("Programming Rust, 2nd Edition.pdf", Some("Programming Rust, 2nd Edition"), &[]),
        ("Dune - Frank Herbert.pdf", Some("Dune"), &["Frank Herbert"]),
        ("Frank Herbert - Dune.pdf", Some("Dune"), &["Frank Herbert"]),
        ("Frank_Herbert_-_Dune_Messiah.epub", Some("Dune Messiah"), &["Frank Herbert"]),
        ("Dune Messiah (Frank Herbert).pdf", Some("Dune Messiah"), &["Frank Herbert"]),
        ("The Hobbit - J.R.R. Tolkien.epub", Some("The Hobbit"), &["J. R. R. Tolkien"]),
        ("Herbert, Frank - Children of Dune.pdf", Some("Children of Dune"), &["Frank Herbert"]),
        ("Learning Rust (2019).pdf", Some("Learning Rust"), &[]),
        ("Pathfinder 2e - Core Rulebook.pdf", Some("Pathfinder 2e - Core Rulebook"), &[]),
        ("Mystery Title by Jane Doe.pdf", Some("Mystery Title"), &["Jane Doe"]),
        ("Dragon.Heist.Adventure.Guide.pdf", Some("Dragon Heist Adventure Guide"), &[]),
        ("Foundation vol 2.pdf", Some("Foundation vol 2"), &[]),
        ("Foundation, Vol. 3.pdf", Some("Foundation, Vol. 3"), &[]),
        ("Ender's Game, 3rd Edition.pdf", Some("Ender's Game, 3rd Edition"), &[]),
        ("Cyberpunk Red [Core Rulebook] (z-lib.org).pdf", Some("Cyberpunk Red [Core Rulebook]"), &[]),
        ("Sine Nomine - Worlds Without Number.pdf", Some("Worlds Without Number"), &[]),
        ("O'Reilly - Programming Rust (2021).pdf", Some("Programming Rust"), &[]),
        ("Frank Herbert - Dune Chronicles 02 - Dune Messiah.pdf", Some("Dune Messiah"), &["Frank Herbert"]),
        ("Silent Legion (1).pdf", Some("Silent Legion"), &[]),
        ("Red Tide - Kevin Crawford - retail.pdf", Some("Red Tide"), &["Kevin Crawford"]),
        ("scan0001.pdf", None, &[]),
        ("Document (3).pdf", None, &[]),
        ("IMG_0042.pdf", None, &[]),
        ("Untitled.pdf", None, &[]),
        ("12345.pdf", None, &[]),
        ("Microsoft Word - Document1.pdf", None, &[]),
        ("MR1494.ch4.pdf", None, &[]),
    ];

    #[test]
    fn a_table_of_real_looking_names_gives_the_title_and_authors_expected() {
        for (name, want_title, want_authors) in TABLE {
            let g = guess(name);
            assert_eq!(title(&g), *want_title, "title of {name:?}: {g:?}");
            assert_eq!(authors(&g), want_authors.iter().map(|a| a.to_string()).collect::<Vec<_>>(), "authors of {name:?}: {g:?}");
            for guess in g.values() {
                assert!(guess.score <= FILENAME_SCORE_CAP && guess.score > 0.0, "{name:?} {guess:?}: a file name alone stays at Medium or lower");
                assert!(!guess.why.is_empty());
            }
        }
        assert!(TABLE.len() >= 25);
    }

    #[test]
    fn junk_names_make_no_guesses_at_all() {
        for name in ["scan0001.pdf", "Document (3).pdf", "IMG_0042.pdf", "Untitled.pdf", "12345.pdf", "Microsoft Word - Document1.pdf", "New Document.pdf", "Scan_12.pdf", "a.pdf"] {
            assert!(guess(name).is_empty(), "{name:?} {:?}", guess(name));
        }
    }

    #[test]
    fn publishers_years_series_and_editions_are_read() {
        let g = guess("[Sine Nomine] Worlds Without Number.pdf");
        assert_eq!(g["publisher"].value, json!("Sine Nomine"));
        assert!(g["publisher"].score >= 0.55);
        let g = guess("[Some Press] Worlds Without Number.pdf");
        assert_eq!(g["publisher"].value, json!("Some Press"), "an unknown publisher in brackets is still a guess");
        assert!(g["publisher"].score < 0.5, "but a weaker one");

        let g = guess("D&D 5e - Player's Handbook (2014).pdf");
        assert_eq!(g["pubdate"].value, json!("2014-01-01T00:00:00+00:00"));
        assert!(!g.contains_key("authors"), "Player's Handbook is not a person: {g:?}");

        let g = guess("Frank Herbert - Dune Chronicles 02 - Dune Messiah.pdf");
        assert_eq!((g["series"].value.clone(), g["series_index"].value.clone()), (json!("Dune Chronicles"), json!(2.0)));

        let g = guess("Foundation, Vol. 3.pdf");
        assert_eq!((g["series"].value.clone(), g["series_index"].value.clone()), (json!("Foundation"), json!(3.0)));
        assert!(g["series"].score < 0.4, "a volume marker is weak evidence");
        assert!(!guess("Programming Rust, 2nd Edition.pdf").contains_key("series"), "an edition is not a volume");
    }

    #[test]
    fn a_known_author_wins_and_an_unknown_pair_stays_low() {
        let g = guess("Crawford_Kevin_-_Red_Tide.pdf");
        assert!(g["authors"].score >= 0.55, "{g:?}");
        // Neither side is in the library and both look like names: do not guess high.
        let g = guess("Jane Doe - Mystery Title.pdf");
        assert!(g["title"].score <= 0.25 && g["authors"].score <= 0.25, "{g:?}");
        // One side a name, the other not: a modest guess.
        let g = guess("Jane Doe - Programming Rust.pdf");
        assert_eq!((title(&g), authors(&g)), (Some("Programming Rust"), vec!["Jane Doe".to_string()]));
        assert!(g["authors"].score > 0.35 && g["authors"].score < 0.5, "{g:?}");
        // Digits are never a name, so the other side is the only candidate: a modest guess.
        let g = guess("Area 51 - Red Tide.pdf");
        assert_eq!(title(&g), Some("Area 51"));
        assert!(g["authors"].score < 0.5, "{g:?}");
    }

    #[test]
    fn folders_are_evidence_and_calibre_id_folders_are_skipped() {
        let path = "Kevin Crawford/Red Tide (12)/Red Tide - Kevin Crawford.pdf";
        let g = guess(path);
        assert_eq!((title(&g), authors(&g)), (Some("Red Tide"), vec!["Kevin Crawford".to_string()]));
        assert_eq!(g["authors"].score, FILENAME_SCORE_CAP, "the file name and the folder agree: {g:?}");
        assert!(g["authors"].why.contains("folder"));

        let g = guess("Sine Nomine/Silent Legion.pdf");
        assert_eq!((title(&g), g["publisher"].value.clone()), (Some("Silent Legion"), json!("Sine Nomine")));
        assert!((g["publisher"].score - 0.45).abs() < 1e-6);

        // A name that gives no author takes the folder's.
        let g = guess("Frank Herbert/Dune Messiah.pdf");
        assert_eq!((title(&g), authors(&g)), (Some("Dune Messiah"), vec!["Frank Herbert".to_string()]));
        assert!((g["authors"].score - 0.5).abs() < 1e-6, "{g:?}");

        // Folder names that match nothing say nothing; the id folder is not a title.
        let g = guess("Misc/Red Tide (12)/scan0001.pdf");
        assert!(g.is_empty());
    }

    #[test]
    fn the_users_pattern_is_used_when_it_differs_from_the_default() {
        let default = lexmechanic_utils::config::GlobalPrefs::default().filename_pattern;
        let plain = Context::new(Vec::<String>::new(), Vec::<String>::new()).with_user_pattern(&default).unwrap();
        assert!(plain.user_pattern.is_none(), "the shipped default is not evidence");
        assert!(Context::default().with_user_pattern("(unclosed").is_err());

        let user = Context::default().with_user_pattern(r"(?P<author>[^-]+?) - (?P<series>.+?) (?P<series_index>\d+) - (?P<title>.+?) \((?P<published>\d{4})\)").unwrap();
        let g: HashMap<String, FieldGuess> = parse("Ann Lee - Star Saga 4 - The Long Night (1999).pdf", &[], &user).into_iter().map(|g| (g.field.clone(), g)).collect();
        assert_eq!(g["title"].value, json!("The Long Night"));
        assert_eq!(g["authors"].value, json!(["Ann Lee"]));
        assert_eq!((g["series"].value.clone(), g["series_index"].value.clone()), (json!("Star Saga"), json!(4.0)));
        assert_eq!(g["pubdate"].value, json!("1999-01-01T00:00:00+00:00"));
        assert!(g.values().all(|x| x.score == 0.6 && x.why.contains("pattern")));
        // A name the pattern does not match falls back to the built-in patterns.
        let g = parse("Dune - Frank Herbert.pdf", &[], &user);
        assert!(g.iter().any(|x| x.field == "title" && x.value == json!("Dune")), "{g:?}");
        // Underscores are spaces for the pattern, as in calibre.
        let g = parse("Ann_Lee_-_Star_Saga_4_-_The_Long_Night_(1999).pdf", &[], &user);
        assert!(g.iter().any(|x| x.field == "series_index"), "{g:?}");
    }
}
