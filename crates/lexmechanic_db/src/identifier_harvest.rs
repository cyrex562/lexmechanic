//! Finds a book's ISBN in the text of the PDF itself.
//!
//! Many PDFs carry no ISBN in their metadata, but print one on the copyright
//! page: near the front of a trade book, sometimes at the back of an RPG book
//! or a technical book. This module reads the text layer of the first
//! [`FRONT_PAGES`] and last [`BACK_PAGES`] pages, finds every checksum-valid
//! ISBN on them, and ranks the candidates by where they appear.
//!
//! The result is evidence, not a decision. One file can print several ISBNs:
//! the print and ebook editions, the hardcover and the paperback, or *other*
//! books in a bibliography or an advert at the back. Callers turn the best
//! candidate into a proposal that a person (or a confident threshold) accepts.
//! Nothing here writes to the library.
//!
//! Lexmechanic-specific: calibre has no equivalent.

use std::collections::HashMap;
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::dedupe::normalize_isbn;

/// Pages read from the front of the document (title, copyright, contents).
pub const FRONT_PAGES: usize = 15;
/// Pages read from the back (colophons, and RPG and technical books that
/// print the ISBN on the back cover or the last page).
pub const BACK_PAGES: usize = 5;
/// Characters of context kept on each side of a match, for scoring and for
/// the snippet shown to the reviewer.
const CONTEXT_CHARS: usize = 80;

/// The 0-based pages whose text is read, for a document of `page_count`
/// pages: the first [`FRONT_PAGES`] and the last [`BACK_PAGES`], without
/// repeats, in order.
pub fn identifier_page_indices(page_count: usize) -> Vec<usize> {
    let mut pages: Vec<usize> = (0..page_count.min(FRONT_PAGES)).collect();
    let back_start = page_count.saturating_sub(BACK_PAGES).max(pages.len());
    pages.extend(back_start..page_count);
    pages
}

/// The text of one page, as read by the PDF worker.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PageText {
    /// 0-based page index.
    pub index: usize,
    pub text: String,
}

/// Where one candidate ISBN was found, and the text around it.
#[derive(Debug, Clone)]
pub struct IsbnSighting<'a> {
    /// Up to [`CONTEXT_CHARS`] characters before the match.
    pub before: &'a str,
    /// The text that matched, as printed (hyphens and spaces kept).
    pub raw: &'a str,
    /// Up to [`CONTEXT_CHARS`] characters after the match.
    pub after: &'a str,
    /// 0-based page index.
    pub page: usize,
    pub page_count: usize,
    /// How many distinct valid ISBNs are printed on this same page.
    pub isbns_on_page: usize,
}

/// One ISBN found in the file, with the best evidence for it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct IsbnCandidate {
    /// Validated, normalised to ISBN-13.
    pub isbn13: String,
    /// The highest [`score_sighting`] over all its sightings, 0.0..=1.0.
    pub score: f32,
    /// 0-based page of the best sighting.
    pub page: usize,
    /// The best sighting with its context, for the reviewer.
    pub snippet: String,
    /// How many times it was printed across the pages read.
    pub occurrences: u32,
}

fn isbn_like() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    // A run of digits that may be split by single hyphens or spaces and may
    // end in X: wide enough for "978-0-306-40615-7", "0 306 40615 2" and
    // "080442957X". The checksum in `normalize_isbn` rejects the page
    // numbers, prices and printing lines this also matches.
    RE.get_or_init(|| Regex::new(r"\d(?:[\- ]?\d){8,16}(?:[\- ]?[\dXx])?").expect("a valid regex"))
}

fn floor_char_boundary(s: &str, mut i: usize) -> usize {
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn ceil_char_boundary(s: &str, mut i: usize) -> usize {
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

fn digit_group() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[\dXx]+").expect("a valid regex"))
}

/// Every valid ISBN printed in `text`: `(isbn13, start, end)` byte ranges.
///
/// A run like "ISBN 978-0-306-40615-7 2019" swallows the year, and the whole
/// run fails the checksum. So a run that is not itself an ISBN is retried as
/// every span of whole digit groups holding 10 or 13 characters, left to
/// right, without overlapping a span already taken.
fn isbns_in(text: &str) -> Vec<(String, usize, usize)> {
    let mut out = Vec::new();
    for m in isbn_like().find_iter(text) {
        if let Some(isbn) = normalize_isbn(m.as_str()) {
            out.push((isbn, m.start(), m.end()));
            continue;
        }
        let groups: Vec<(usize, usize)> = digit_group().find_iter(m.as_str()).map(|g| (m.start() + g.start(), m.start() + g.end())).collect();
        let mut i = 0;
        'outer: while i < groups.len() {
            let mut chars = 0;
            for j in i..groups.len() {
                chars += groups[j].1 - groups[j].0;
                if chars > 13 {
                    break;
                }
                if chars == 10 || chars == 13 {
                    if let Some(isbn) = normalize_isbn(&text[groups[i].0..groups[j].1]) {
                        out.push((isbn, groups[i].0, groups[j].1));
                        i = j + 1;
                        continue 'outer;
                    }
                }
            }
            i += 1;
        }
    }
    out
}

/// Every valid ISBN in `pages`, merged per ISBN and ranked best first. A
/// candidate's score is its best sighting's [`score_sighting`].
pub fn find_isbn_candidates(pages: &[PageText], page_count: usize) -> Vec<IsbnCandidate> {
    let mut by_isbn: HashMap<String, IsbnCandidate> = HashMap::new();
    for page in pages {
        let found = isbns_in(&page.text);
        let distinct = found.iter().map(|(i, _, _)| i.as_str()).collect::<std::collections::HashSet<_>>().len();
        for (isbn, start, end) in found {
            let text = &page.text;
            let before = &text[floor_char_boundary(text, start.saturating_sub(CONTEXT_CHARS))..start];
            let after = &text[end..ceil_char_boundary(text, (end + CONTEXT_CHARS).min(text.len()))];
            let sighting = IsbnSighting { before, raw: &text[start..end], after, page: page.index, page_count, isbns_on_page: distinct };
            let score = score_sighting(&sighting).clamp(0.0, 1.0);
            let snippet = format!("{}[{}]{}", before.split_whitespace().collect::<Vec<_>>().join(" "), sighting.raw, after.split_whitespace().collect::<Vec<_>>().join(" "));
            let entry = by_isbn.entry(isbn.clone()).or_insert_with(|| IsbnCandidate { isbn13: isbn, score: -1.0, page: page.index, snippet: String::new(), occurrences: 0 });
            entry.occurrences += 1;
            if score > entry.score {
                entry.score = score;
                entry.page = page.index;
                entry.snippet = snippet;
            }
        }
    }
    let mut out: Vec<IsbnCandidate> = by_isbn.into_values().collect();
    out.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.page.cmp(&b.page)).then(a.isbn13.cmp(&b.isbn13)));
    out
}

/// What [`harvest_pdf`] found in one file.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Harvest {
    pub page_count: usize,
    /// Pages read that had no text layer: a scan with no OCR. Equal to the
    /// pages read means the file needs OCR before it can be harvested.
    pub pages_without_text: usize,
    pub pages_read: usize,
    /// Best first.
    pub isbns: Vec<IsbnCandidate>,
}

/// Reads the identifier pages of the PDF at `path`, through `pool` (a crash in
/// PDFium kills a worker, not the caller) or in this process when `pool` is
/// `None`, and ranks the ISBNs printed on them. `Err` is a reason to record
/// against the file: unreadable, crashed, timed out, or PDFium missing.
pub fn harvest_pdf(pool: Option<&crate::pdf_worker::Pool>, path: &std::path::Path) -> Result<Harvest, String> {
    use crate::pdf_worker::{handle, Reply, Request};
    let request = Request { path: path.to_string_lossy().into_owned(), identifier_text: true, ..Default::default() };
    let response = match pool {
        Some(pool) => match pool.run(request) {
            Reply::Done(response) => response,
            Reply::Crashed(why) => return Err(format!("the PDF reader crashed: {why}")),
            Reply::TimedOut => return Err("the PDF reader timed out".to_string()),
            Reply::SpawnFailed(why) => return Err(format!("no PDF reader could be started: {why}")),
        },
        None => handle(&request),
    };
    if let Some(error) = response.error {
        return Err(error);
    }
    let pages = response.identifier_pages.unwrap_or_default();
    let page_count = response.page_count.unwrap_or(0);
    Ok(Harvest {
        page_count,
        pages_without_text: pages.iter().filter(|p| p.text.trim().is_empty()).count(),
        pages_read: pages.len(),
        isbns: find_isbn_candidates(&pages, page_count),
    })
}

/// How likely one sighting is to be *this* book's own ISBN, 0.0..=1.0.
///
/// Every sighting has already passed the checksum, so this judges only where
/// the number sits.
pub fn score_sighting(s: &IsbnSighting<'_>) -> f32 {
    let before = s.before.to_lowercase();
    let after = s.after.to_lowercase();
    let around = format!("{before} {after}");
    // The label sits right before the number: "ISBN", "ISBN-13:", "ISBN 13".
    let label_window: String = before.chars().rev().take(16).collect::<Vec<_>>().into_iter().rev().collect();
    let on_a_back_page = s.page + BACK_PAGES >= s.page_count && s.page >= FRONT_PAGES;

    // Additive from a neutral base, so each signal's weight reads on its own
    // and a reviewer can follow why a score is what it is.
    let mut score: f32 = 0.35;
    if label_window.contains("isbn") {
        score += 0.30;
    }
    const COPYRIGHT_PAGE: &[&str] = &["©", "copyright", "all rights reserved", "printed in", "published by", "first published", "first edition", "library of congress", "cataloging-in-publication", "cataloguing"];
    if COPYRIGHT_PAGE.iter().any(|w| around.contains(w)) {
        score += 0.20;
    }
    // Other books' ISBNs: reading lists, adverts, catalogs.
    const OTHER_BOOKS: &[&str] = &["bibliography", "references", "further reading", "also available", "also by", "see also", "other titles", "available from", "catalog", "catalogue", "recommended"];
    if OTHER_BOOKS.iter().any(|w| around.contains(w)) {
        score -= 0.35;
    }
    if s.page < 6 {
        score += 0.10;
    } else if on_a_back_page {
        score -= 0.05;
    }
    score -= match s.isbns_on_page {
        0..=2 => 0.0, // a print + ebook pair is normal
        3 => 0.10,
        _ => 0.25,
    };
    // A label naming the digital edition fits a PDF best; a print-only label
    // is still likely this book, just another edition of it.
    let label_after: String = after.chars().take(24).collect();
    if ["ebook", "e-book", "pdf", "electronic", "digital"].iter().any(|w| label_after.contains(w)) {
        score += 0.05;
    }
    score.clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(index: usize, text: &str) -> PageText {
        PageText { index, text: text.to_string() }
    }

    #[test]
    fn reads_the_front_and_back_pages_once_each() {
        assert_eq!(identifier_page_indices(3), vec![0, 1, 2]);
        assert_eq!(identifier_page_indices(18), (0..18).collect::<Vec<_>>());
        let pages = identifier_page_indices(300);
        assert_eq!(pages.len(), FRONT_PAGES + BACK_PAGES);
        assert_eq!(&pages[FRONT_PAGES..], &[295, 296, 297, 298, 299]);
    }

    #[test]
    fn finds_hyphenated_spaced_and_x_terminated_isbns() {
        let pages = [page(2, "ISBN 978-0-306-40615-7 (hardcover)\nISBN-10: 0 8044 2957 X")];
        let found: Vec<String> = find_isbn_candidates(&pages, 200).into_iter().map(|c| c.isbn13).collect();
        assert!(found.contains(&"9780306406157".to_string()), "{found:?}");
        assert!(found.contains(&"9780804429573".to_string()), "{found:?}");
    }

    #[test]
    fn a_neighbouring_number_does_not_hide_an_isbn() {
        let pages = [page(2, "First edition ISBN 978-0-306-40615-7 2019 printing 0 8044 2957 X 12")];
        let found: Vec<String> = find_isbn_candidates(&pages, 200).into_iter().map(|c| c.isbn13).collect();
        assert!(found.contains(&"9780306406157".to_string()), "{found:?}");
        assert!(found.contains(&"9780804429573".to_string()), "{found:?}");
    }

    #[test]
    fn rejects_numbers_that_fail_the_checksum() {
        let pages = [page(1, "Printed 10 9 8 7 6 5 4 3 2 1. Call 555 0123 4567. Order no. 978-0-306-40615-8")];
        assert!(find_isbn_candidates(&pages, 100).is_empty());
    }

    #[test]
    fn merges_repeats_and_keeps_a_snippet() {
        let pages = [page(3, "ISBN 978-0-306-40615-7"), page(298, "ISBN 9780306406157 Printed in the USA")];
        let found = find_isbn_candidates(&pages, 300);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].occurrences, 2);
        assert!(found[0].snippet.contains("[978"), "{}", found[0].snippet);
    }

    // The ranking cases `score_sighting` should get right. They fail until
    // it is written.

    #[test]
    fn a_labelled_copyright_page_isbn_beats_a_bibliography_entry() {
        let pages = [
            page(3, "Copyright © 2019 Sine Nomine Publishing. All rights reserved.\nISBN 978-0-306-40615-7\nPrinted in the USA"),
            page(296, "Bibliography\nSmith, J. Dungeons. Acme Press, 2001. 0-8044-2957-X"),
        ];
        let found = find_isbn_candidates(&pages, 300);
        assert_eq!(found[0].isbn13, "9780306406157", "{found:?}");
        assert!(found[0].score > found[1].score + 0.2, "{found:?}");
    }

    #[test]
    fn an_unlabelled_number_on_a_page_full_of_isbns_scores_low() {
        let list = "Also available:\n0-8044-2957-X\n978-0-306-40615-7\n978-1-56619-909-4\n978-0-262-13472-9";
        let found = find_isbn_candidates(&[page(299, list)], 300);
        assert!(found.iter().all(|c| c.score < 0.4), "{found:?}");
    }
}
