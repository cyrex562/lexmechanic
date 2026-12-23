//! The review queue's routes ([`lexmechanic_db::proposals`]) and the jobs that
//! fill it: ISBNs ([`lexmechanic_db::find_isbns`]) and titles, authors and the
//! rest from file names and the online catalogs ([`lexmechanic_db::match_metadata`]).
//!
//! - `POST /find-isbns/{library_id}` `{scope?, auto_accept_above?, rescan?, pdf_workers?}`
//!   -- starts a `find_isbns` job (202; progress and the report at
//!   `/library-jobs/{id}`; cancel there too). `scope` is `{"book_ids": [..]}`
//!   or `{"all": true}` (the default); the books must have a PDF and no ISBN.
//!   `auto_accept_above` (0..=1) writes the proposals scoring at least that
//!   with a clear lead; the rest wait in the queue. An empty body is the
//!   resume route's: the whole library, no auto-accept.
//! - `POST /match-metadata/{library_id}` `{scope?, sources?, only_junk?, auto_accept_above?, rescan?, filename_pattern?}`
//!   -- starts a `match_metadata` job (202, polled at `/library-jobs/{id}` like
//!   the above). `sources` is a list of `"filename"` and `"catalog"` (default
//!   both; the catalog source asks Open Library and Google Books about books
//!   that have an ISBN, at most a request a second). `only_junk` (default true)
//!   limits the filename guesses to books whose title or author is junk.
//!   `filename_pattern` overrides the `filename_pattern` preference (an empty
//!   string ignores it). The proposals are fields `title`, `authors`,
//!   `publisher`, `pubdate`, `series`, `series_index`, `languages`.
//! - `GET /proposals/{library_id}?status=&source=&field=&run_id=&book_id=&min_score=&max_score=&offset=&limit=`
//!   -- `{total, offset, limit, items, counts}`, best score first. `status` is
//!   `pending` (default), `accepted`, `rejected`, `superseded`, `stale` or
//!   `all`. `min_score` is inclusive and `max_score` exclusive. Each item is
//!   the proposal plus the book's `title` and `authors`. `counts` are
//!   `{by_status, by_source, by_field}`: each counted over the other filters,
//!   so the tabs and the Source and Field menus keep their numbers.
//! - `POST /proposals/accept/{library_id}` `{ids}` or `{filter}` (every pending
//!   proposal matching a filter, so accepting 5,000 sends no ids), plus
//!   optionally `chosen: {"<id>": value}` to write one of a proposal's
//!   alternatives instead of its top value. Answers `{applied, stale, failed,
//!   change_batch, ...}`. 409 while a file-moving job runs.
//! - `POST /proposals/reject/{library_id}` `{ids}` or `{filter}` -- `{rejected}`.
//! - `POST /proposals/undo/{library_id}` `{change_batch}` -- puts back what
//!   that accept wrote and returns the proposals to the queue.

use std::collections::HashMap;

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use lexmechanic_db::find_isbns::FindIsbnsOptions;
use lexmechanic_db::match_metadata::MatchMetadataOptions;
use lexmechanic_db::proposals::{self, Filter, ProposalStore, Selection, Status};

use crate::errors::ServerError;
use crate::library_jobs::{self, JobKind, JobParams, Started};
use crate::web_socket::{self, ChangeEvent};
use crate::AppState;

fn internal(e: impl std::fmt::Display) -> ServerError {
    ServerError::InternalServerError(e.to_string())
}

fn library_cache(state: &AppState, library_id: &str) -> Result<std::sync::Arc<lexmechanic_db::cache::Cache>, ServerError> {
    state.cache_for(Some(library_id)).ok_or_else(|| ServerError::NotFound(format!("no library named {library_id:?}")))
}

#[derive(Debug, Default, Deserialize)]
pub struct ScopeBody {
    pub book_ids: Option<Vec<i32>>,
    #[serde(default)]
    pub all: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct FindIsbnsBody {
    pub scope: Option<ScopeBody>,
    pub auto_accept_above: Option<f32>,
    pub rescan: bool,
    pub pdf_workers: Option<usize>,
}

fn started(started: Started, kind: &str) -> Response {
    let (job, already) = match started {
        Started::New(job) => (job, false),
        Started::AlreadyRunning(job) => (job, true),
        Started::Busy(active) => return (StatusCode::CONFLICT, Json(json!({"error": format!("a {} job is already running on this library", active.kind.name()), "job_id": active.id, "kind": active.kind.name()}))).into_response(),
    };
    (StatusCode::ACCEPTED, Json(json!({"job_id": job.id, "kind": kind, "state": "running", "already_running": already, "status_url": format!("/library-jobs/{}", job.id)}))).into_response()
}

/// `POST /find-isbns/{library_id}`.
pub async fn find_isbns(State(state): State<AppState>, Path(library_id): Path<String>, body: Bytes) -> Result<Response, ServerError> {
    let cache = library_cache(&state, &library_id)?;
    let body: FindIsbnsBody = if body.iter().all(u8::is_ascii_whitespace) { FindIsbnsBody::default() } else { serde_json::from_slice(&body).map_err(|e| ServerError::BadRequest(format!("bad request body: {e}")))? };
    let book_ids = match body.scope {
        Some(ScopeBody { book_ids: Some(_), all: true }) => return Err(ServerError::BadRequest("give book_ids or all, not both".into())),
        Some(ScopeBody { book_ids: Some(ids), .. }) if ids.is_empty() => return Err(ServerError::BadRequest("book_ids is empty: nothing to search".into())),
        Some(ScopeBody { book_ids: Some(ids), .. }) => Some(ids),
        _ => None,
    };
    if let Some(above) = body.auto_accept_above {
        if !(0.0..=1.0).contains(&above) {
            return Err(ServerError::BadRequest("auto_accept_above must be between 0 and 1".into()));
        }
    }
    let params = JobParams { find_isbns: Some(FindIsbnsOptions { book_ids, auto_accept_above: body.auto_accept_above, rescan: body.rescan }), pdf_workers: body.pdf_workers, ..Default::default() };
    Ok(started(library_jobs::start_with(cache, JobKind::FindIsbns, None, params), "find_isbns"))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct MatchMetadataBody {
    pub scope: Option<ScopeBody>,
    pub sources: Option<Vec<String>>,
    pub only_junk: Option<bool>,
    pub auto_accept_above: Option<f32>,
    pub rescan: bool,
    pub filename_pattern: Option<String>,
}

/// `POST /match-metadata/{library_id}`.
pub async fn match_metadata(State(state): State<AppState>, Path(library_id): Path<String>, body: Bytes) -> Result<Response, ServerError> {
    let cache = library_cache(&state, &library_id)?;
    let body: MatchMetadataBody = if body.iter().all(u8::is_ascii_whitespace) { MatchMetadataBody::default() } else { serde_json::from_slice(&body).map_err(|e| ServerError::BadRequest(format!("bad request body: {e}")))? };
    let book_ids = match body.scope {
        Some(ScopeBody { book_ids: Some(_), all: true }) => return Err(ServerError::BadRequest("give book_ids or all, not both".into())),
        Some(ScopeBody { book_ids: Some(ids), .. }) if ids.is_empty() => return Err(ServerError::BadRequest("book_ids is empty: nothing to match".into())),
        Some(ScopeBody { book_ids: Some(ids), .. }) => Some(ids),
        _ => None,
    };
    if let Some(above) = body.auto_accept_above {
        if !(0.0..=1.0).contains(&above) {
            return Err(ServerError::BadRequest("auto_accept_above must be between 0 and 1".into()));
        }
    }
    let (mut filename, mut catalog) = (true, true);
    if let Some(sources) = &body.sources {
        for s in sources {
            if s != "filename" && s != "catalog" {
                return Err(ServerError::BadRequest(format!("unknown source {s:?}: use filename or catalog")));
            }
        }
        filename = sources.iter().any(|s| s == "filename");
        catalog = sources.iter().any(|s| s == "catalog");
        if !filename && !catalog {
            return Err(ServerError::BadRequest("choose at least one source: filename or catalog".into()));
        }
    }
    // The preference applies unless the request says otherwise; an invalid
    // pattern is the caller's to fix, so it is refused here, not mid-job.
    let filename_pattern = match body.filename_pattern {
        Some(p) => Some(p),
        None if filename => Some(lexmechanic_utils::config::CONFIG.get_prefs().filename_pattern),
        None => None,
    };
    if let Some(p) = filename_pattern.as_deref().filter(|p| !p.trim().is_empty()) {
        regex::Regex::new(p).map_err(|e| ServerError::BadRequest(format!("filename_pattern is not a valid regular expression: {e}")))?;
    }
    let request = MatchMetadataOptions { book_ids, filename, catalog, only_junk: body.only_junk.unwrap_or(true), auto_accept_above: body.auto_accept_above, rescan: body.rescan, filename_pattern, ..Default::default() };
    let params = JobParams { match_metadata: Some(request), ..Default::default() };
    Ok(started(library_jobs::start_with(cache, JobKind::MatchMetadata, None, params), "match_metadata"))
}

#[derive(Debug, Default, Deserialize)]
pub struct ListQuery {
    pub status: Option<String>,
    pub source: Option<String>,
    pub field: Option<String>,
    pub run_id: Option<String>,
    pub book_id: Option<i32>,
    pub min_score: Option<f64>,
    pub max_score: Option<f64>,
    pub offset: Option<usize>,
    pub limit: Option<usize>,
}

fn parse_status(s: &str) -> Result<Option<Status>, ServerError> {
    if s == "all" {
        return Ok(None);
    }
    Status::parse(s).map(Some).ok_or_else(|| ServerError::BadRequest(format!("unknown status {s:?}: use pending, accepted, rejected, superseded, stale or all")))
}

/// `GET /proposals/{library_id}`.
pub async fn list(State(state): State<AppState>, Path(library_id): Path<String>, Query(q): Query<ListQuery>) -> Result<Json<Value>, ServerError> {
    let cache = library_cache(&state, &library_id)?;
    let status = parse_status(q.status.as_deref().unwrap_or("pending"))?;
    let filter = Filter { status, source: q.source.filter(|s| !s.is_empty()), field: q.field.filter(|s| !s.is_empty()), run_id: q.run_id.filter(|s| !s.is_empty()), book_id: q.book_id, min_score: q.min_score, max_score: q.max_score };
    let (offset, limit) = (q.offset.unwrap_or(0), q.limit.unwrap_or(100).clamp(1, 1000));
    let answer = tokio::task::spawn_blocking(move || -> anyhow::Result<Value> {
        let store = ProposalStore::open(&cache.backend.library_path)?;
        let page = store.list(&filter, offset, limit)?;
        let counts = store.counts(&filter)?;
        let items: Vec<Value> = page
            .items
            .iter()
            .map(|p| {
                let mut item = serde_json::to_value(p).unwrap_or(Value::Null);
                item["title"] = json!(cache.field_for(p.book_id, "title").ok().flatten().unwrap_or_default());
                item["authors"] = json!(cache.author_names_for_book(p.book_id).unwrap_or_default());
                item
            })
            .collect();
        Ok(json!({"total": page.total, "offset": offset, "limit": limit, "items": items, "counts": counts}))
    })
    .await
    .map_err(internal)?
    .map_err(internal)?;
    Ok(Json(answer))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct SelectBody {
    pub ids: Option<Vec<i64>>,
    pub filter: Option<Filter>,
    /// Proposal id (as text, JSON object keys being text) to the alternative to write.
    pub chosen: HashMap<String, Value>,
}

impl SelectBody {
    fn selection(&self) -> Result<Selection, ServerError> {
        match (&self.ids, &self.filter) {
            (Some(_), Some(_)) => Err(ServerError::BadRequest("give ids or filter, not both".into())),
            (Some(ids), None) if ids.is_empty() => Err(ServerError::BadRequest("ids is empty: nothing selected".into())),
            (Some(ids), None) => Ok(Selection::Ids(ids.clone())),
            (None, Some(filter)) => Ok(Selection::Filter(filter.clone())),
            (None, None) => Err(ServerError::BadRequest("give ids or a filter".into())),
        }
    }

    fn chosen(&self) -> Result<HashMap<i64, Value>, ServerError> {
        self.chosen.iter().map(|(k, v)| k.parse::<i64>().map(|id| (id, v.clone())).map_err(|_| ServerError::BadRequest(format!("chosen: {k:?} is not a proposal id")))).collect()
    }
}

/// `POST /proposals/accept/{library_id}`.
pub async fn accept(State(state): State<AppState>, Path(library_id): Path<String>, Json(body): Json<SelectBody>) -> Result<Json<Value>, ServerError> {
    let cache = library_cache(&state, &library_id)?;
    library_jobs::ensure_no_file_mover(&cache)?;
    let (selection, chosen) = (body.selection()?, body.chosen()?);
    let (report, books) = tokio::task::spawn_blocking(move || -> anyhow::Result<(proposals::AcceptReport, Vec<i32>)> {
        let store = ProposalStore::open(&cache.backend.library_path)?;
        let report = proposals::accept(&cache, &store, &selection, &chosen, "user")?;
        let books = store.get(&report.applied_ids)?.into_iter().map(|p| p.book_id).collect();
        Ok((report, books))
    })
    .await
    .map_err(internal)?
    .map_err(internal)?;
    if !books.is_empty() {
        web_socket::publish(&state, ChangeEvent::MetadataChanged { book_ids: books });
    }
    Ok(Json(serde_json::to_value(report).map_err(internal)?))
}

/// `POST /proposals/reject/{library_id}`.
pub async fn reject(State(state): State<AppState>, Path(library_id): Path<String>, Json(body): Json<SelectBody>) -> Result<Json<Value>, ServerError> {
    let cache = library_cache(&state, &library_id)?;
    let selection = body.selection()?;
    let rejected = tokio::task::spawn_blocking(move || -> anyhow::Result<usize> { ProposalStore::open(&cache.backend.library_path)?.reject(&selection, "user") }).await.map_err(internal)?.map_err(internal)?;
    Ok(Json(json!({"rejected": rejected})))
}

#[derive(Debug, Deserialize)]
pub struct UndoBody {
    pub change_batch: String,
}

/// `POST /proposals/undo/{library_id}`.
pub async fn undo(State(state): State<AppState>, Path(library_id): Path<String>, Json(body): Json<UndoBody>) -> Result<Json<Value>, ServerError> {
    let cache = library_cache(&state, &library_id)?;
    library_jobs::ensure_no_file_mover(&cache)?;
    let (report, books) = tokio::task::spawn_blocking(move || -> Result<(proposals::UndoReport, Vec<i32>), ServerError> {
        let store = ProposalStore::open(&cache.backend.library_path).map_err(internal)?;
        let books: Vec<i32> = store.batch(&body.change_batch).map_err(internal)?.into_iter().map(|p| p.book_id).collect();
        if books.is_empty() {
            return Err(ServerError::NotFound(format!("no accepted proposals in batch {:?} (already undone, or not a batch)", body.change_batch)));
        }
        let report = proposals::undo(&cache, &store, &body.change_batch).map_err(internal)?;
        Ok((report, books))
    })
    .await
    .map_err(internal)??;
    if report.restored > 0 {
        web_socket::publish(&state, ChangeEvent::MetadataChanged { book_ids: books });
    }
    Ok(Json(serde_json::to_value(report).map_err(internal)?))
}

#[cfg(test)]
mod tests {
    use axum::body::{to_bytes, Body};
    use axum::http::{Request, StatusCode};
    use lexmechanic_db::cache::Cache;
    use lexmechanic_db::proposals::{NewProposal, ProposalStore};
    use serde_json::{json, Value};
    use tower::ServiceExt;

    fn app(dir: &std::path::Path) -> (std::sync::Arc<Cache>, axum::Router) {
        let cache = std::sync::Arc::new(Cache::new(dir).unwrap());
        let state = crate::AppState {
            libraries: None,
            cache: cache.clone(),
            opts: std::sync::Arc::new(crate::opts::ServerOptions::default()),
            auth: None,
            changes: crate::web_socket::new_change_broadcaster(),
            reader_profiles: std::sync::Arc::new(crate::reader_profiles::ProfileStore::new_in_memory().unwrap()),
            book_cache: std::sync::Arc::new(crate::books_cache::BookCache::open_temp()),
            jobs: std::sync::Arc::new(crate::jobs::JobsManager::new(4, std::time::Duration::from_secs(3600))),
            render_jobs: std::sync::Arc::new(crate::render_endpoints::RenderJobRegistry::new()),
            conversion_jobs: std::sync::Arc::new(crate::convert::ConversionJobRegistry::new()),
            news_jobs: std::sync::Arc::new(crate::news::NewsJobRegistry::new()),
            tweak_sessions: std::sync::Arc::new(crate::tweak::TweakSessionRegistry::new()),
            news_schedules: std::sync::Arc::new(crate::news_scheduler::NewsScheduleStore::new_in_memory().unwrap()),
            tts_voice: None,
            plugin_store: None,
            plugin_registry: std::sync::Arc::new(std::sync::Mutex::new(lexmechanic_customize::registry::PluginRegistry::new())),
        };
        (cache, crate::test_router(state))
    }

    fn add(dir: &std::path::Path, cache: &Cache, stem: &str, title: &str) -> i32 {
        std::fs::write(dir.join(format!("{stem}.pdf")), format!("%PDF-1.4 {stem}")).unwrap();
        let mut meta = lexmechanic_ebooks::metadata::MetaInformation::default();
        meta.title = title.to_string();
        meta.authors = vec!["Ann Author".to_string()];
        cache.register_book_in_place(&format!("{stem}.pdf"), &meta).unwrap()
    }

    fn proposal(book_id: i32, isbn: &str, score: f32) -> NewProposal {
        NewProposal {
            run_id: "fix-1".into(),
            book_id,
            field: "identifiers:isbn".into(),
            old_value: Value::Null,
            new_value: json!(isbn),
            source: "pdf-text".into(),
            evidence: json!({"snippet": format!("ISBN [{isbn}]"), "page": 2, "occurrences": 1, "alternatives": [{"value": "9780804429573", "score": 0.3}]}),
            score,
        }
    }

    async fn call(router: &axum::Router, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
        let mut req = Request::builder().method(method).uri(uri);
        let body = match body {
            Some(b) => {
                req = req.header("content-type", "application/json");
                Body::from(b.to_string())
            }
            None => Body::empty(),
        };
        let resp = router.clone().oneshot(req.body(body).unwrap()).await.unwrap();
        let status = resp.status();
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    #[tokio::test]
    async fn the_queue_lists_filters_accepts_by_filter_and_undoes() {
        let dir = tempfile::tempdir().unwrap();
        let (cache, router) = app(dir.path());
        let (a, b, c) = (add(dir.path(), &cache, "a", "Alpha"), add(dir.path(), &cache, "b", "Beta"), add(dir.path(), &cache, "c", "Gamma"));
        ProposalStore::open(dir.path()).unwrap().add(&[proposal(a, "9780306406157", 0.9), proposal(b, "9780306406157", 0.85), proposal(c, "9780306406157", 0.3)]).unwrap();

        let (status, listed) = call(&router, "GET", "/proposals/default", None).await;
        assert_eq!(status, StatusCode::OK, "{listed}");
        assert_eq!(listed["total"], 3);
        assert_eq!(listed["items"][0]["title"], "Alpha");
        assert_eq!(listed["items"][0]["authors"], json!(["Ann Author"]));
        assert_eq!(listed["items"][0]["new_value"], "9780306406157");
        assert_eq!(listed["counts"]["by_status"]["pending"], 3);
        let (_, high) = call(&router, "GET", "/proposals/default?min_score=0.8&source=pdf-text&limit=1&offset=1", None).await;
        assert_eq!((high["total"].as_i64(), high["items"].as_array().map(Vec::len), high["items"][0]["book_id"].as_i64()), (Some(2), Some(1), Some(i64::from(b))), "{high}");
        assert_eq!(call(&router, "GET", "/proposals/default?status=bogus", None).await.0, StatusCode::BAD_REQUEST);

        // Accept everything High with one filter, no ids.
        let (status, accepted) = call(&router, "POST", "/proposals/accept/default", Some(json!({"filter": {"min_score": 0.8}}))).await;
        assert_eq!(status, StatusCode::OK, "{accepted}");
        assert_eq!((accepted["applied"].as_i64(), accepted["stale"].as_i64(), accepted["failed"].as_i64()), (Some(2), Some(0), Some(0)));
        let batch = accepted["change_batch"].as_str().unwrap().to_string();
        assert_eq!(cache.field_for(a, "identifiers").unwrap().unwrap(), "isbn:9780306406157");
        assert_eq!(cache.field_for(c, "identifiers").unwrap().unwrap_or_default(), "");
        let (_, done) = call(&router, "GET", "/proposals/default?status=accepted", None).await;
        assert_eq!((done["total"].as_i64(), done["items"][0]["decided_by"].as_str()), (Some(2), Some("user")));

        let (status, undone) = call(&router, "POST", "/proposals/undo/default", Some(json!({"change_batch": batch}))).await;
        assert_eq!((status, undone["restored"].as_i64()), (StatusCode::OK, Some(2)), "{undone}");
        assert_eq!(cache.field_for(a, "identifiers").unwrap().unwrap_or_default(), "");
        assert_eq!(call(&router, "POST", "/proposals/undo/default", Some(json!({"change_batch": batch}))).await.0, StatusCode::NOT_FOUND, "once");

        // Reject by id; a rejected value is not proposed again.
        let (_, one) = call(&router, "GET", "/proposals/default?max_score=0.5", None).await;
        let id = one["items"][0]["id"].as_i64().unwrap();
        let (status, rejected) = call(&router, "POST", "/proposals/reject/default", Some(json!({"ids": [id]}))).await;
        assert_eq!((status, rejected["rejected"].as_i64()), (StatusCode::OK, Some(1)));
        assert_eq!(ProposalStore::open(dir.path()).unwrap().add(&[proposal(c, "9780306406157", 0.99)]).unwrap().skipped_rejected, 1);

        // A choice among alternatives is what gets written.
        let (_, pending) = call(&router, "GET", "/proposals/default?min_score=0.8", None).await;
        let first = pending["items"][0]["id"].as_i64().unwrap();
        let (_, chosen) = call(&router, "POST", "/proposals/accept/default", Some(json!({"ids": [first], "chosen": {first.to_string(): "9780804429573"}}))).await;
        assert_eq!(chosen["applied"], 1, "{chosen}");
        assert_eq!(cache.field_for(a, "identifiers").unwrap().unwrap(), "isbn:9780804429573");
    }

    #[tokio::test]
    async fn accept_and_reject_validate_the_selection_and_wait_out_a_file_mover() {
        let dir = tempfile::tempdir().unwrap();
        let (cache, router) = app(dir.path());
        let a = add(dir.path(), &cache, "a", "Alpha");
        ProposalStore::open(dir.path()).unwrap().add(&[proposal(a, "9780306406157", 0.9)]).unwrap();
        assert_eq!(call(&router, "POST", "/proposals/accept/default", Some(json!({}))).await.0, StatusCode::BAD_REQUEST);
        assert_eq!(call(&router, "POST", "/proposals/accept/default", Some(json!({"ids": []}))).await.0, StatusCode::BAD_REQUEST);
        assert_eq!(call(&router, "POST", "/proposals/reject/default", Some(json!({"ids": [1], "filter": {}}))).await.0, StatusCode::BAD_REQUEST);
        assert_eq!(call(&router, "POST", "/proposals/accept/default", Some(json!({"ids": [1], "chosen": {"x": "y"}}))).await.0, StatusCode::BAD_REQUEST);

        let job = crate::library_jobs::pretend_running(&cache, crate::library_jobs::JobKind::Organize);
        let (status, _) = call(&router, "POST", "/proposals/accept/default", Some(json!({"ids": [1]}))).await;
        assert_eq!(status, StatusCode::CONFLICT, "no metadata writes while files move");
        assert_eq!(cache.field_for(a, "identifiers").unwrap().unwrap_or_default(), "");
        crate::library_jobs::finish_pretend(&job);
        assert_eq!(call(&router, "POST", "/proposals/accept/default", Some(json!({"ids": [1]}))).await.0, StatusCode::OK);
    }

    #[tokio::test]
    async fn find_isbns_validates_its_request_and_runs_as_a_job() {
        let dir = tempfile::tempdir().unwrap();
        let (cache, router) = app(dir.path());
        let _ = add(dir.path(), &cache, "a", "Alpha");
        assert_eq!(call(&router, "POST", "/find-isbns/default", Some(json!({"scope": {"book_ids": [1], "all": true}}))).await.0, StatusCode::BAD_REQUEST);
        assert_eq!(call(&router, "POST", "/find-isbns/default", Some(json!({"scope": {"book_ids": []}}))).await.0, StatusCode::BAD_REQUEST);
        assert_eq!(call(&router, "POST", "/find-isbns/default", Some(json!({"auto_accept_above": 1.5}))).await.0, StatusCode::BAD_REQUEST);

        // The fixture is not a real PDF, so the file fails to read: the job
        // records that and finishes. (Without PDFium it stops with an error.)
        let (status, started) = call(&router, "POST", "/find-isbns/default", Some(json!({"scope": {"book_ids": [1]}, "pdf_workers": 0}))).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{started}");
        assert_eq!(started["kind"], "find_isbns");
        let id = started["job_id"].as_u64().unwrap();
        let mut job = Value::Null;
        for _ in 0..600 {
            job = call(&router, "GET", &format!("/library-jobs/{id}"), None).await.1;
            if job["state"] != "running" {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert_ne!(job["state"], "running", "{job}");
        assert_eq!(job["kind"], "find_isbns");
        if job["state"] == "finished" {
            assert_eq!(job["report"]["in_scope"], 1, "{job}");
            assert_eq!(job["report"]["proposed"], 0);
        }
    }

    async fn finish(router: &axum::Router, started: &Value) -> Value {
        let id = started["job_id"].as_u64().unwrap();
        let mut job = Value::Null;
        for _ in 0..600 {
            job = call(router, "GET", &format!("/library-jobs/{id}"), None).await.1;
            if job["state"] != "running" {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        job
    }

    #[tokio::test]
    async fn match_metadata_validates_its_request_runs_as_a_job_and_its_proposals_are_accepted_by_the_same_routes() {
        let dir = tempfile::tempdir().unwrap();
        let (cache, router) = app(dir.path());
        let a = add(dir.path(), &cache, "Dragon Heist Adventure Guide", "Untitled");
        let _fine = add(dir.path(), &cache, "Dune", "Dune");

        for body in [
            json!({"scope": {"book_ids": [1], "all": true}}),
            json!({"scope": {"book_ids": []}}),
            json!({"auto_accept_above": 2}),
            json!({"sources": ["telepathy"]}),
            json!({"sources": []}),
            json!({"filename_pattern": "(unclosed"}),
        ] {
            assert_eq!(call(&router, "POST", "/match-metadata/default", Some(body.clone())).await.0, StatusCode::BAD_REQUEST, "{body}");
        }

        // `filename_pattern: ""` keeps the test off the real preferences file.
        let (status, started) = call(&router, "POST", "/match-metadata/default", Some(json!({"sources": ["filename"], "filename_pattern": ""}))).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{started}");
        assert_eq!(started["kind"], "match_metadata");
        let job = finish(&router, &started).await;
        assert_eq!((job["state"].as_str(), job["kind"].as_str()), (Some("finished"), Some("match_metadata")), "{job}");
        assert_eq!((job["report"]["in_scope"].as_i64(), job["report"]["proposed"].as_i64()), (Some(2), Some(1)), "{job}");

        let (_, listed) = call(&router, "GET", "/proposals/default?field=title", None).await;
        assert_eq!(listed["total"], 1);
        assert_eq!((listed["items"][0]["new_value"].as_str(), listed["items"][0]["source"].as_str()), (Some("Dragon Heist Adventure Guide"), Some("filename")), "{listed}");
        assert_eq!(listed["items"][0]["evidence"]["matched_on"], "filename");
        assert_eq!(listed["counts"]["by_field"]["title"], 1, "the Field menu counts: {listed}");

        let id = listed["items"][0]["id"].as_i64().unwrap();
        let (status, accepted) = call(&router, "POST", "/proposals/accept/default", Some(json!({"ids": [id]}))).await;
        assert_eq!((status, accepted["applied"].as_i64()), (StatusCode::OK, Some(1)), "{accepted}");
        assert_eq!(cache.field_for(a, "title").unwrap().unwrap(), "Dragon Heist Adventure Guide");
    }

    #[tokio::test]
    async fn an_authors_proposal_is_listed_as_a_list_and_accepted_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let (cache, router) = app(dir.path());
        let a = add(dir.path(), &cache, "a", "Alpha");
        ProposalStore::open(dir.path())
            .unwrap()
            .add(&[NewProposal { run_id: "match-1".into(), book_id: a, field: "authors".into(), old_value: json!(["Ann Author"]), new_value: json!(["Kevin Crawford", "Ann Lee"]), source: "filename".into(), evidence: json!({"why": "test"}), score: 0.5 }])
            .unwrap();
        let (_, listed) = call(&router, "GET", "/proposals/default?field=authors", None).await;
        assert_eq!(listed["items"][0]["new_value"], json!(["Kevin Crawford", "Ann Lee"]));
        let (_, accepted) = call(&router, "POST", "/proposals/accept/default", Some(json!({"filter": {"field": "authors"}}))).await;
        assert_eq!(accepted["applied"], 1, "{accepted}");
        assert_eq!(cache.author_names_for_book(a).unwrap(), vec!["Kevin Crawford", "Ann Lee"]);
        assert_eq!(cache.field_for(a, "author_sort").unwrap().unwrap(), "Crawford, Kevin & Lee, Ann");
    }
}
