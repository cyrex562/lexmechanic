//! The "Find ISBNs" job: read the identifier pages of every PDF that has no
//! ISBN and record what it finds as proposals for the review queue
//! ([`crate::proposals`]). Nothing is written to a book unless the caller
//! asked for auto-accept.
//!
//! # Scope
//!
//! Books with a PDF format and no `isbn` identifier, optionally limited to
//! `book_ids` (a selection, or the books of a search). A book this job has
//! already examined is skipped on the next run, so an interrupted or
//! cancelled run **resumes** where it stopped and a rerun after new books were
//! added reads only the new ones. `rescan` forgets that and reads every book
//! again (for example after the scorer improved).
//!
//! # How it reads
//!
//! Like [`crate::pdf_similarity::fingerprint_pdfs`]: batches of books through
//! the shared PDF worker pool ([`PipelineOptions::pdf_pool`]), so a PDF that
//! crashes PDFium kills a worker and not the server. One file failing is
//! recorded in the report and the job moves on; a crash or a damaged file is
//! not read again until `rescan`. A missing PDF reader aborts the job, because
//! then every file would fail the same way.
//!
//! # What it proposes
//!
//! For each book whose pages show at least one valid ISBN, one
//! `identifiers:isbn` proposal (source `pdf-text`) for the top candidate, with
//! the snippet, the 1-based page, the number of occurrences and up to
//! [`MAX_ALTERNATIVES`] other candidates as `alternatives`. The score is the
//! top candidate's. The scorer decides how far to trust it ([`crate::identifier_harvest::score_sighting`]);
//! this job works with any score from 0 to 1.
//!
//! A book whose every page read has no text (a scan nobody ran OCR on) is
//! counted as `needs_ocr`; one with text but no ISBN as `no_isbn_found`.
//!
//! # Auto-accept
//!
//! With `auto_accept_above`, a proposal whose score is at least that **and**
//! whose lead over the second candidate is at least [`AUTO_ACCEPT_GAP`]
//! (beets-style: a near tie is never decided by the machine; no second
//! candidate counts as a clear lead) goes through the same accept path as a
//! person's, and stays in the queue as an accepted proposal decided by `auto`.
//!
//! Lexmechanic-specific: calibre has no equivalent.

use std::collections::{HashMap, HashSet};

use anyhow::{bail, Result};
use serde::Serialize;
use serde_json::{json, Value};

use crate::cache::Cache;
use crate::identifier_harvest::{harvest_pdf, Harvest};
use crate::proposals::{self, NewProposal, ProposalStore, Selection};
use crate::scan_pipeline::{format_file_path, parallel_map, JobControl, PipelineOptions};

/// The job's name in the store's `examined` table and the run ids.
pub const JOB: &str = "find-isbns";
/// The `source` of the proposals it makes.
pub const SOURCE: &str = "pdf-text";
/// The field it proposes.
pub const FIELD: &str = "identifiers:isbn";
/// How far the top candidate must lead the second to be auto-accepted.
pub const AUTO_ACCEPT_GAP: f32 = 0.15;
/// Other candidates kept as alternatives on a proposal.
pub const MAX_ALTERNATIVES: usize = 4;
/// Failures listed in the report (the count is always complete).
const MAX_REPORTED: usize = 100;
/// PDFium is not thread-safe in this process: with no worker pool, one at a time.
const IN_PROCESS_WORKERS: usize = 1;

#[derive(Debug, Clone, Default)]
pub struct FindIsbnsOptions {
    /// Only these books; `None` is the whole library.
    pub book_ids: Option<Vec<i32>>,
    /// Auto-accept proposals scoring at least this, with a clear lead.
    pub auto_accept_above: Option<f32>,
    /// Read books a previous run already examined.
    pub rescan: bool,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct FindIsbnsReport {
    pub run_id: String,
    /// Books in scope without an ISBN, before skipping the ones already examined.
    pub in_scope: usize,
    /// Skipped because an earlier run examined them.
    pub already_examined: usize,
    /// Books read this run.
    pub examined: usize,
    /// Proposals recorded.
    pub proposed: usize,
    /// Of those, accepted by the auto-accept threshold.
    pub auto_accepted: usize,
    /// Found an ISBN, but one the owner rejected before (or one already pending).
    pub not_proposed_again: usize,
    /// Every page read had no text: needs OCR before it can be read.
    pub needs_ocr: usize,
    pub no_isbn_found: usize,
    pub failed_count: usize,
    /// `(file, why)`, the first few.
    pub failed: Vec<(String, String)>,
    /// Listed in the library but not on disk.
    pub missing_count: usize,
    pub cancelled: bool,
}

struct Candidate {
    book_id: i32,
    folder: String,
    name: String,
    format: String,
}

/// The PDFs of books with no ISBN identifier, by book id.
fn candidates(cache: &Cache, scope: Option<&HashSet<i32>>) -> Result<Vec<Candidate>> {
    let conn = cache.backend.conn.lock().unwrap();
    let mut stmt = conn.prepare(
        "SELECT b.id, b.path, d.name, d.format FROM books b
         JOIN data d ON d.book = b.id AND UPPER(d.format) = 'PDF'
         WHERE NOT EXISTS (SELECT 1 FROM identifiers i WHERE i.book = b.id AND i.type = 'isbn' AND TRIM(i.val) <> '')
         ORDER BY b.id",
    )?;
    let rows = stmt.query_map([], |r| Ok(Candidate { book_id: r.get(0)?, folder: r.get(1)?, name: r.get(2)?, format: r.get(3)? }))?;
    let mut out = Vec::new();
    for row in rows {
        let row = row?;
        if scope.is_none_or(|s| s.contains(&row.book_id)) {
            out.push(row);
        }
    }
    Ok(out)
}

enum Read {
    Missing,
    Failed(String),
    Done(Harvest),
}

/// The proposal for a harvest with at least one ISBN, and whether auto-accept
/// may take it.
fn proposal_for(run_id: &str, book_id: i32, harvest: &Harvest) -> Option<(NewProposal, f32)> {
    let top = harvest.isbns.first()?;
    let alternatives: Vec<Value> = harvest.isbns.iter().skip(1).take(MAX_ALTERNATIVES).map(|c| json!({"value": c.isbn13, "score": c.score, "page": c.page + 1, "snippet": c.snippet})).collect();
    let gap = harvest.isbns.get(1).map_or(1.0, |second| top.score - second.score);
    let proposal = NewProposal {
        run_id: run_id.to_string(),
        book_id,
        field: FIELD.to_string(),
        old_value: Value::Null,
        new_value: json!(top.isbn13),
        source: SOURCE.to_string(),
        evidence: json!({"snippet": top.snippet, "page": top.page + 1, "occurrences": top.occurrences, "alternatives": alternatives, "pages_read": harvest.pages_read, "page_count": harvest.page_count}),
        score: top.score,
    };
    Some((proposal, gap))
}

/// Runs the job. See the module doc.
pub fn find_isbns(cache: &Cache, options: &PipelineOptions, control: &JobControl, request: &FindIsbnsOptions) -> Result<FindIsbnsReport> {
    use std::sync::atomic::Ordering;
    control.set_phase("finding ISBNs");
    let started = std::time::Instant::now();
    let library = cache.backend.library_path.clone();
    let store = ProposalStore::open(&library)?;
    let run_id = proposals::new_run_id("fix");
    let mut report = FindIsbnsReport { run_id: run_id.clone(), ..Default::default() };

    let scope: Option<HashSet<i32>> = request.book_ids.as_ref().map(|ids| ids.iter().copied().collect());
    let mut todo = candidates(cache, scope.as_ref())?;
    report.in_scope = todo.len();
    if request.rescan {
        store.clear_examined(JOB)?;
    } else {
        let done = store.examined(JOB)?;
        todo.retain(|c| !done.contains(&c.book_id));
    }
    report.already_examined = report.in_scope - todo.len();
    control.total.store(todo.len() as u64, Ordering::Relaxed);
    if todo.is_empty() {
        return Ok(report);
    }
    let pool = options.pdf_pool.resolve(options.pdf_workers);
    if pool.is_none() && !lexmechanic_ebooks::pdf::rasterize::is_available() {
        bail!("finding ISBNs needs the PDFium library, which was not found (run `cargo xtask fetch-pdfium` or set {})", lexmechanic_ebooks::pdf::rasterize::LIBRARY_PATH_VAR);
    }
    let workers = match &pool {
        Some(pool) => pool.workers(),
        None => IN_PROCESS_WORKERS,
    };

    for chunk in todo.chunks(options.batch_size.max(1)) {
        if control.is_cancelled() {
            break;
        }
        let results = parallel_map(chunk, workers, control, |c| {
            let Some(path) = format_file_path(&library, &c.folder, &c.name, &c.format) else { return Read::Missing };
            match harvest_pdf(pool.as_deref(), &path) {
                Ok(harvest) => Read::Done(harvest),
                Err(why) => Read::Failed(format!("{}: {why}", path.display())),
            }
        });

        let mut new: Vec<NewProposal> = Vec::new();
        let mut gaps: Vec<f32> = Vec::new();
        let mut marks: Vec<(i32, String)> = Vec::new();
        for (c, result) in chunk.iter().zip(results) {
            let Some(result) = result else { continue };
            report.examined += 1;
            control.enriched.fetch_add(1, Ordering::Relaxed);
            match result {
                Read::Missing => {
                    report.missing_count += 1;
                    control.errors.fetch_add(1, Ordering::Relaxed);
                    // Not marked: the file may come back.
                }
                Read::Failed(why) => {
                    // No PDF reader at all would fail every remaining file the
                    // same way; stop instead of marking the library as examined.
                    if why.contains("no PDF reader could be started") {
                        bail!("{why}");
                    }
                    report.failed_count += 1;
                    control.errors.fetch_add(1, Ordering::Relaxed);
                    if report.failed.len() < MAX_REPORTED {
                        report.failed.push((format!("book {}", c.book_id), why));
                    }
                    marks.push((c.book_id, "failed".to_string()));
                }
                Read::Done(harvest) => match proposal_for(&run_id, c.book_id, &harvest) {
                    Some((proposal, gap)) => {
                        new.push(proposal);
                        gaps.push(gap);
                        marks.push((c.book_id, "found".to_string()));
                    }
                    None if harvest.pages_read > 0 && harvest.pages_without_text == harvest.pages_read => {
                        report.needs_ocr += 1;
                        marks.push((c.book_id, "needs_ocr".to_string()));
                    }
                    None => {
                        report.no_isbn_found += 1;
                        marks.push((c.book_id, "no_isbn".to_string()));
                    }
                },
            }
        }

        let added = store.add(&new)?;
        report.proposed += added.added;
        report.not_proposed_again += added.skipped_rejected + added.skipped_pending;
        control.added.fetch_add(added.added as u64, Ordering::Relaxed);
        store.mark_examined(JOB, &marks)?;

        if let Some(threshold) = request.auto_accept_above {
            let ids: Vec<i64> = added.added_ids.iter().zip(&added.added_index).filter(|(_, &i)| new[i].score >= threshold && gaps[i] >= AUTO_ACCEPT_GAP).map(|(id, _)| *id).collect();
            if !ids.is_empty() {
                let accepted = proposals::accept(cache, &store, &Selection::Ids(ids), &HashMap::new(), "auto")?;
                report.auto_accepted += accepted.applied;
            }
        }
        options.batch_done(control);
    }
    control.add_time("find_isbns", started.elapsed());
    report.cancelled = control.is_cancelled();
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identifier_harvest::IsbnCandidate;
    use crate::proposals::{Filter, Status};
    use crate::scan_pipeline::PipelineOptions;

    /// A one-page-per-string PDF with real, selectable text (render mode 0).
    /// `None` makes a page with a drawn rectangle and no text at all, like a
    /// scan without OCR.
    pub(crate) fn text_pdf(pages: &[Option<&str>]) -> Vec<u8> {
        let mut out = b"%PDF-1.4\n".to_vec();
        let mut offsets: Vec<usize> = Vec::new();
        let mut object = |out: &mut Vec<u8>, body: String| {
            offsets.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", offsets.len()).as_bytes());
        };
        let n = pages.len();
        object(&mut out, "<< /Type /Catalog /Pages 2 0 R >>".into());
        let kids: String = (0..n).map(|i| format!("{} 0 R ", 5 + 2 * i)).collect();
        object(&mut out, format!("<< /Type /Pages /Kids [{kids}] /Count {n} >>"));
        object(&mut out, "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into());
        for (i, text) in pages.iter().enumerate() {
            let content = match text {
                Some(t) => format!("BT /F1 12 Tf 40 700 Td ({}) Tj ET\n", t.replace(['(', ')', '\\'], "")),
                None => "0.5 g 40 40 500 700 re f\n".to_string(),
            };
            object(&mut out, format!("<< /Length {} >>\nstream\n{content}endstream", content.len()));
            object(&mut out, format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 3 0 R >> >> /Contents {} 0 R >>", 4 + 2 * i));
        }
        let xref = out.len();
        out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len() + 1).as_bytes());
        for o in &offsets {
            out.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", offsets.len() + 1).as_bytes());
        out
    }

    fn library() -> (tempfile::TempDir, Cache) {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::new(dir.path()).unwrap();
        (dir, cache)
    }

    fn add_pdf(dir: &std::path::Path, cache: &Cache, name: &str, bytes: &[u8]) -> i32 {
        let source = dir.join(format!("src-{name}.pdf"));
        std::fs::write(&source, bytes).unwrap();
        let mut meta = lexmechanic_ebooks::metadata::MetaInformation::default();
        meta.title = name.to_string();
        cache.add_book(&source, &meta).unwrap()
    }

    fn in_process() -> PipelineOptions {
        PipelineOptions { pdf_pool: crate::pdf_worker::PdfPoolChoice::InProcess, ..PipelineOptions::with_workers(1) }
    }

    fn candidate(isbn: &str, score: f32) -> IsbnCandidate {
        IsbnCandidate { isbn13: isbn.to_string(), score, page: 1, snippet: format!("x [{isbn}] y"), occurrences: 1 }
    }

    #[test]
    fn a_harvest_becomes_one_proposal_with_alternatives_and_a_gap() {
        let harvest = Harvest {
            page_count: 200,
            pages_without_text: 0,
            pages_read: 20,
            isbns: vec![candidate("9780306406157", 0.9), candidate("9780804429573", 0.6), candidate("9781234567897", 0.2), candidate("9780000000002", 0.1), candidate("9780000000019", 0.1), candidate("9780000000026", 0.1)],
        };
        let (p, gap) = proposal_for("fix-1", 7, &harvest).unwrap();
        assert_eq!((p.book_id, p.field.as_str(), p.source.as_str(), p.new_value.clone(), p.score), (7, "identifiers:isbn", "pdf-text", json!("9780306406157"), 0.9));
        assert!((gap - 0.3).abs() < 1e-6);
        assert_eq!(p.evidence["page"], 2, "pages are 1-based for people");
        assert_eq!(p.evidence["alternatives"].as_array().unwrap().len(), MAX_ALTERNATIVES);
        assert_eq!(p.evidence["alternatives"][0]["value"], "9780804429573");
        assert!(proposal_for("fix-1", 7, &Harvest::default()).is_none());
        // A lone candidate has a clear lead.
        let single = Harvest { isbns: vec![candidate("9780306406157", 0.5)], ..Default::default() };
        assert_eq!(proposal_for("fix-1", 7, &single).unwrap().1, 1.0);
    }

    /// Needs PDFium; skips without it, as the fingerprint tests do.
    #[test]
    fn the_job_proposes_the_isbn_printed_on_page_two_and_counts_a_textless_pdf_as_needing_ocr() {
        if !lexmechanic_ebooks::pdf::rasterize::is_available() {
            eprintln!("skipping: no PDFium library available");
            return;
        }
        let (dir, cache) = library();
        let with_isbn = add_pdf(dir.path(), &cache, "with", &text_pdf(&[Some("A Title Page"), Some("Copyright 2019. ISBN 978-0-306-40615-7. First printing."), Some("Chapter one")]));
        let scan = add_pdf(dir.path(), &cache, "scan", &text_pdf(&[None, None, None]));
        let plain = add_pdf(dir.path(), &cache, "plain", &text_pdf(&[Some("No numbers at all here"), Some("Nor here")]));
        let has_isbn = add_pdf(dir.path(), &cache, "has", &text_pdf(&[Some("ISBN 978-0-306-40615-7")]));
        cache.set_field(has_isbn, "identifiers", "isbn:9780804429573").unwrap();

        let report = find_isbns(&cache, &in_process(), &JobControl::new(), &FindIsbnsOptions::default()).unwrap();
        assert_eq!((report.in_scope, report.examined, report.proposed, report.needs_ocr, report.no_isbn_found, report.failed_count), (3, 3, 1, 1, 1, 0), "{report:?}");
        assert_eq!(report.auto_accepted, 0);

        let store = ProposalStore::open(dir.path()).unwrap();
        let page = store.list(&Filter::default(), 0, 10).unwrap();
        assert_eq!(page.total, 1);
        let p = &page.items[0];
        assert_eq!((p.book_id, p.field.as_str(), p.new_value.clone(), p.status, p.source.as_str()), (with_isbn, "identifiers:isbn", json!("9780306406157"), Status::Pending, "pdf-text"));
        assert_eq!(p.evidence["page"], 2);
        assert!(p.evidence["snippet"].as_str().unwrap().contains("[978-0-306-40615-7]"), "{}", p.evidence);
        assert_eq!(p.run_id, report.run_id);
        assert_eq!(cache.field_for(with_isbn, "identifiers").unwrap().unwrap_or_default(), "", "nothing was written");
        let _ = (scan, plain);

        // A rerun has nothing new to read; `rescan` reads everything again but
        // does not duplicate the pending proposal.
        let again = find_isbns(&cache, &in_process(), &JobControl::new(), &FindIsbnsOptions::default()).unwrap();
        assert_eq!((again.already_examined, again.examined), (3, 0));
        let rescan = find_isbns(&cache, &in_process(), &JobControl::new(), &FindIsbnsOptions { rescan: true, ..Default::default() }).unwrap();
        assert_eq!((rescan.examined, rescan.proposed, rescan.not_proposed_again), (3, 0, 1), "{rescan:?}");
        assert_eq!(store.list(&Filter::default(), 0, 10).unwrap().total, 1);
    }

    #[test]
    fn auto_accept_writes_through_the_accept_path_and_scope_limits_the_books() {
        if !lexmechanic_ebooks::pdf::rasterize::is_available() {
            eprintln!("skipping: no PDFium library available");
            return;
        }
        let (dir, cache) = library();
        let a = add_pdf(dir.path(), &cache, "a", &text_pdf(&[Some("ISBN 978-0-306-40615-7")]));
        let b = add_pdf(dir.path(), &cache, "b", &text_pdf(&[Some("ISBN 978-0-8044-2957-3")]));
        // Only `a` is in scope. Every candidate scores the same placeholder
        // 0.5 until the scorer exists, which clears this threshold; a single
        // candidate has a clear lead.
        let report = find_isbns(&cache, &in_process(), &JobControl::new(), &FindIsbnsOptions { book_ids: Some(vec![a]), auto_accept_above: Some(0.0), rescan: false }).unwrap();
        assert_eq!((report.in_scope, report.proposed, report.auto_accepted), (1, 1, 1), "{report:?}");
        assert_eq!(cache.field_for(a, "identifiers").unwrap().unwrap(), "isbn:9780306406157");
        assert_eq!(cache.field_for(b, "identifiers").unwrap().unwrap_or_default(), "");
        let store = ProposalStore::open(dir.path()).unwrap();
        let accepted = store.list(&Filter { status: Some(Status::Accepted), ..Default::default() }, 0, 10).unwrap();
        assert_eq!((accepted.total, accepted.items[0].decided_by.as_deref()), (1, Some("auto")));
        // `a` now has an ISBN, so it is out of scope for the next run.
        let next = find_isbns(&cache, &in_process(), &JobControl::new(), &FindIsbnsOptions { auto_accept_above: Some(0.99), ..Default::default() }).unwrap();
        assert_eq!((next.in_scope, next.proposed, next.auto_accepted), (1, 1, 0), "a threshold above the score leaves it pending: {next:?}");
    }

    #[test]
    fn a_missing_pdf_is_reported_and_a_cancel_stops_before_reading() {
        if !lexmechanic_ebooks::pdf::rasterize::is_available() {
            eprintln!("skipping: no PDFium library available");
            return;
        }
        let (dir, cache) = library();
        let a = add_pdf(dir.path(), &cache, "a", &text_pdf(&[Some("ISBN 978-0-306-40615-7")]));
        let b = add_pdf(dir.path(), &cache, "b", &text_pdf(&[Some("ISBN 978-0-8044-2957-3")]));
        for info in cache.format_file_info(b).unwrap() {
            std::fs::remove_file(info.path).unwrap();
        }
        let report = find_isbns(&cache, &in_process(), &JobControl::new(), &FindIsbnsOptions::default()).unwrap();
        assert_eq!((report.missing_count, report.proposed), (1, 1), "{report:?}");
        let _ = a;

        let control = JobControl::new();
        control.cancel();
        let cancelled = find_isbns(&cache, &in_process(), &control, &FindIsbnsOptions { rescan: true, ..Default::default() }).unwrap();
        assert!(cancelled.cancelled);
        assert_eq!(cancelled.examined, 0);
    }
}
