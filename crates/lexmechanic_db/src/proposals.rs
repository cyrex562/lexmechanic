//! The review queue: scored metadata proposals that wait for a person (or a
//! confident threshold) before anything is written to the library.
//!
//! Every automated step that can tell what a book's metadata *should* be --
//! the ISBN read off a copyright page, later a catalog match, a title taken
//! from a file name -- records a **proposal** here instead of writing. The
//! owner reviews them in bulk and accepts or rejects; accepting is what writes,
//! through the same engine path as every other bulk edit. See
//! `docs/CURATION_ROADMAP.md` section 2, "The core idea".
//!
//! # Where it lives
//!
//! `<library>/.lexmechanic/proposals.sqlite`, a sidecar of its own rather than
//! tables in `metadata.db`: proposals are working state, a rebuild of the
//! library from the change log must not need them, and a library opened by
//! calibre must not see them. It uses a rollback journal with `synchronous=FULL`
//! rather than WAL, because the library may sit on a network share (WAL needs
//! shared memory that SMB and NFS do not give) and the write rate is low.
//!
//! # A proposal
//!
//! `field` names what would change: `identifiers:isbn` (one identifier of the
//! book's identifier map), and later `title`, `authors`, `publisher`.
//! `old_value` is what the book held when the proposal was made and `new_value`
//! what it proposes, both JSON (`null` for "nothing"). `evidence` is JSON for
//! the reviewer: `{snippet, page, occurrences, alternatives: [{value, score,
//! ..}]}`, where `page` is **1-based**. `score` is 0.0..=1.0.
//!
//! `status` is `pending`, `accepted`, `rejected`, `superseded` (a newer
//! proposal for the same book and field replaced it) or `stale` (the book
//! changed after the proposal was made, so it was not written).
//!
//! # Rules the store enforces
//!
//! - A **rejected** `(book, field, new_value)` is never proposed again. Rejected
//!   rows are kept for ever for exactly this.
//! - A new proposal for a `(book, field)` **supersedes** an older pending one.
//!   The same pending value proposed again is left as it is.
//! - **Accepting** re-reads the book. If its current value is no longer the
//!   proposal's `old_value`, the proposal is marked `stale` and nothing is
//!   written. Everything else is written in **one** `set_fields_per_book` call:
//!   one transaction and one change-log batch however many books. The accept
//!   gets a batch id (`acc-...`), kept on its rows, and [`undo`] puts back the
//!   old values of exactly that batch (the books' other fields are untouched,
//!   and a book edited since is left alone).
//! - An `identifiers:<type>` proposal **merges** into the book's identifier map:
//!   the other identifiers are written back as they were.
//!
//! The read-compare-write of an accept is serialized within the process
//! ([`WRITE`]); another writer changing the same book in the few milliseconds
//! between the read and the write is not excluded (the write path has no
//! compare-and-set for identifiers), which is acceptable for a person-paced
//! review.
//!
//! Lexmechanic-specific: calibre has no equivalent.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{bail, Context, Result};
use rusqlite::{params_from_iter, types::Value as SqlValue, Connection};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::cache::Cache;

/// The sidecar's file name under `<library>/.lexmechanic`.
pub const PROPOSALS_DB_NAME: &str = "proposals.sqlite";

/// Serializes the read-compare-write of accept and undo within this process.
static WRITE: Mutex<()> = Mutex::new(());

/// Proposals per `IN (...)` list, below SQLite's variable limit.
const IN_CHUNK: usize = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Pending,
    Accepted,
    Rejected,
    Superseded,
    Stale,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Pending => "pending",
            Status::Accepted => "accepted",
            Status::Rejected => "rejected",
            Status::Superseded => "superseded",
            Status::Stale => "stale",
        }
    }

    pub fn parse(s: &str) -> Option<Status> {
        [Status::Pending, Status::Accepted, Status::Rejected, Status::Superseded, Status::Stale].into_iter().find(|v| v.as_str() == s)
    }
}

/// A proposal about to be recorded.
#[derive(Debug, Clone)]
pub struct NewProposal {
    pub run_id: String,
    pub book_id: i32,
    pub field: String,
    pub old_value: Value,
    pub new_value: Value,
    pub source: String,
    pub evidence: Value,
    pub score: f32,
}

/// A recorded proposal.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Proposal {
    pub id: i64,
    pub run_id: String,
    pub book_id: i32,
    pub field: String,
    pub old_value: Value,
    pub new_value: Value,
    pub source: String,
    pub evidence: Value,
    pub score: f64,
    pub status: Status,
    /// Unix seconds.
    pub created: i64,
    /// Unix seconds; when it was accepted, rejected, superseded or found stale.
    pub decided: Option<i64>,
    /// The accept it was written in, for [`undo`].
    pub batch: Option<String>,
    /// `user` or `auto` (an accept above the job's threshold).
    pub decided_by: Option<String>,
}

/// What [`ProposalStore::add`] did with a batch.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct AddReport {
    pub added: usize,
    /// Older pending proposals for the same book and field that these replaced.
    pub superseded: usize,
    /// Not recorded: the same value was rejected before.
    pub skipped_rejected: usize,
    /// Not recorded: the book already holds the proposed value.
    pub skipped_already_set: usize,
    /// Not recorded: the same value is already pending (it is left as it is).
    pub skipped_pending: usize,
    /// The ids of the proposals recorded, in the order given.
    pub added_ids: Vec<i64>,
    /// For each of `added_ids`, the index in the slice passed to `add`.
    pub added_index: Vec<usize>,
}

/// Which proposals. Every set field narrows the match.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq)]
#[serde(default)]
pub struct Filter {
    pub status: Option<Status>,
    pub source: Option<String>,
    pub field: Option<String>,
    pub run_id: Option<String>,
    pub book_id: Option<i32>,
    /// Inclusive.
    pub min_score: Option<f64>,
    /// Exclusive, so `min_score = 0.4, max_score = 0.8` and `max_score = 0.4`
    /// partition the scores.
    pub max_score: Option<f64>,
}

/// Which proposals an accept or reject acts on.
#[derive(Debug, Clone, PartialEq)]
pub enum Selection {
    Ids(Vec<i64>),
    /// Every **pending** proposal matching the filter (its `status` is ignored).
    Filter(Filter),
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Page {
    /// Matches in all, not just this page.
    pub total: i64,
    pub items: Vec<Proposal>,
}

/// Counts for the review screen's tabs and filters.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct Counts {
    /// By status, over the filter without its `status`.
    pub by_status: BTreeMap<String, i64>,
    /// By source, over the filter without its `source`.
    pub by_source: BTreeMap<String, i64>,
}

/// What an accept did.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct AcceptReport {
    pub applied: usize,
    pub stale: usize,
    pub failed: usize,
    /// The id of this accept, for [`undo`]. `None` when nothing was written.
    pub change_batch: Option<String>,
    pub applied_ids: Vec<i64>,
    pub stale_ids: Vec<i64>,
    /// `(proposal id, why)`; these stay pending.
    pub failures: Vec<(i64, String)>,
    /// Ids that were not pending (decided already, or no such proposal).
    pub skipped: usize,
}

/// What [`undo`] did.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct UndoReport {
    pub restored: usize,
    /// Left alone because the book holds something other than what the accept
    /// wrote (it was edited since), or no longer exists.
    pub skipped: usize,
    pub failed: usize,
}

/// The book's identifier map as `(type, value)` in stored order.
fn parse_identifiers(raw: &str) -> Vec<(String, String)> {
    raw.split(',').filter_map(|pair| pair.split_once(':')).map(|(k, v)| (k.trim().to_string(), v.trim().to_string())).filter(|(k, v)| !k.is_empty() && !v.is_empty()).collect()
}

fn join_identifiers(ids: &[(String, String)]) -> String {
    ids.iter().map(|(k, v)| format!("{k}:{v}")).collect::<Vec<_>>().join(",")
}

fn value_text(v: &Value) -> Option<String> {
    match v {
        Value::Null => None,
        Value::String(s) => Some(s.clone()).filter(|s| !s.is_empty()),
        other => Some(other.to_string()),
    }
}

/// The value a field holds in the library right now, as the JSON a proposal
/// compares against.
fn current_value(cache: &Cache, book_id: i32, field: &str) -> Result<Value> {
    if let Some(kind) = field.strip_prefix("identifiers:") {
        let raw = cache.field_for(book_id, "identifiers")?.unwrap_or_default();
        return Ok(parse_identifiers(&raw).into_iter().find(|(k, _)| k == kind).map_or(Value::Null, |(_, v)| Value::String(v)));
    }
    Ok(cache.field_for(book_id, field)?.filter(|s| !s.is_empty()).map_or(Value::Null, Value::String))
}

/// The sidecar. Cheap to open; a job opens one and keeps it.
pub struct ProposalStore {
    conn: Mutex<Connection>,
    path: PathBuf,
}

impl ProposalStore {
    /// Opens (creating, with its folder) the store of the library at `library`.
    pub fn open(library: &Path) -> Result<ProposalStore> {
        let dir = library.join(crate::constants::LIBRARY_HANDLE_DIR_NAME);
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let path = dir.join(PROPOSALS_DB_NAME);
        let conn = Connection::open(&path).with_context(|| format!("opening {}", path.display()))?;
        conn.busy_timeout(std::time::Duration::from_secs(30))?;
        conn.execute_batch(
            "PRAGMA journal_mode=DELETE;
             PRAGMA synchronous=FULL;
             CREATE TABLE IF NOT EXISTS proposals (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 run_id TEXT NOT NULL,
                 book_id INTEGER NOT NULL,
                 field TEXT NOT NULL,
                 old_value TEXT NOT NULL,
                 new_value TEXT NOT NULL,
                 source TEXT NOT NULL,
                 evidence TEXT NOT NULL,
                 score REAL NOT NULL,
                 status TEXT NOT NULL,
                 created INTEGER NOT NULL,
                 decided INTEGER,
                 batch TEXT,
                 decided_by TEXT
             );
             CREATE INDEX IF NOT EXISTS proposals_by_book ON proposals (book_id, field, status);
             CREATE INDEX IF NOT EXISTS proposals_by_status ON proposals (status, score DESC);
             CREATE INDEX IF NOT EXISTS proposals_by_batch ON proposals (batch);
             -- Books a job has already looked at, so a rerun resumes instead of
             -- reading every file again. `outcome` says what it found.
             CREATE TABLE IF NOT EXISTS examined (
                 job TEXT NOT NULL,
                 book_id INTEGER NOT NULL,
                 outcome TEXT NOT NULL,
                 at INTEGER NOT NULL,
                 PRIMARY KEY (job, book_id)
             );",
        )?;
        Ok(ProposalStore { conn: Mutex::new(conn), path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Records `proposals` in one transaction, applying the rules in the
    /// module doc: a rejected value is skipped, an older pending proposal for
    /// the same book and field is superseded.
    pub fn add(&self, proposals: &[NewProposal]) -> Result<AddReport> {
        let mut report = AddReport::default();
        if proposals.is_empty() {
            return Ok(report);
        }
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = crate::trash::now_secs();
        for (index, p) in proposals.iter().enumerate() {
            let new_text = serde_json::to_string(&p.new_value)?;
            let old_text = serde_json::to_string(&p.old_value)?;
            if p.new_value == p.old_value {
                report.skipped_already_set += 1;
                continue;
            }
            let rejected: i64 = tx.query_row(
                "SELECT COUNT(*) FROM proposals WHERE book_id = ?1 AND field = ?2 AND new_value = ?3 AND status = 'rejected'",
                rusqlite::params![p.book_id, p.field, new_text],
                |r| r.get(0),
            )?;
            if rejected > 0 {
                report.skipped_rejected += 1;
                continue;
            }
            let same_pending: i64 = tx.query_row(
                "SELECT COUNT(*) FROM proposals WHERE book_id = ?1 AND field = ?2 AND new_value = ?3 AND status = 'pending'",
                rusqlite::params![p.book_id, p.field, new_text],
                |r| r.get(0),
            )?;
            if same_pending > 0 {
                report.skipped_pending += 1;
                continue;
            }
            report.superseded += tx.execute(
                "UPDATE proposals SET status = 'superseded', decided = ?3 WHERE book_id = ?1 AND field = ?2 AND status = 'pending'",
                rusqlite::params![p.book_id, p.field, now],
            )?;
            tx.execute(
                "INSERT INTO proposals (run_id, book_id, field, old_value, new_value, source, evidence, score, status, created)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'pending', ?9)",
                rusqlite::params![p.run_id, p.book_id, p.field, old_text, new_text, p.source, serde_json::to_string(&p.evidence)?, f64::from(p.score.clamp(0.0, 1.0)), now],
            )?;
            report.added += 1;
            report.added_ids.push(tx.last_insert_rowid());
            report.added_index.push(index);
        }
        tx.commit()?;
        Ok(report)
    }

    /// `WHERE` clause and parameters for `filter`, leaving out the parts named
    /// in `skip_status` / `skip_source` (for [`ProposalStore::counts`]).
    fn where_clause(filter: &Filter, skip_status: bool, skip_source: bool) -> (String, Vec<SqlValue>) {
        let mut clauses: Vec<String> = Vec::new();
        let mut args: Vec<SqlValue> = Vec::new();
        if let (Some(status), false) = (filter.status, skip_status) {
            clauses.push("status = ?".into());
            args.push(status.as_str().to_string().into());
        }
        if let (Some(source), false) = (&filter.source, skip_source) {
            clauses.push("source = ?".into());
            args.push(source.clone().into());
        }
        if let Some(field) = &filter.field {
            clauses.push("field = ?".into());
            args.push(field.clone().into());
        }
        if let Some(run) = &filter.run_id {
            clauses.push("run_id = ?".into());
            args.push(run.clone().into());
        }
        if let Some(book) = filter.book_id {
            clauses.push("book_id = ?".into());
            args.push(i64::from(book).into());
        }
        if let Some(min) = filter.min_score {
            clauses.push("score >= ?".into());
            args.push(min.into());
        }
        if let Some(max) = filter.max_score {
            clauses.push("score < ?".into());
            args.push(max.into());
        }
        let sql = if clauses.is_empty() { String::new() } else { format!(" WHERE {}", clauses.join(" AND ")) };
        (sql, args)
    }

    fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Proposal> {
        let json = |i: usize| -> rusqlite::Result<Value> { Ok(serde_json::from_str(&r.get::<_, String>(i)?).unwrap_or(Value::Null)) };
        Ok(Proposal {
            id: r.get(0)?,
            run_id: r.get(1)?,
            book_id: r.get(2)?,
            field: r.get(3)?,
            old_value: json(4)?,
            new_value: json(5)?,
            source: r.get(6)?,
            evidence: json(7)?,
            score: r.get(8)?,
            status: Status::parse(&r.get::<_, String>(9)?).unwrap_or(Status::Stale),
            created: r.get(10)?,
            decided: r.get(11)?,
            batch: r.get(12)?,
            decided_by: r.get(13)?,
        })
    }

    const COLUMNS: &'static str = "id, run_id, book_id, field, old_value, new_value, source, evidence, score, status, created, decided, batch, decided_by";

    /// One page of the matches, best score first (then oldest first).
    pub fn list(&self, filter: &Filter, offset: usize, limit: usize) -> Result<Page> {
        let conn = self.conn.lock().unwrap();
        let (clause, args) = Self::where_clause(filter, false, false);
        let total: i64 = conn.query_row(&format!("SELECT COUNT(*) FROM proposals{clause}"), params_from_iter(args.iter()), |r| r.get(0))?;
        let mut args = args;
        args.push((limit.min(5000) as i64).into());
        args.push((offset as i64).into());
        let mut stmt = conn.prepare(&format!("SELECT {} FROM proposals{clause} ORDER BY score DESC, id ASC LIMIT ? OFFSET ?", Self::COLUMNS))?;
        let items = stmt.query_map(params_from_iter(args.iter()), Self::row)?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(Page { total, items })
    }

    /// The proposals with these ids, in id order. Unknown ids are absent.
    pub fn get(&self, ids: &[i64]) -> Result<Vec<Proposal>> {
        let conn = self.conn.lock().unwrap();
        let mut out = Vec::new();
        for chunk in ids.chunks(IN_CHUNK) {
            let marks = vec!["?"; chunk.len()].join(",");
            let mut stmt = conn.prepare(&format!("SELECT {} FROM proposals WHERE id IN ({marks}) ORDER BY id", Self::COLUMNS))?;
            out.extend(stmt.query_map(params_from_iter(chunk.iter()), Self::row)?.collect::<rusqlite::Result<Vec<_>>>()?);
        }
        out.sort_by_key(|p| p.id);
        out.dedup_by_key(|p| p.id);
        Ok(out)
    }

    /// The proposals written by the accept `batch`, in id order.
    pub fn batch(&self, batch: &str) -> Result<Vec<Proposal>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(&format!("SELECT {} FROM proposals WHERE batch = ?1 AND status = 'accepted' ORDER BY id", Self::COLUMNS))?;
        let rows = stmt.query_map([batch], Self::row)?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// The ids a selection names, pending ones only.
    pub fn pending_ids(&self, selection: &Selection) -> Result<Vec<i64>> {
        match selection {
            Selection::Ids(ids) => Ok(self.get(ids)?.into_iter().filter(|p| p.status == Status::Pending).map(|p| p.id).collect()),
            Selection::Filter(filter) => {
                let filter = Filter { status: Some(Status::Pending), ..filter.clone() };
                let conn = self.conn.lock().unwrap();
                let (clause, args) = Self::where_clause(&filter, false, false);
                let mut stmt = conn.prepare(&format!("SELECT id FROM proposals{clause} ORDER BY score DESC, id ASC"))?;
                let ids = stmt.query_map(params_from_iter(args.iter()), |r| r.get(0))?.collect::<rusqlite::Result<Vec<i64>>>()?;
                Ok(ids)
            }
        }
    }

    pub fn counts(&self, filter: &Filter) -> Result<Counts> {
        let conn = self.conn.lock().unwrap();
        let mut counts = Counts::default();
        for (column, skip_status, skip_source) in [("status", true, false), ("source", false, true)] {
            let (clause, args) = Self::where_clause(filter, skip_status, skip_source);
            let mut stmt = conn.prepare(&format!("SELECT {column}, COUNT(*) FROM proposals{clause} GROUP BY {column}"))?;
            let rows = stmt.query_map(params_from_iter(args.iter()), |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
            let target = if column == "status" { &mut counts.by_status } else { &mut counts.by_source };
            target.extend(rows);
        }
        Ok(counts)
    }

    /// Rejects the pending proposals in `selection`; how many were rejected.
    /// The rows are kept: they are what stops the value being proposed again.
    pub fn reject(&self, selection: &Selection, by: &str) -> Result<usize> {
        let ids = self.pending_ids(selection)?;
        self.set_status(&ids, Status::Rejected, None, by)
    }

    fn set_status(&self, ids: &[i64], status: Status, batch: Option<&str>, by: &str) -> Result<usize> {
        if ids.is_empty() {
            return Ok(0);
        }
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = crate::trash::now_secs();
        let mut changed = 0;
        for chunk in ids.chunks(IN_CHUNK) {
            let marks = vec!["?"; chunk.len()].join(",");
            let mut args: Vec<SqlValue> = vec![status.as_str().to_string().into(), now.into(), batch.map(str::to_string).into(), by.to_string().into()];
            args.extend(chunk.iter().map(|id| SqlValue::from(*id)));
            changed += tx.execute(&format!("UPDATE proposals SET status = ?, decided = ?, batch = ?, decided_by = ? WHERE status = 'pending' AND id IN ({marks})"), params_from_iter(args.iter()))?;
        }
        tx.commit()?;
        Ok(changed)
    }

    /// Books `job` has examined, for resuming.
    pub fn examined(&self, job: &str) -> Result<HashSet<i32>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT book_id FROM examined WHERE job = ?1")?;
        let ids = stmt.query_map([job], |r| r.get::<_, i32>(0))?.collect::<rusqlite::Result<HashSet<_>>>()?;
        Ok(ids)
    }

    /// Records what `job` found for each `(book, outcome)`, in one transaction.
    pub fn mark_examined(&self, job: &str, outcomes: &[(i32, String)]) -> Result<()> {
        if outcomes.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = crate::trash::now_secs();
        {
            let mut stmt = tx.prepare("INSERT OR REPLACE INTO examined (job, book_id, outcome, at) VALUES (?1, ?2, ?3, ?4)")?;
            for (book, outcome) in outcomes {
                stmt.execute(rusqlite::params![job, book, outcome, now])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Forgets what `job` examined, so the next run reads every book again.
    pub fn clear_examined(&self, job: &str) -> Result<()> {
        self.conn.lock().unwrap().execute("DELETE FROM examined WHERE job = ?1", [job])?;
        Ok(())
    }

    /// Replaces a pending proposal's value with another it listed as an
    /// alternative (the reviewer picked it). The score becomes the
    /// alternative's. Errors for a value the proposal does not offer.
    fn choose(&self, p: &Proposal, value: &Value) -> Result<()> {
        if *value == p.new_value {
            return Ok(());
        }
        let alternatives = p.evidence.get("alternatives").and_then(Value::as_array).cloned().unwrap_or_default();
        let Some(alt) = alternatives.iter().find(|a| a.get("value") == Some(value)).cloned() else {
            bail!("{value} is not one of the values this proposal offers");
        };
        let score = alt.get("score").and_then(Value::as_f64).unwrap_or(p.score);
        // The old top value becomes an alternative, so the choice can be undone.
        let mut evidence = p.evidence.clone();
        let mut alts: Vec<Value> = alternatives.into_iter().filter(|a| a.get("value") != Some(value)).collect();
        alts.insert(0, json!({"value": p.new_value, "score": p.score, "page": p.evidence.get("page"), "snippet": p.evidence.get("snippet")}));
        evidence["alternatives"] = Value::Array(alts);
        if let Some(page) = alt.get("page") {
            evidence["page"] = page.clone();
        }
        if let Some(snippet) = alt.get("snippet") {
            evidence["snippet"] = snippet.clone();
        }
        self.conn.lock().unwrap().execute(
            "UPDATE proposals SET new_value = ?2, evidence = ?3, score = ?4 WHERE id = ?1 AND status = 'pending'",
            rusqlite::params![p.id, serde_json::to_string(value)?, serde_json::to_string(&evidence)?, score],
        )?;
        Ok(())
    }
}

/// Accepts the pending proposals in `selection`: re-checks each against the
/// book, writes the ones still current in one batch, marks the rest `stale`.
/// `chosen` maps a proposal id to one of its alternatives to write instead of
/// its top value.
///
/// `by` is `user` or `auto`. See the module doc for the guarantees.
pub fn accept(cache: &Cache, store: &ProposalStore, selection: &Selection, chosen: &HashMap<i64, Value>, by: &str) -> Result<AcceptReport> {
    let _guard = WRITE.lock().unwrap();
    let wanted: Vec<i64> = match selection {
        Selection::Ids(ids) => ids.clone(),
        Selection::Filter(_) => store.pending_ids(selection)?,
    };
    let mut report = AcceptReport::default();
    let found = store.get(&wanted)?;
    report.skipped = wanted.iter().collect::<HashSet<_>>().len() - found.iter().filter(|p| p.status == Status::Pending).count();
    let mut pending: Vec<Proposal> = found.into_iter().filter(|p| p.status == Status::Pending).collect();

    // Apply the reviewer's choice among alternatives first.
    for p in &mut pending {
        if let Some(value) = chosen.get(&p.id) {
            match store.choose(p, value) {
                Ok(()) => {
                    if let Some(updated) = store.get(&[p.id])?.into_iter().next() {
                        *p = updated;
                    }
                }
                Err(e) => report.failures.push((p.id, format!("{e:#}"))),
            }
        }
    }
    let failed_choice: HashSet<i64> = report.failures.iter().map(|(id, _)| *id).collect();
    pending.retain(|p| !failed_choice.contains(&p.id));

    // Re-check against the book as it is now, and group the writes per book.
    struct Write {
        ids: Vec<i64>,
        identifiers: Option<Vec<(String, String)>>,
        fields: Vec<(String, String)>,
    }
    let mut writes: BTreeMap<i32, Write> = BTreeMap::new();
    let mut stale: Vec<i64> = Vec::new();
    for p in &pending {
        let current = match current_value(cache, p.book_id, &p.field) {
            Ok(v) => v,
            Err(e) => {
                report.failures.push((p.id, format!("{e:#}")));
                continue;
            }
        };
        if value_text(&current) != value_text(&p.old_value) {
            stale.push(p.id);
            continue;
        }
        let entry = writes.entry(p.book_id).or_insert_with(|| Write { ids: Vec::new(), identifiers: None, fields: Vec::new() });
        if let Some(kind) = p.field.strip_prefix("identifiers:") {
            let Some(value) = value_text(&p.new_value) else {
                report.failures.push((p.id, "an identifier proposal needs a value".to_string()));
                continue;
            };
            if kind.is_empty() || kind.contains([',', ':']) || value.contains(',') {
                report.failures.push((p.id, format!("{kind:?}: {value:?} cannot be stored as an identifier")));
                continue;
            }
            let ids = match &mut entry.identifiers {
                Some(ids) => ids,
                None => {
                    let raw = cache.field_for(p.book_id, "identifiers").ok().flatten().unwrap_or_default();
                    entry.identifiers.insert(parse_identifiers(&raw))
                }
            };
            match ids.iter_mut().find(|(k, _)| k == kind) {
                Some(slot) => slot.1 = value,
                None => ids.push((kind.to_string(), value)),
            }
        } else {
            let Some(text) = p.new_value.as_str() else {
                report.failures.push((p.id, format!("the field {:?} takes only a text value here", p.field)));
                continue;
            };
            entry.fields.push((p.field.clone(), text.to_string()));
        }
        entry.ids.push(p.id);
    }
    writes.retain(|_, w| !w.ids.is_empty());

    let items: Vec<(i32, Vec<(String, String)>)> = writes
        .iter()
        .map(|(book, w)| {
            let mut changes = w.fields.clone();
            if let Some(ids) = &w.identifiers {
                changes.push(("identifiers".to_string(), join_identifiers(ids)));
            }
            (*book, changes)
        })
        .collect();
    let results = if items.is_empty() { Vec::new() } else { cache.set_fields_per_book(&items) };

    let batch = format!("acc-{}-{}", crate::trash::now_secs(), &uuid::Uuid::new_v4().simple().to_string()[..6]);
    let mut applied: Vec<i64> = Vec::new();
    for ((_, write), result) in writes.iter().zip(results) {
        match result {
            Ok(()) => applied.extend(&write.ids),
            Err(e) => report.failures.extend(write.ids.iter().map(|id| (*id, format!("{e:#}")))),
        }
    }
    store.set_status(&applied, Status::Accepted, Some(&batch), by)?;
    store.set_status(&stale, Status::Stale, None, by)?;
    report.applied = applied.len();
    report.stale = stale.len();
    report.failed = report.failures.len();
    report.change_batch = (!applied.is_empty()).then_some(batch);
    report.applied_ids = applied;
    report.stale_ids = stale;
    Ok(report)
}

/// Puts back what the accept `batch` wrote: each of its proposals' fields goes
/// back to `old_value`, if the book still holds the `new_value` the accept
/// wrote there. The proposals return to `pending`.
pub fn undo(cache: &Cache, store: &ProposalStore, batch: &str) -> Result<UndoReport> {
    let _guard = WRITE.lock().unwrap();
    let rows = store.batch(batch)?;
    if rows.is_empty() {
        bail!("no accepted proposals in batch {batch:?} (already undone, or not a batch)");
    }
    let mut report = UndoReport::default();
    let mut books: BTreeMap<i32, (Vec<i64>, Option<Vec<(String, String)>>, Vec<(String, String)>)> = BTreeMap::new();
    for p in &rows {
        let current = current_value(cache, p.book_id, &p.field);
        if !matches!(&current, Ok(v) if value_text(v) == value_text(&p.new_value)) {
            report.skipped += 1;
            continue;
        }
        let entry = books.entry(p.book_id).or_default();
        if let Some(kind) = p.field.strip_prefix("identifiers:") {
            let ids = match &mut entry.1 {
                Some(ids) => ids,
                None => {
                    let raw = cache.field_for(p.book_id, "identifiers").ok().flatten().unwrap_or_default();
                    entry.1.insert(parse_identifiers(&raw))
                }
            };
            match value_text(&p.old_value) {
                Some(old) => match ids.iter_mut().find(|(k, _)| k == kind) {
                    Some(slot) => slot.1 = old,
                    None => ids.push((kind.to_string(), old)),
                },
                None => ids.retain(|(k, _)| k != kind),
            }
        } else {
            entry.2.push((p.field.clone(), value_text(&p.old_value).unwrap_or_default()));
        }
        entry.0.push(p.id);
    }
    let items: Vec<(i32, Vec<(String, String)>)> = books
        .iter()
        .map(|(book, (_, ids, fields))| {
            let mut changes = fields.clone();
            if let Some(ids) = ids {
                changes.push(("identifiers".to_string(), join_identifiers(ids)));
            }
            (*book, changes)
        })
        .collect();
    let results = if items.is_empty() { Vec::new() } else { cache.set_fields_per_book(&items) };
    let mut restored_ids: Vec<i64> = Vec::new();
    for ((_, (ids, _, _)), result) in books.iter().zip(results) {
        match result {
            Ok(()) => restored_ids.extend(ids),
            Err(_) => report.failed += ids.len(),
        }
    }
    report.restored = restored_ids.len();
    // Back to pending: the owner still has not decided about the value itself.
    let mut conn = store.conn.lock().unwrap();
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    for chunk in restored_ids.chunks(IN_CHUNK) {
        let marks = vec!["?"; chunk.len()].join(",");
        tx.execute(&format!("UPDATE proposals SET status = 'pending', decided = NULL, batch = NULL, decided_by = NULL WHERE id IN ({marks})"), params_from_iter(chunk.iter()))?;
    }
    tx.commit()?;
    Ok(report)
}

/// The id of a new run, `fix-<unix seconds>-<4 hex>`; every proposal a job
/// makes carries it.
pub fn new_run_id(prefix: &str) -> String {
    crate::run_journal::new_run_id(prefix)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn library() -> (tempfile::TempDir, Cache) {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::new(dir.path()).unwrap();
        (dir, cache)
    }

    fn book(dir: &Path, cache: &Cache, title: &str, identifiers: &str) -> i32 {
        std::fs::write(dir.join(format!("{title}.pdf")), format!("%PDF-1.4 {title}")).unwrap();
        let mut meta = lexmechanic_ebooks::metadata::MetaInformation::default();
        meta.title = title.to_string();
        let id = cache.register_book_in_place(&format!("{title}.pdf"), &meta).unwrap();
        if !identifiers.is_empty() {
            cache.set_field(id, "identifiers", identifiers).unwrap();
        }
        id
    }

    fn isbn_proposal(book_id: i32, isbn: &str, score: f32) -> NewProposal {
        NewProposal {
            run_id: "fix-1".into(),
            book_id,
            field: "identifiers:isbn".into(),
            old_value: Value::Null,
            new_value: json!(isbn),
            source: "pdf-text".into(),
            evidence: json!({"snippet": format!("ISBN [{isbn}]"), "page": 3, "occurrences": 1, "alternatives": [{"value": "9780804429573", "score": 0.3, "page": 20, "snippet": "see [9780804429573]"}]}),
            score,
        }
    }

    fn store(dir: &tempfile::TempDir) -> ProposalStore {
        ProposalStore::open(dir.path()).unwrap()
    }

    #[test]
    fn proposals_are_added_listed_filtered_and_counted() {
        let (dir, cache) = library();
        let (a, b, c) = (book(dir.path(), &cache, "a", ""), book(dir.path(), &cache, "b", ""), book(dir.path(), &cache, "c", ""));
        let store = store(&dir);
        let mut other_source = isbn_proposal(c, "9780306406157", 0.2);
        other_source.source = "filename".into();
        let report = store.add(&[isbn_proposal(a, "9780306406157", 0.9), isbn_proposal(b, "9780306406157", 0.5), other_source]).unwrap();
        assert_eq!((report.added, report.superseded, report.added_ids.len()), (3, 0, 3));
        assert!(dir.path().join(".lexmechanic").join(PROPOSALS_DB_NAME).is_file());

        let all = store.list(&Filter::default(), 0, 50).unwrap();
        assert_eq!(all.total, 3);
        assert_eq!(all.items.iter().map(|p| p.book_id).collect::<Vec<_>>(), vec![a, b, c], "best score first");
        assert_eq!(all.items[0].new_value, json!("9780306406157"));
        assert_eq!(all.items[0].status, Status::Pending);
        assert_eq!(all.items[0].evidence["page"], 3);

        let paged = store.list(&Filter::default(), 1, 1).unwrap();
        assert_eq!((paged.total, paged.items.len(), paged.items[0].book_id), (3, 1, b));

        let by = |f: Filter| store.list(&f, 0, 50).unwrap().items.into_iter().map(|p| p.book_id).collect::<Vec<_>>();
        assert_eq!(by(Filter { source: Some("filename".into()), ..Default::default() }), vec![c]);
        assert_eq!(by(Filter { min_score: Some(0.5), ..Default::default() }), vec![a, b], "min is inclusive");
        assert_eq!(by(Filter { max_score: Some(0.5), ..Default::default() }), vec![c], "max is exclusive");
        assert_eq!(by(Filter { field: Some("title".into()), ..Default::default() }), Vec::<i32>::new());
        assert_eq!(by(Filter { status: Some(Status::Accepted), ..Default::default() }), Vec::<i32>::new());

        let counts = store.counts(&Filter { source: Some("pdf-text".into()), ..Default::default() }).unwrap();
        assert_eq!(counts.by_status.get("pending"), Some(&2), "status counts follow the source filter");
        assert_eq!(counts.by_source.get("pdf-text"), Some(&2), "the source counts ignore the source filter: {counts:?}");
        assert_eq!(counts.by_source.get("filename"), Some(&1));
    }

    #[test]
    fn a_newer_proposal_supersedes_the_pending_one_and_the_same_value_is_kept() {
        let (dir, cache) = library();
        let a = book(dir.path(), &cache, "a", "");
        let store = store(&dir);
        store.add(&[isbn_proposal(a, "9780306406157", 0.4)]).unwrap();
        let again = store.add(&[isbn_proposal(a, "9780306406157", 0.9)]).unwrap();
        assert_eq!((again.added, again.skipped_pending), (0, 1), "the same pending value is left as it is");
        let newer = store.add(&[isbn_proposal(a, "9780804429573", 0.8)]).unwrap();
        assert_eq!((newer.added, newer.superseded), (1, 1));
        let by_status = store.counts(&Filter::default()).unwrap().by_status;
        assert_eq!((by_status.get("pending"), by_status.get("superseded")), (Some(&1), Some(&1)), "{by_status:?}");
        let pending = store.list(&Filter { status: Some(Status::Pending), ..Default::default() }, 0, 10).unwrap();
        assert_eq!(pending.items[0].new_value, json!("9780804429573"));
        // A proposal to set what the book already holds is not recorded.
        let mut same = isbn_proposal(a, "9780306406157", 0.9);
        same.old_value = json!("9780306406157");
        assert_eq!(store.add(&[same]).unwrap().skipped_already_set, 1);
    }

    #[test]
    fn a_rejected_value_is_never_proposed_again() {
        let (dir, cache) = library();
        let a = book(dir.path(), &cache, "a", "");
        let store = store(&dir);
        let id = store.add(&[isbn_proposal(a, "9780306406157", 0.9)]).unwrap().added_ids[0];
        assert_eq!(store.reject(&Selection::Ids(vec![id]), "user").unwrap(), 1);
        assert_eq!(store.reject(&Selection::Ids(vec![id]), "user").unwrap(), 0, "already decided");
        let report = store.add(&[isbn_proposal(a, "9780306406157", 0.95)]).unwrap();
        assert_eq!((report.added, report.skipped_rejected), (0, 1));
        // Another value for the same book is still welcome.
        assert_eq!(store.add(&[isbn_proposal(a, "9780804429573", 0.6)]).unwrap().added, 1);
        // And the rejection survives reopening the store.
        drop(store);
        let reopened = ProposalStore::open(dir.path()).unwrap();
        assert_eq!(reopened.add(&[isbn_proposal(a, "9780306406157", 0.95)]).unwrap().skipped_rejected, 1);
    }

    #[test]
    fn accepting_merges_the_identifier_writes_one_batch_and_undo_restores_it() {
        let (dir, cache) = library();
        let a = book(dir.path(), &cache, "a", "doi:10.1/abc,goodreads:42");
        let b = book(dir.path(), &cache, "b", "");
        let store = store(&dir);
        let ids = store.add(&[isbn_proposal(a, "9780306406157", 0.9), isbn_proposal(b, "9780804429573", 0.9)]).unwrap().added_ids;

        let before = cache.backend.change_log().unwrap().entry_count();
        let report = accept(&cache, &store, &Selection::Ids(ids.clone()), &HashMap::new(), "user").unwrap();
        assert_eq!((report.applied, report.stale, report.failed), (2, 0, 0), "{report:?}");
        let batch = report.change_batch.clone().expect("a batch id");
        assert_eq!(cache.field_for(a, "identifiers").unwrap().unwrap(), "doi:10.1/abc,goodreads:42,isbn:9780306406157", "the other identifiers are kept");
        assert_eq!(cache.field_for(b, "identifiers").unwrap().unwrap(), "isbn:9780804429573");
        let after = cache.backend.change_log().unwrap().entry_count();
        assert_eq!(after - before, 1, "two books, one change-log batch");

        let decided = store.get(&ids).unwrap();
        assert!(decided.iter().all(|p| p.status == Status::Accepted && p.decided.is_some() && p.batch.as_deref() == Some(batch.as_str()) && p.decided_by.as_deref() == Some("user")));
        assert_eq!(accept(&cache, &store, &Selection::Ids(ids.clone()), &HashMap::new(), "user").unwrap().applied, 0, "a decided proposal is not applied twice");

        let undone = undo(&cache, &store, &batch).unwrap();
        assert_eq!((undone.restored, undone.skipped, undone.failed), (2, 0, 0));
        assert_eq!(cache.field_for(a, "identifiers").unwrap().unwrap(), "doi:10.1/abc,goodreads:42", "only the isbn went");
        assert_eq!(cache.field_for(b, "identifiers").unwrap().unwrap_or_default(), "");
        assert!(store.get(&ids).unwrap().iter().all(|p| p.status == Status::Pending && p.batch.is_none()), "back in the queue");
        assert!(undo(&cache, &store, &batch).is_err(), "a batch is undone once");
    }

    #[test]
    fn undo_leaves_a_book_edited_since_alone() {
        let (dir, cache) = library();
        let a = book(dir.path(), &cache, "a", "");
        let store = store(&dir);
        let ids = store.add(&[isbn_proposal(a, "9780306406157", 0.9)]).unwrap().added_ids;
        let batch = accept(&cache, &store, &Selection::Ids(ids), &HashMap::new(), "user").unwrap().change_batch.unwrap();
        cache.set_field(a, "identifiers", "isbn:9780804429573").unwrap();
        let undone = undo(&cache, &store, &batch).unwrap();
        assert_eq!((undone.restored, undone.skipped), (0, 1));
        assert_eq!(cache.field_for(a, "identifiers").unwrap().unwrap(), "isbn:9780804429573");
    }

    #[test]
    fn a_proposal_for_a_book_that_changed_is_stale_and_not_written() {
        let (dir, cache) = library();
        let (a, b) = (book(dir.path(), &cache, "a", ""), book(dir.path(), &cache, "b", ""));
        let store = store(&dir);
        let ids = store.add(&[isbn_proposal(a, "9780306406157", 0.9), isbn_proposal(b, "9780306406157", 0.9)]).unwrap().added_ids;
        // Someone sets an ISBN on `a` after the proposal was made.
        cache.set_field(a, "identifiers", "isbn:9780804429573").unwrap();
        let report = accept(&cache, &store, &Selection::Ids(ids.clone()), &HashMap::new(), "user").unwrap();
        assert_eq!((report.applied, report.stale, report.stale_ids.clone()), (1, 1, vec![ids[0]]));
        assert_eq!(cache.field_for(a, "identifiers").unwrap().unwrap(), "isbn:9780804429573", "not overwritten");
        assert_eq!(cache.field_for(b, "identifiers").unwrap().unwrap(), "isbn:9780306406157");
        assert_eq!(store.get(&[ids[0]]).unwrap()[0].status, Status::Stale);
    }

    #[test]
    fn a_filter_selection_takes_every_pending_match_and_an_alternative_can_be_chosen() {
        let (dir, cache) = library();
        let (a, b, c) = (book(dir.path(), &cache, "a", ""), book(dir.path(), &cache, "b", ""), book(dir.path(), &cache, "c", ""));
        let store = store(&dir);
        let ids = store.add(&[isbn_proposal(a, "9780306406157", 0.95), isbn_proposal(b, "9780306406157", 0.85), isbn_proposal(c, "9780306406157", 0.3)]).unwrap().added_ids;
        let high = Selection::Filter(Filter { min_score: Some(0.8), status: Some(Status::Rejected), ..Default::default() });
        // The filter's own status is ignored: an accept acts on pending ones.
        let mut chosen = HashMap::new();
        chosen.insert(ids[1], json!("9780804429573"));
        let report = accept(&cache, &store, &high, &chosen, "user").unwrap();
        assert_eq!(report.applied, 2, "{report:?}");
        assert_eq!(cache.field_for(a, "identifiers").unwrap().unwrap(), "isbn:9780306406157");
        assert_eq!(cache.field_for(b, "identifiers").unwrap().unwrap(), "isbn:9780804429573", "the chosen alternative was written");
        assert_eq!(cache.field_for(c, "identifiers").unwrap().unwrap_or_default(), "");
        let picked = store.get(&[ids[1]]).unwrap().remove(0);
        assert_eq!(picked.new_value, json!("9780804429573"));
        assert_eq!(picked.evidence["alternatives"][0]["value"], "9780306406157", "the old top value is kept as an alternative");

        let mut bad = HashMap::new();
        bad.insert(ids[2], json!("9781234567897"));
        let report = accept(&cache, &store, &Selection::Ids(vec![ids[2]]), &bad, "user").unwrap();
        assert_eq!((report.applied, report.failed), (0, 1), "a value the proposal never offered is refused");
        assert_eq!(store.get(&[ids[2]]).unwrap()[0].status, Status::Pending);

        assert_eq!(store.reject(&Selection::Filter(Filter::default()), "user").unwrap(), 1, "only the one still pending");
    }

    #[test]
    fn examined_books_are_remembered_per_job() {
        let (dir, _cache) = library();
        let store = store(&dir);
        store.mark_examined("find-isbns", &[(1, "proposed".into()), (2, "no_isbn".into())]).unwrap();
        assert_eq!(store.examined("find-isbns").unwrap(), [1, 2].into_iter().collect());
        assert!(store.examined("other").unwrap().is_empty());
        store.clear_examined("find-isbns").unwrap();
        assert!(store.examined("find-isbns").unwrap().is_empty());
    }
}
