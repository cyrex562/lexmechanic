//! Port of a subset of `calibre.srv.cdb` -- the write/mutation JSON API
//! calibre's own web-reader/book-list JS client uses to edit a library
//! (deleting books, changing metadata, replacing covers/formats), as
//! opposed to [`crate::ajax`]'s read-only endpoints.
//!
//! **Ported here**, all requiring [`crate::auth::require_auth`] the
//! same way every other route in this crate does (this crate has no
//! separate `needs_db_write`/`restriction_for` write-access gate
//! distinct from ordinary auth -- a narrower model than upstream's,
//! disclosed rather than half-built):
//!
//! - `POST /cdb/add-book/{job_id}/{add_duplicates}/{filename}/{library_id}`
//!   -- the uploaded file's raw bytes are the request body. Real
//!   metadata sniffing (title/authors/languages) via
//!   `lexmechanic_ebooks::metadata::get_metadata`, dispatched by
//!   `filename`'s extension across the dozens of already-ported
//!   per-format readers (issue #424 -- the "needs new metadata-
//!   sniffing infra" assumption used to defer this in an earlier
//!   phase turned out to be wrong once actually checked: that
//!   dispatcher already existed). Real duplicate detection via
//!   `lexmechanic_db::copy_to_library::find_duplicate_books`, the same
//!   author-intersection algorithm `copy-to-library`'s own duplicate
//!   check already uses. Not ported: `run_import_plugins` (upstream's
//!   plugin-driven pre-import format conversion -- no plugin system
//!   in this crate; the uploaded bytes are used as-is).
//! - `POST /cdb/delete-books/{book_ids}` -- `removal::delete_with_file`
//!   per id: the book's own files go to the library trash (.caltrash), never its folder.
//! - `POST /cdb/set-cover/{book_id}` -- raw image bytes in the request
//!   body, sniffed for a real JPEG/PNG magic number (matching
//!   upstream's own `imghdr.what` check in `set-fields`; `set-cover`
//!   itself doesn't validate upstream either, so this is stricter,
//!   disclosed as intentional rather than a gap).
//! - `POST /cdb/set-fields/{book_id}` -- `changes` dict of field ->
//!   new value, plus the `cover`/`added_formats`/`removed_formats`
//!   special keys upstream also handles. Clearing the cover (a `null`
//!   `cover` value) is not supported (this crate has no
//!   `clear_cover` -- only `covers::set_cover`); every other change
//!   upstream supports for these fields is real. Returns the same
//!   shape upstream does: `{book_id: full-book-json}` for every
//!   dirtied id (via [`crate::ajax::book_json`]).
//! - `POST /cdb/copy-to-library/{target_library_id}/{library_id}`
//!   (issue #425, built on #423's `AppState::libraries`/`cache_for`)
//!   -- real copy/move between two open libraries with same-author/
//!   near-same-title duplicate detection via
//!   `lexmechanic_db::copy_to_library::copy_one_book`. Narrower than
//!   upstream: no `add_formats_to_existing` automerge (rejected with
//!   a real error rather than silently downgraded to something else
//!   -- `copy_one_book` itself doesn't support it, see that module's
//!   doc), and `preserve_date`/`automerge_action` aren't accepted at
//!   all rather than accepted-but-inert.
//! - `POST /cdb/cmd/{which}/{version}` (issue #426, `cdb_run`) --
//!   the generic `calibredb`-CLI-over-HTTP dispatcher, narrowed to a
//!   representative subset of `lexmechanic_db::cli` commands (`search`,
//!   `show_metadata`, `remove` -- both read-only and write shapes
//!   covered). Every other command is a separate follow-up -- see
//!   [`remote_command`]'s own doc for why most of them need a real
//!   `implementation`-equivalent written per command, not just a
//!   registry entry pointing at their existing CLI-facing `run`.

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::Json;
use lexmechanic_utils::filenames::sanitize_file_name;
use rand::Rng;
use serde::Deserialize;
use serde_json::Value;

use crate::ajax::book_json;
use crate::errors::ServerError;
use crate::web_socket::{self, ChangeEvent};
use crate::AppState;

fn valid_extension(ext: &str) -> bool {
    !ext.is_empty() && ext.len() <= 10 && ext.chars().all(|c| c.is_ascii_alphanumeric())
}

/// `POST /cdb/add-book/{job_id}/{add_duplicates}/{filename}/{library_id}`.
/// Port of `cdb_add_book`.
pub async fn add_book(State(state): State<AppState>, Path((job_id, add_duplicates, filename, _library_id)): Path<(String, String, String, String)>, body: axum::body::Body) -> Result<Json<Value>, ServerError> {
    if filename.is_empty() {
        return Err(ServerError::BadRequest("An empty filename is not allowed".to_string()));
    }
    let sanitized = sanitize_file_name(&filename);
    let ext = sanitized.rsplit_once('.').map(|(_, e)| e.to_lowercase()).unwrap_or_default();
    if !valid_extension(&ext) {
        return Err(ServerError::BadRequest("A filename with no extension is not allowed".to_string()));
    }
    let add_duplicates = add_duplicates == "y" || add_duplicates == "1";

    // A temp *directory* holding the file under its real name, rather
    // than one temp file with a mangled name. `Cache::add_format` now
    // takes the filename from its source (#893), so a mangled temp name
    // would land in the library as `cdb-add-book-8134772.pdf`.
    let tmp_dir = std::env::temp_dir().join(format!("cdb-add-book-{}", rand::rng().random::<u64>()));
    tokio::fs::create_dir_all(&tmp_dir).await.map_err(|e| ServerError::InternalServerError(e.to_string()))?;
    let tmp_path = tmp_dir.join(&sanitized);
    // Streamed rather than buffered (#883): `Bytes` would have axum hold
    // the whole book in memory before this function ran, and the only
    // thing done with it is this write.
    crate::upload::stream_to_file(body, &tmp_path).await?;

    let result = tokio::task::spawn_blocking({
        let cache = state.cache.clone();
        let tmp_path = tmp_path.clone();
        let job_id = job_id.clone();
        let filename = filename.clone();
        move || -> Result<Value, ServerError> {
            let meta = lexmechanic_ebooks::metadata::get_metadata(&tmp_path).map_err(|e| ServerError::BadRequest(format!("Could not read metadata from {filename:?}: {e}")))?;

            if !add_duplicates {
                let dups = lexmechanic_db::copy_to_library::find_duplicate_books(&cache, &meta.title, &meta.authors).map_err(|e| ServerError::InternalServerError(e.to_string()))?;
                if !dups.is_empty() {
                    let duplicates: Vec<Value> = dups
                        .iter()
                        .filter_map(|id| lexmechanic_db::copy_to_library::book_title_and_authors(&cache, *id).ok())
                        .map(|(title, authors)| serde_json::json!({ "title": title, "authors": authors }))
                        .collect();
                    return Ok(serde_json::json!({
                        "title": meta.title, "authors": meta.authors, "languages": meta.languages,
                        "filename": filename, "id": job_id, "duplicates": duplicates,
                    }));
                }
            }

            let book_id = cache.add_book(&tmp_path, &meta).map_err(|e| ServerError::InternalServerError(e.to_string()))?;
            Ok(serde_json::json!({
                "title": meta.title, "authors": meta.authors, "languages": meta.languages,
                "filename": filename, "id": job_id, "book_id": book_id,
            }))
        }
    })
    .await
    .map_err(|e| ServerError::InternalServerError(e.to_string()))??;

    let _ = tokio::fs::remove_dir_all(&tmp_dir).await;

    if let Some(book_id) = result.get("book_id").and_then(|v| v.as_i64()) {
        web_socket::publish(&state, ChangeEvent::BooksAdded { book_ids: vec![book_id as i32] });
    }

    Ok(Json(result))
}

/// `POST /cdb/delete-books/{book_ids}/{library_id}`. Port of
/// `cdb_delete_book`.
pub async fn delete_books(State(state): State<AppState>, Path((book_ids, library_id)): Path<(String, String)>) -> Result<Json<Value>, ServerError> {
    delete_books_handle(state, book_ids, Some(library_id)).await
}

/// Same as [`delete_books`], for a URL with no `{library_id}` segment
/// -- always deletes from the default library. Issue #500 found the
/// real RapydScript client always sends the trailing segment, but the
/// no-segment form is kept too, matching every other library_id-aware
/// route pair in this file (`copy_to_library`/`copy_to_library_no_source`).
pub async fn delete_books_no_library(State(state): State<AppState>, Path(book_ids): Path<String>) -> Result<Json<Value>, ServerError> {
    delete_books_handle(state, book_ids, None).await
}

async fn delete_books_handle(state: AppState, book_ids: String, library_id: Option<String>) -> Result<Json<Value>, ServerError> {
    let cache = state.cache_for(library_id.as_deref()).ok_or_else(|| ServerError::NotFound(format!("no library named {:?}", library_id.clone().unwrap_or_default())))?;

    let mut ids = Vec::new();
    for part in book_ids.split(',') {
        let Ok(id) = part.trim().parse::<i32>() else {
            return Err(ServerError::BadRequest(format!("invalid book_ids: {book_ids}")));
        };
        ids.push(id);
    }
    crate::library_jobs::ensure_no_file_mover(&cache)?;

    // Files go to the library's own trash, `.caltrash` (calibre's semantics
    // for "delete": recoverable, and it exists on a network share, which has
    // no recycle bin), and only the files each book owns: never a whole
    // folder, since books found in one folder share a `path`. A file that
    // could not be moved is left in place and reported, not hard-deleted.
    // One book failing must not abort the rest, and the ones that did go must
    // still be announced: a clean `?` out of the loop used to leave them
    // deleted but unannounced, with the request reporting a 500.
    let (deleted, failed) = tokio::task::spawn_blocking({
        let cache = cache.clone();
        let ids = ids.clone();
        move || {
            let mut deleted: Vec<i32> = Vec::new();
            // (book_id, path, error); `path` is null when the whole book failed.
            let mut failed: Vec<(i32, Option<String>, String)> = Vec::new();
            for id in ids {
                // The engine treats an unknown id as already gone; report it
                // rather than announcing a deletion that never happened.
                if !matches!(cache.field_for(id, "path"), Ok(Some(_))) {
                    failed.push((id, None, format!("no book with id {id}")));
                    continue;
                }
                match lexmechanic_db::removal::delete_with_file(&cache, id) {
                    Ok(report) => {
                        deleted.push(id);
                        failed.extend(report.failed.into_iter().map(|(path, why)| (id, Some(path), why)));
                    }
                    Err(e) => failed.push((id, None, format!("{e:#}"))),
                }
            }
            (deleted, failed)
        }
    })
    .await
    .map_err(|e| ServerError::InternalServerError(e.to_string()))?;

    if !deleted.is_empty() {
        web_socket::publish(&state, ChangeEvent::BooksDeleted { book_ids: deleted.clone() });
    }
    if failed.is_empty() {
        return Ok(Json(serde_json::json!({"deleted": deleted})));
    }
    let failed_json: Vec<Value> = failed.into_iter().map(|(id, path, why)| serde_json::json!({"book_id": id, "path": path, "error": why})).collect();
    if deleted.is_empty() {
        // Nothing went: a plain error, whose message names what failed.
        return Err(ServerError::InternalServerError(serde_json::json!({"deleted": deleted, "failed": failed_json}).to_string()));
    }
    Ok(Json(serde_json::json!({"deleted": deleted, "failed": failed_json})))
}

/// `POST /cdb/embed-metadata/{book_ids}/{library_id}` (#958).
///
/// Writes the library's own metadata into the book files themselves, so a
/// correction made here reaches the file a reader app opens. The engine
/// (`lexmechanic_db::embed`) and the `calibredb embed_metadata` command have
/// been real for a while; until now there was no way to reach either from
/// the app.
pub async fn embed_metadata(State(state): State<AppState>, Path((book_ids, library_id)): Path<(String, String)>) -> Result<Json<Value>, ServerError> {
    embed_metadata_handle(state, book_ids, Some(library_id)).await
}

/// Same as [`embed_metadata`], for a URL with no `{library_id}` segment
/// -- matching every other library_id-aware route pair in this file.
pub async fn embed_metadata_no_library(State(state): State<AppState>, Path(book_ids): Path<String>) -> Result<Json<Value>, ServerError> {
    embed_metadata_handle(state, book_ids, None).await
}

async fn embed_metadata_handle(state: AppState, book_ids: String, library_id: Option<String>) -> Result<Json<Value>, ServerError> {
    let cache = state.cache_for(library_id.as_deref()).ok_or_else(|| ServerError::NotFound(format!("no library named {:?}", library_id.clone().unwrap_or_default())))?;

    let mut ids = Vec::new();
    for part in book_ids.split(',') {
        let Ok(id) = part.trim().parse::<i32>() else {
            return Err(ServerError::BadRequest(format!("invalid book_ids: {book_ids}")));
        };
        ids.push(id);
    }

    let results = tokio::task::spawn_blocking({
        let cache = cache.clone();
        let ids = ids.clone();
        move || -> Vec<(i32, Result<Vec<(String, lexmechanic_db::embed::FormatOutcome)>, String>)> {
            // One book failing outright does not stop the rest: a
            // selection of fifty books with one missing file should embed
            // the other forty-nine, and say which one it could not.
            ids.into_iter()
                .map(|id| (id, lexmechanic_db::embed::embed_metadata(&cache, id).map_err(|e| format!("{e:#}"))))
                .collect()
        }
    })
    .await
    .map_err(|e| ServerError::InternalServerError(e.to_string()))?;

    // Reported per format, not as a bare success. `FormatOutcome` already
    // distinguishes "written" from "there is no writer for LIT" and from
    // "the file is missing", and a user whose book did not change needs to
    // be told which of those happened rather than shown a tick.
    let mut books = serde_json::Map::new();
    let mut changed = Vec::new();
    for (id, result) in results {
        match result {
            Ok(outcomes) => {
                if outcomes.iter().any(|(_, o)| matches!(o, lexmechanic_db::embed::FormatOutcome::Embedded)) {
                    changed.push(id);
                }
                let formats: serde_json::Map<String, Value> = outcomes
                    .into_iter()
                    .map(|(format, outcome)| {
                        let value = match outcome {
                            lexmechanic_db::embed::FormatOutcome::Embedded => serde_json::json!({"status": "embedded"}),
                            lexmechanic_db::embed::FormatOutcome::NoWriter => serde_json::json!({"status": "no_writer", "detail": format!("no metadata writer for {format} yet")}),
                            lexmechanic_db::embed::FormatOutcome::FileMissing => serde_json::json!({"status": "file_missing", "detail": "the file the library points at is not there"}),
                            lexmechanic_db::embed::FormatOutcome::Failed(why) => serde_json::json!({"status": "failed", "detail": why}),
                        };
                        (format, value)
                    })
                    .collect();
                books.insert(id.to_string(), serde_json::json!({"formats": formats}));
            }
            Err(why) => {
                books.insert(id.to_string(), serde_json::json!({"error": why}));
            }
        }
    }

    // Embedding rewrites each file, so its recorded size and hash change
    // (`lexmechanic_db::embed` updates the `data` row). Clients showing a file
    // size have stale numbers until they refresh.
    if !changed.is_empty() {
        web_socket::publish(&state, ChangeEvent::MetadataChanged { book_ids: changed });
    }
    Ok(Json(serde_json::json!({"books": books})))
}

fn sniff_image_format(data: &[u8]) -> Option<&'static str> {
    if data.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("jpeg")
    } else if data.starts_with(&[0x89, 0x50, 0x4E, 0x47]) {
        Some("png")
    } else {
        None
    }
}

/// `POST /cdb/set-cover/{book_id}`. Port of `cdb_set_cover`.
pub async fn set_cover(State(state): State<AppState>, Path(book_id): Path<i32>, body: Bytes) -> Result<Json<Value>, ServerError> {
    if sniff_image_format(&body).is_none() {
        return Err(ServerError::BadRequest("Cover data must be either JPEG or PNG".to_string()));
    }
    let data = body.to_vec();
    tokio::task::spawn_blocking({
        let cache = state.cache.clone();
        move || lexmechanic_db::covers::set_cover(&cache, book_id, &data)
    })
    .await
    .map_err(|e| ServerError::InternalServerError(e.to_string()))?
    .map_err(|e| ServerError::InternalServerError(e.to_string()))?;

    web_socket::publish(&state, ChangeEvent::MetadataChanged { book_ids: vec![book_id] });
    Ok(Json(serde_json::json!([book_id])))
}

/// How wide a cover rendered from a PDF page comes out -- the same
/// width the reader renders one at in the browser, so a cover does not
/// change size depending on which of the two produced it.
const COVER_WIDTH: u32 = lexmechanic_ebooks::pdf::rasterize::DEFAULT_COVER_WIDTH;

/// `POST /cdb/cover-from-pdf-page/{book_id}/{page}`.
///
/// Renders one page of the book's PDF and stores it as the cover.
///
/// This exists alongside [`set_cover`], which takes image bytes from
/// the client, because the two have different callers. The reader
/// normally posts the pixels it already has on a canvas; what it
/// cannot do is re-cover a book nobody has opened -- a PDF imported
/// before covers were generated, or one whose first page is a blank
/// scan. That is a server-side render, and it is also the path
/// `calibredb` and any future bulk re-cover job would take, neither of
/// which has a browser to render in. The reader falls back to it too,
/// if encoding its canvas fails.
pub async fn cover_from_pdf_page(State(state): State<AppState>, Path((book_id, page)): Path<(i32, usize)>) -> Result<Json<Value>, ServerError> {
    use lexmechanic_ebooks::pdf::rasterize;

    let cache = state.cache.clone();
    let row = crate::content::fetch_book_row(cache.clone(), book_id).await?;
    let pdf_path = row
        .get("fmt_pdf")
        .and_then(|v| v.as_str())
        .ok_or_else(|| ServerError::NotFound(format!("book {book_id} has no PDF format")))?
        .to_string();

    let cover = tokio::task::spawn_blocking(move || -> Result<Vec<u8>, ServerError> {
        let bytes = std::fs::read(&pdf_path).map_err(|e| ServerError::NotFound(format!("could not read {pdf_path}: {e}")))?;
        let rendered = rasterize::render_page(&bytes, page, COVER_WIDTH).map_err(rasterize_error)?;
        rendered.encode(rasterize::PageImageFormat::Jpeg, rasterize::DEFAULT_JPEG_QUALITY).map_err(rasterize_error)
    })
    .await
    .map_err(|e| ServerError::InternalServerError(e.to_string()))??;

    tokio::task::spawn_blocking({
        let cache = cache.clone();
        let cover = cover.clone();
        move || lexmechanic_db::covers::set_cover(&cache, book_id, &cover)
    })
    .await
    .map_err(|e| ServerError::InternalServerError(e.to_string()))?
    .map_err(|e| ServerError::InternalServerError(e.to_string()))?;

    web_socket::publish(&state, ChangeEvent::MetadataChanged { book_ids: vec![book_id] });
    Ok(Json(serde_json::json!({ "book_id": book_id, "page": page, "bytes": cover.len() })))
}

/// Maps a rendering failure onto the status that tells the client what
/// to do about it: a missing PDFium is the server's problem to fix
/// (503, and the UI falls back to rendering in the browser), a page
/// past the end is the request's problem (400), and a broken PDF is
/// neither (422).
fn rasterize_error(e: lexmechanic_ebooks::pdf::rasterize::RasterizeError) -> ServerError {
    use lexmechanic_ebooks::pdf::rasterize::RasterizeError as E;
    match e {
        E::Unavailable { .. } => ServerError::ServiceUnavailable(e.to_string()),
        E::PageOutOfRange { .. } => ServerError::BadRequest(e.to_string()),
        E::Pdf(_) => ServerError::UnprocessableEntity(e.to_string()),
        E::Encode(_) => ServerError::InternalServerError(e.to_string()),
    }
}

#[derive(Debug, Deserialize)]
pub struct SetFieldsBody {
    changes: serde_json::Map<String, Value>,
    #[serde(default)]
    loaded_book_ids: Vec<i32>,
    #[serde(default)]
    all_dirtied: bool,
}

#[derive(Debug, Deserialize)]
struct AddedFormat {
    ext: String,
    data_url: String,
    /// The name the file had on the client, if it sent one.
    ///
    /// Optional because an older client does not send it. Since #893 a
    /// format file keeps the name it arrived with, and without this
    /// there is no name to keep -- the fallback is the book's title,
    /// which is what every format used to be called.
    #[serde(default)]
    name: Option<String>,
}

fn decode_data_url(data_url: &str) -> Result<Vec<u8>, ServerError> {
    use base64::Engine;
    let raw = data_url.rsplit_once(',').map(|(_, b64)| b64).unwrap_or(data_url);
    base64::engine::general_purpose::STANDARD.decode(raw).map_err(|_| ServerError::BadRequest("data is not valid base64 encoded data".to_string()))
}

/// Converts one JSON `changes` value into the string
/// `Cache::set_field` expects, matching the join separators
/// `Cache::set_field`'s own `set_many_to_many_field` calls use for
/// each multi-value field (` & ` for authors, `, ` for
/// tags/languages -- see that function's own call sites).
fn value_to_field_string(field: &str, value: &Value) -> Option<String> {
    match field {
        "authors" => value.as_array().map(|a| a.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join(" & ")),
        "tags" | "languages" => value.as_array().map(|a| a.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join(", ")),
        "identifiers" => value.as_object().map(|m| m.iter().filter_map(|(k, v)| v.as_str().map(|v| format!("{k}:{v}"))).collect::<Vec<_>>().join(",")),
        "rating" => value.as_f64().map(|display_rating| ((display_rating * 2.0).round() as i64).to_string()),
        _ => match value {
            Value::String(s) => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            Value::Null => Some(String::new()),
            _ => None,
        },
    }
}

/// `POST /cdb/set-fields/{book_id}/{library_id}`. Port of
/// `cdb_set_fields`.
pub async fn set_fields(State(state): State<AppState>, Path((book_id, library_id)): Path<(i32, String)>, Json(body): Json<SetFieldsBody>) -> Result<Json<Value>, ServerError> {
    set_fields_handle(state, book_id, Some(library_id), body).await
}

/// Same as [`set_fields`], for a URL with no `{library_id}` segment --
/// always updates the default library.
pub async fn set_fields_no_library(State(state): State<AppState>, Path(book_id): Path<i32>, Json(body): Json<SetFieldsBody>) -> Result<Json<Value>, ServerError> {
    set_fields_handle(state, book_id, None, body).await
}

async fn set_fields_handle(state: AppState, book_id: i32, library_id: Option<String>, body: SetFieldsBody) -> Result<Json<Value>, ServerError> {
    let cache = state.cache_for(library_id.as_deref()).ok_or_else(|| ServerError::NotFound(format!("no library named {:?}", library_id.clone().unwrap_or_default())))?;
    let SetFieldsBody { mut changes, loaded_book_ids, all_dirtied } = body;

    if let Some(cover) = changes.remove("cover") {
        match cover {
            Value::Null => {
                return Err(ServerError::BadRequest("clearing the cover via set-fields is not supported".to_string()));
            }
            Value::String(data_url) => {
                let data = decode_data_url(&data_url)?;
                if sniff_image_format(&data).is_none() {
                    return Err(ServerError::BadRequest("Cover data must be either JPEG or PNG".to_string()));
                }
                tokio::task::spawn_blocking({
                    let cache = cache.clone();
                    move || lexmechanic_db::covers::set_cover(&cache, book_id, &data)
                })
                .await
                .map_err(|e| ServerError::InternalServerError(e.to_string()))?
                .map_err(|e| ServerError::InternalServerError(e.to_string()))?;
            }
            _ => return Err(ServerError::BadRequest("Invalid cover value".to_string())),
        }
    }

    if let Some(added) = changes.remove("added_formats") {
        let added: Vec<AddedFormat> = serde_json::from_value(added).map_err(|_| ServerError::BadRequest("Format has no extension".to_string()))?;
        for fmt in added {
            let data = decode_data_url(&fmt.data_url)?;
            let ext = fmt.ext.to_lowercase();
            if ext.is_empty() || ext.len() > 10 || !ext.chars().all(|c| c.is_ascii_alphanumeric()) {
                // `ext` is embedded directly into a filesystem path below
                // (both the temp file here and, inside `add_format`, the
                // book's own destination filename) -- an allowlisted,
                // alphanumeric-only extension rules out path traversal
                // (`../`) and absolute-path (`/etc/...`) payloads.
                return Err(ServerError::BadRequest("Format has an invalid extension".to_string()));
            }
            // A temp *directory* holding the file under the name the
            // client gave it: `add_format` takes the library filename
            // from its source, so a mangled temp name would land in the
            // library as `cdb-upload-3-91827364.pdf`.
            //
            // `sanitize_file_name` because this is a client-supplied
            // name being used as a path component. It cannot contain a
            // separator afterwards, so it cannot escape `tmp_dir` -- and
            // `add_format` sanitizes again for the library itself.
            let tmp_dir = std::env::temp_dir().join(format!("cdb-upload-{book_id}-{}", rand::rng().random::<u64>()));
            std::fs::create_dir_all(&tmp_dir).map_err(|e| ServerError::InternalServerError(e.to_string()))?;
            let file_name = match fmt.name.as_deref().map(sanitize_file_name).filter(|n| !n.trim().is_empty()) {
                Some(name) => name,
                // No name from the client: fall back to the extension
                // alone, which makes `add_format`'s own title fallback
                // take over.
                None => format!("upload.{ext}"),
            };
            let tmp_path = tmp_dir.join(&file_name);
            std::fs::write(&tmp_path, &data).map_err(|e| ServerError::InternalServerError(e.to_string()))?;
            let result = tokio::task::spawn_blocking({
                let cache = cache.clone();
                let tmp_path = tmp_path.clone();
                move || cache.add_format(book_id, &tmp_path, &ext, true)
            })
            .await
            .map_err(|e| ServerError::InternalServerError(e.to_string()))?;
            let _ = std::fs::remove_dir_all(&tmp_dir);
            result.map_err(|e| ServerError::InternalServerError(e.to_string()))?;
        }
    }

    if let Some(removed) = changes.remove("removed_formats") {
        let removed: Vec<String> = serde_json::from_value(removed).map_err(|_| ServerError::BadRequest("removed_formats must be a list of format extensions".to_string()))?;
        tokio::task::spawn_blocking({
            let cache = cache.clone();
            move || -> anyhow::Result<()> {
                for fmt in removed {
                    cache.remove_format(book_id, &fmt)?;
                }
                Ok(())
            }
        })
        .await
        .map_err(|e| ServerError::InternalServerError(e.to_string()))?
        .map_err(|e| ServerError::InternalServerError(e.to_string()))?;
    }

    let mut field_updates = Vec::new();
    for (field, value) in &changes {
        let Some(string_value) = value_to_field_string(field, value) else {
            return Err(ServerError::BadRequest(format!("cannot set field {field:?} to {value}")));
        };
        field_updates.push((field.clone(), string_value));
    }
    // An explicit `author_sort` is written after `authors`, which re-derives it:
    // the request is a map, so its own order says nothing ("author_sort" sorts
    // before "authors").
    field_updates.sort_by_key(|(field, _)| field == "author_sort");
    if !field_updates.is_empty() {
        tokio::task::spawn_blocking({
            let cache = cache.clone();
            move || -> anyhow::Result<()> {
                for (field, value) in field_updates {
                    cache.set_field(book_id, &field, &value)?;
                }
                Ok(())
            }
        })
        .await
        .map_err(|e| ServerError::InternalServerError(e.to_string()))?
        // `Cache::set_field`'s only real failure mode here is an
        // unwritable field name (a client error, not a server one) --
        // see its own doc/match arms.
        .map_err(|e| ServerError::BadRequest(e.to_string()))?;
    }

    // Upstream's `all_ids = dirtied if all_dirtied else (dirtied &
    // loaded_book_ids); all_ids |= {book_id}` matters when `db.set_field`
    // can dirty *other* books too (e.g. a shared-author metadata edit
    // touching every book with that author). This endpoint's
    // `Cache::set_field(book_id, ...)` only ever touches the one
    // `book_id` in the path, so `dirtied` here is always exactly
    // `{book_id}` and the union/intersection dance always collapses to
    // the same result regardless of `all_dirtied`/`loaded_book_ids` --
    // both are still accepted (and validated) for request-shape
    // compatibility, they just can't change the answer in this port.
    let _ = (loaded_book_ids, all_dirtied);
    let rows = crate::ajax::fetch_rows_from_cache(cache.clone(), std::iter::once(book_id).collect()).await?;
    // The web table replaces its row with this one, so it carries the same
    // file fields (`size`, `folder`, `file_name`) as `/ajax/books?files=1`:
    // without them the Size, Folder and File name columns went blank after
    // an edit. They can also change here (a title edit renames the files).
    let mut shaped: Vec<Value> = rows.iter().map(book_json).collect();
    let shaped = tokio::task::spawn_blocking(move || crate::ajax::add_file_fields(&cache, &mut shaped).map(|_| shaped))
        .await
        .map_err(|e| ServerError::InternalServerError(e.to_string()))?
        .map_err(|e| ServerError::InternalServerError(e.to_string()))?;
    let mut ans = serde_json::Map::new();
    for row in shaped {
        let id = row["id"].as_i64().unwrap_or(0);
        ans.insert(id.to_string(), row);
    }
    web_socket::publish(&state, ChangeEvent::MetadataChanged { book_ids: vec![book_id] });
    Ok(Json(Value::Object(ans)))
}

/// One set of changes and the books it applies to.
#[derive(Debug, Deserialize)]
pub struct BatchGroup {
    book_ids: Vec<i32>,
    changes: serde_json::Map<String, Value>,
}

/// Either one `{book_ids, changes}` (the same change for every book) or
/// `groups`: several of those, for an edit whose result differs per book (adding
/// a tag gives each book its own list) but is shared by runs of them.
#[derive(Debug, Deserialize)]
pub struct SetFieldsBatchBody {
    #[serde(default)]
    book_ids: Vec<i32>,
    #[serde(default)]
    changes: serde_json::Map<String, Value>,
    #[serde(default)]
    groups: Vec<BatchGroup>,
    /// Values to add to a multi-value field of each of `book_ids` (`{"tags":
    /// ["a", "b"]}`; tags, authors, languages). The server reads each book's
    /// current list, so the client need not fetch them first. A value the book
    /// already has (ignoring case) is not added twice.
    #[serde(default)]
    add: serde_json::Map<String, Value>,
    /// Values to remove from a multi-value field of each of `book_ids` (ignoring
    /// case). Applied before `add` when both name the same field.
    #[serde(default)]
    remove: serde_json::Map<String, Value>,
    /// Ask for the values the written fields held before this request, in the
    /// answer's `previous` (`{"<book id>": {"<field>": value}}`, the types a book row
    /// has: lists for tags, authors and languages, numbers for rating and series
    /// index, `null` for no value), so the caller can offer Undo without reading every
    /// book first.
    #[serde(default)]
    previous: bool,
}

/// What a book's `field` held, as the value a book row has for it (see
/// [`SetFieldsBatchBody::previous`]).
fn row_value(field: &str, raw: Option<String>) -> Value {
    let number = |n: f64| serde_json::Number::from_f64(n).map(Value::Number).unwrap_or(Value::Null);
    match field {
        // A book with none reads as an empty list, as in a book row.
        "tags" | "languages" | "authors" => {
            let sep = list_field_separator(field).expect("a list field");
            Value::Array(raw.unwrap_or_default().split(sep).map(str::trim).filter(|v| !v.is_empty()).map(|v| Value::String(v.to_string())).collect())
        }
        // Stored as 0-10; a row (and a write) says stars, 0-5.
        "rating" => raw.and_then(|r| r.trim().parse::<f64>().ok()).map(|r| number(r / 2.0)).unwrap_or(Value::Null),
        "series_index" => raw.and_then(|r| r.trim().parse::<f64>().ok()).map(number).unwrap_or(Value::Null),
        _ => raw.map(Value::String).unwrap_or(Value::Null),
    }
}

/// The custom column a field name means: `#label`, or a bare label (what the web client
/// and `Cache::set_field` use). `None` for a standard field.
fn custom_def_of(cache: &lexmechanic_db::cache::Cache, field: &str) -> Option<lexmechanic_db::custom_columns::ColumnDef> {
    if matches!(field, "id" | "title" | "authors" | "tags" | "languages" | "rating" | "series_index" | "series" | "publisher" | "comments" | "pubdate" | "timestamp" | "identifiers") {
        return None;
    }
    cache.custom_column_def(field).ok().flatten()
}

/// What a book held in `field` before a write, as the value a write takes back: a
/// custom column (named bare or `#label`) is read through its own table, with its
/// list/number/yes-no type.
fn previous_value(cache: &lexmechanic_db::cache::Cache, id: i32, field: &str) -> Value {
    if let Some(def) = custom_def_of(cache, field) {
        let raw = cache.get_custom_column_value(id, &def.label).ok().flatten();
        let number = |t: &str| t.trim().parse::<f64>().ok().and_then(serde_json::Number::from_f64).map(Value::Number).unwrap_or(Value::Null);
        return match (raw, def.datatype.as_str()) {
            (None, _) if def.is_multiple => Value::Array(Vec::new()),
            (None, _) => Value::Null,
            (Some(r), _) if def.is_multiple => {
                let (sep, _) = def.separators();
                Value::Array(r.split(sep).map(str::trim).filter(|v| !v.is_empty()).map(|v| Value::String(v.to_string())).collect())
            }
            (Some(r), "bool") => match r.trim() {
                "1" | "true" => Value::Bool(true),
                "0" | "false" => Value::Bool(false),
                _ => Value::Null,
            },
            // A rating stays on the column's own 0-10 scale: that is what a write takes.
            (Some(r), "int" | "float" | "rating") => number(&r),
            (Some(r), _) => Value::String(r),
        };
    }
    // `<label>_index` of a series column.
    if let Some(base) = field.strip_suffix("_index") {
        if custom_def_of(cache, base).is_some_and(|d| d.datatype == "series") {
            return cache.get_custom_column_value(id, field).ok().flatten().and_then(|t| t.trim().parse::<f64>().ok()).and_then(serde_json::Number::from_f64).map(Value::Number).unwrap_or(Value::Null);
        }
    }
    row_value(field, cache.field_for(id, field).ok().flatten())
}

/// A custom column takes its value as text; a list or a yes/no (what `previous` answers
/// with) is turned back into that text.
fn custom_write_value(cache: &lexmechanic_db::cache::Cache, field: &str, value: &Value) -> Value {
    match value {
        Value::Array(items) => match custom_def_of(cache, field) {
            Some(def) => Value::String(items.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(def.separators().1)),
            None => value.clone(),
        },
        Value::Bool(b) if custom_def_of(cache, field).is_some() => Value::String(b.to_string()),
        _ => value.clone(),
    }
}

/// How many books one relative (`add`/`remove`) transaction covers.
const RELATIVE_COMMIT_CHUNK: usize = 1000;

/// The multi-value fields `add`/`remove` work on, with the separator their
/// stored value uses.
fn list_field_separator(field: &str) -> Option<&'static str> {
    match field {
        "tags" | "languages" => Some(", "),
        "authors" => Some(" & "),
        _ => None,
    }
}

/// `{"tags": ["a", ...]}` as `(field, trimmed non-empty values)`.
fn list_edit_values(what: &str, edits: &serde_json::Map<String, Value>) -> Result<Vec<(String, Vec<String>)>, ServerError> {
    let mut out = Vec::new();
    for (field, value) in edits {
        if list_field_separator(field).is_none() {
            return Err(ServerError::BadRequest(format!("{what} works on tags, authors and languages, not {field:?}")));
        }
        let Some(items) = value.as_array() else {
            return Err(ServerError::BadRequest(format!("{what}.{field} must be a list of strings")));
        };
        let mut values = Vec::new();
        for item in items {
            let Some(text) = item.as_str() else {
                return Err(ServerError::BadRequest(format!("{what}.{field} must be a list of strings")));
            };
            let text = text.trim();
            if !text.is_empty() {
                values.push(text.to_string());
            }
        }
        out.push((field.clone(), values));
    }
    Ok(out)
}

/// A book's list after removing and adding values: removal ignores case, and the
/// result has no duplicates (ignoring case), first spelling kept -- what the
/// bulk-edit panel has always computed in the browser.
fn edit_list(current: Vec<String>, remove: &[String], add: &[String]) -> Vec<String> {
    let drop: std::collections::HashSet<String> = remove.iter().map(|v| v.to_lowercase()).collect();
    let kept = current.into_iter().filter(|v| !drop.contains(&v.to_lowercase()));
    if add.is_empty() {
        // A removal alone leaves what remains exactly as it was.
        return kept.collect();
    }
    let mut seen = std::collections::HashSet::new();
    kept.chain(add.iter().cloned()).filter(|v| seen.insert(v.to_lowercase())).collect()
}

/// What a relative edit did to one list of one book: the field, the exact
/// spellings added to it and the ones taken away, so an undo can put back
/// exactly those.
type ListDelta = (String, Vec<String>, Vec<String>);

/// What `add`/`remove` do to one book: the `(field, value)` writes that change
/// something (none when the book already has the result), and for each changed
/// field what was added and removed. `read(field)` gives
/// the book's current list; it is called inside the write transaction, so the
/// result is computed from what the book has when it is written.
fn relative_edit(read: &dyn Fn(&str) -> anyhow::Result<Vec<String>>, adds: &[(String, Vec<String>)], removes: &[(String, Vec<String>)]) -> anyhow::Result<(Vec<(String, String)>, Vec<ListDelta>)> {
    let mut fields: Vec<&str> = adds.iter().chain(removes.iter()).map(|(f, _)| f.as_str()).collect();
    let mut seen = std::collections::HashSet::new();
    fields.retain(|f| seen.insert(*f));
    let mut updates = Vec::new();
    let mut deltas: Vec<ListDelta> = Vec::new();
    for field in fields {
        let sep = list_field_separator(field).expect("checked by list_edit_values");
        let mut current: Vec<String> = read(field)?;
        if field == "authors" && current.is_empty() {
            // A book with no author reads as "Unknown" everywhere else.
            current.push("Unknown".to_string());
        }
        let none = Vec::new();
        let remove = removes.iter().find(|(f, _)| f == field).map(|(_, v)| v).unwrap_or(&none);
        let add = adds.iter().find(|(f, _)| f == field).map(|(_, v)| v).unwrap_or(&none);
        let next = if add.is_empty() && remove.is_empty() { current.clone() } else { edit_list(current.clone(), remove, add) };
        if next != current {
            // Multiset difference by exact spelling, in list order.
            let minus = |from: &[String], other: &[String]| -> Vec<String> {
                let mut left: Vec<&String> = other.iter().collect();
                from.iter()
                    .filter(|v| match left.iter().position(|o| o == v) {
                        Some(i) => {
                            left.remove(i);
                            false
                        }
                        None => true,
                    })
                    .cloned()
                    .collect()
            };
            deltas.push((field.to_string(), minus(&next, &current), minus(&current, &next)));
            updates.push((field.to_string(), next.join(sep)));
        }
    }
    Ok((updates, deltas))
}

/// How many books one batch commits together. A request may name more (the
/// web client sends about 200); they are written in runs of this size, so a
/// huge request never holds the database for the whole of it.
const BATCH_COMMIT_CHUNK: usize = 200;

/// `POST /cdb/set-fields-batch/{library_id}`: the same field `changes` applied
/// to many books in one request, for bulk edit.
///
/// Body: `{"book_ids": [..], "changes": {..}}`, `changes` shaped as for
/// `/cdb/set-fields`; or `{"groups": [{"book_ids": [..], "changes": {..}}, ..]}`
/// for several such sets at once (an edit whose result differs per book but is
/// shared by runs of them). Covers and format changes are per-book operations and are
/// refused here. The answer is `{"updated": [ids], "failed": [{"book_id", "error"}]}`:
/// one book failing (it was deleted meanwhile) does not stop the others.
pub async fn set_fields_batch(State(state): State<AppState>, Path(library_id): Path<String>, Json(body): Json<SetFieldsBatchBody>) -> Result<Json<Value>, ServerError> {
    set_fields_batch_handle(state, Some(library_id), body).await
}

/// [`set_fields_batch`] for a URL with no `{library_id}` segment.
pub async fn set_fields_batch_no_library(State(state): State<AppState>, Json(body): Json<SetFieldsBatchBody>) -> Result<Json<Value>, ServerError> {
    set_fields_batch_handle(state, None, body).await
}

async fn set_fields_batch_handle(state: AppState, library_id: Option<String>, body: SetFieldsBatchBody) -> Result<Json<Value>, ServerError> {
    let cache = state.cache_for(library_id.as_deref()).ok_or_else(|| ServerError::NotFound(format!("no library named {:?}", library_id.clone().unwrap_or_default())))?;
    let SetFieldsBatchBody { book_ids, changes, mut groups, add, remove, previous: want_previous } = body;
    let adds = list_edit_values("add", &add)?;
    let removes = list_edit_values("remove", &remove)?;
    let relative = !adds.is_empty() || !removes.is_empty();
    let mut relative_ids: Vec<i32> = Vec::new();
    if relative {
        if book_ids.is_empty() {
            return Err(ServerError::BadRequest("add/remove need book_ids".to_string()));
        }
        if let Some(field) = changes.keys().find(|f| add.contains_key(*f) || remove.contains_key(*f)) {
            return Err(ServerError::BadRequest(format!("{field:?} is both set and added to or removed from")));
        }
        let mut seen = std::collections::HashSet::new();
        relative_ids = book_ids.iter().copied().filter(|id| seen.insert(*id)).collect();
        if !changes.is_empty() {
            groups.insert(0, BatchGroup { book_ids, changes });
        }
    } else if !book_ids.is_empty() || groups.is_empty() {
        groups.insert(0, BatchGroup { book_ids, changes });
    }

    // Everything is checked before the first write: a bad group must not leave the ones before it applied.
    let mut work: Vec<(Vec<i32>, Vec<(String, String)>)> = Vec::new();
    for group in &groups {
        let mut updates: Vec<(String, String)> = Vec::new();
        for (field, value) in &group.changes {
            if matches!(field.as_str(), "cover" | "added_formats" | "removed_formats") {
                return Err(ServerError::BadRequest(format!("{field:?} cannot be changed for many books at once")));
            }
            let value = &custom_write_value(&cache, field, value);
            let Some(string_value) = value_to_field_string(field, value) else {
                return Err(ServerError::BadRequest(format!("cannot set field {field:?} to {value}")));
            };
            updates.push((field.clone(), string_value));
        }
        if updates.is_empty() {
            return Err(ServerError::BadRequest("no changes to apply".to_string()));
        }
        let mut seen = std::collections::HashSet::new();
        work.push((group.book_ids.iter().copied().filter(|id| seen.insert(*id)).collect(), updates));
    }

    let mut updated: Vec<i32> = Vec::new();
    let mut failed: Vec<Value> = Vec::new();
    // Every (book, changes) of every group, in order, written in runs of
    // BATCH_COMMIT_CHUNK books: one transaction (and one change-log entry) per
    // run however many groups it spans. An undo of a bulk edit is shaped as
    // many small groups with a different value each, and a transaction per
    // group made it 20 times slower than the same books in one group.
    let mut previous = serde_json::Map::new();
    let mut seen_updated: std::collections::HashSet<i32> = std::collections::HashSet::new();
    let items: Vec<(i32, Vec<(String, String)>)> = work.into_iter().flat_map(|(book_ids, updates)| book_ids.into_iter().map(move |id| (id, updates.clone()))).collect();
    for chunk in items.chunks(BATCH_COMMIT_CHUNK) {
        let chunk = chunk.to_vec();
        let (ids, results, before) = tokio::task::spawn_blocking({
            let cache = cache.clone();
            move || {
                // Read first: after the write the old values are gone.
                let before: Vec<(i32, serde_json::Map<String, Value>)> = if want_previous {
                    chunk.iter().map(|(id, updates)| (*id, updates.iter().map(|(field, _)| (field.clone(), previous_value(&cache, *id, field))).collect())).collect()
                } else {
                    Vec::new()
                };
                let results = cache.set_fields_per_book(&chunk);
                (chunk.into_iter().map(|(id, _)| id).collect::<Vec<i32>>(), results, before)
            }
        })
        .await
        .map_err(|e| ServerError::InternalServerError(e.to_string()))?;
        for (id, fields) in before {
            // A book written by two groups keeps, per field, what it held before the first
            // write of that field.
            if let Value::Object(held) = previous.entry(id.to_string()).or_insert_with(|| Value::Object(serde_json::Map::new())) {
                for (field, value) in fields {
                    held.entry(field).or_insert(value);
                }
            }
        }
        for (id, result) in ids.into_iter().zip(results) {
            match result {
                Ok(()) => {
                    if seen_updated.insert(id) {
                        updated.push(id);
                    }
                }
                Err(e) => failed.push(serde_json::json!({ "book_id": id, "error": e.to_string() })),
            }
        }
    }

    // Add/remove: one transaction per RELATIVE_COMMIT_CHUNK books, however many
    // different lists that makes.
    let mut unchanged: Vec<i32> = Vec::new();
    // Per changed book and field, what was added and removed (for an exact undo).
    let mut changes_out = serde_json::Map::new();
    let mut updated_set: std::collections::HashSet<i32> = updated.iter().copied().collect();
    for chunk in relative_ids.chunks(RELATIVE_COMMIT_CHUNK) {
        let chunk = chunk.to_vec();
        let (adds, removes) = (adds.clone(), removes.clone());
        let (changed, same, errors, deltas) = tokio::task::spawn_blocking({
            let cache = cache.clone();
            move || {
                // Each book's new lists are worked out inside the write
                // transaction, from what it has at that moment.
                let deltas: std::sync::Mutex<std::collections::HashMap<i32, Vec<ListDelta>>> = std::sync::Mutex::new(std::collections::HashMap::new());
                let results = cache.edit_lists_for_books(&chunk, &|id, read| {
                    let (updates, delta) = relative_edit(read, &adds, &removes)?;
                    deltas.lock().unwrap().insert(id, delta);
                    Ok(updates)
                });
                let (mut changed, mut same, mut errors): (Vec<Result<i32, (i32, String)>>, Vec<i32>, Vec<(i32, String)>) = (Vec::new(), Vec::new(), Vec::new());
                for (id, result) in chunk.iter().copied().zip(results) {
                    match result {
                        Ok(updates) if updates.is_empty() => same.push(id),
                        Ok(_) => changed.push(Ok(id)),
                        Err(e) => errors.push((id, e.to_string())),
                    }
                }
                (changed, same, errors, deltas.into_inner().unwrap())
            }
        })
        .await
        .map_err(|e| ServerError::InternalServerError(e.to_string()))?;
        for result in changed {
            match result {
                Ok(id) => {
                    if updated_set.insert(id) {
                        updated.push(id);
                    }
                    if let Some(delta) = deltas.get(&id) {
                        let mut per_field = serde_json::Map::new();
                        for (field, added, removed) in delta {
                            per_field.insert(field.clone(), serde_json::json!({ "added": added, "removed": removed }));
                        }
                        changes_out.insert(id.to_string(), Value::Object(per_field));
                    }
                }
                Err((id, error)) => failed.push(serde_json::json!({ "book_id": id, "error": error })),
            }
        }
        for (id, error) in errors {
            failed.push(serde_json::json!({ "book_id": id, "error": error }));
        }
        unchanged.extend(same);
    }

    if !updated.is_empty() {
        web_socket::publish(&state, ChangeEvent::MetadataChanged { book_ids: updated.clone() });
    }
    let mut answer = serde_json::json!({ "updated": updated, "failed": failed, "unchanged": unchanged, "changes": changes_out });
    if want_previous {
        answer["previous"] = Value::Object(previous);
    }
    Ok(Json(answer))
}

#[derive(Debug, Deserialize)]
pub struct CopyToLibraryBody {
    book_ids: Vec<i32>,
    /// Documented key is `move_books`; the bare `move` is accepted too
    /// (an earlier server spelling, and what upstream's API names it).
    #[serde(default, alias = "move")]
    move_books: bool,
    #[serde(default = "default_duplicate_action")]
    duplicate_action: String,
}

fn default_duplicate_action() -> String {
    "add".to_string()
}

/// `?job=true` on the copy routes: run the copy as a library job and answer
/// with its id at once, instead of holding the request until every book is
/// copied. Progress, cancel and the report are on `/library-jobs/{id}`.
#[derive(Debug, Default, Deserialize)]
pub struct CopyToLibraryQuery {
    #[serde(default)]
    job: bool,
}

/// One book's entry in this route's long-standing response shape.
fn legacy_entry(entry: &Value) -> Value {
    let copied_as = entry.get("copied_as").and_then(Value::as_i64);
    if entry["duplicate"] == true {
        return serde_json::json!({"ok": true, "payload": null});
    }
    if let Some(error) = entry["error"].as_str() {
        let mut failed = serde_json::json!({"ok": false, "payload": error});
        if let Some(id) = copied_as {
            failed["copied_as"] = serde_json::json!(id);
        }
        return failed;
    }
    let mut ok = serde_json::json!({"ok": true, "payload": copied_as});
    if entry["skipped_custom_columns"].as_array().is_some_and(|a| !a.is_empty()) {
        ok["skipped_custom_columns"] = entry["skipped_custom_columns"].clone();
    }
    if entry["warnings"].as_array().is_some_and(|a| !a.is_empty()) {
        ok["warnings"] = entry["warnings"].clone();
    }
    ok
}

/// The `{source id: entry}` response of a finished copy, and the ids to tell
/// connected clients about: books added to the destination, books removed
/// from the source.
fn legacy_response(report: &Value) -> (Value, Vec<i32>, Vec<i32>) {
    let mut response = serde_json::Map::new();
    let (mut added, mut removed) = (Vec::new(), Vec::new());
    for entry in report["entries"].as_array().into_iter().flatten() {
        let source_id = entry["source_id"].as_i64().unwrap_or(0) as i32;
        if let Some(id) = entry["copied_as"].as_i64() {
            added.push(id as i32);
        }
        if entry["source_removed"] == true {
            removed.push(source_id);
        }
        response.insert(source_id.to_string(), legacy_entry(entry));
    }
    (Value::Object(response), added, removed)
}

fn publish_copy_events(state: &AppState, added: Vec<i32>, removed: Vec<i32>) {
    if !added.is_empty() {
        web_socket::publish(state, ChangeEvent::BooksAdded { book_ids: added });
    }
    if !removed.is_empty() {
        web_socket::publish(state, ChangeEvent::BooksDeleted { book_ids: removed });
    }
}

async fn copy_to_library_handle(state: AppState, target_library_id: String, source_library_id: Option<String>, query: CopyToLibraryQuery, body: CopyToLibraryBody) -> Result<axum::response::Response, ServerError> {
    use axum::response::IntoResponse;
    let CopyToLibraryBody { book_ids, move_books, duplicate_action } = body;
    if book_ids.is_empty() {
        return Err(ServerError::BadRequest("book_ids must not be empty".to_string()));
    }
    if duplicate_action == "add_formats_to_existing" {
        // Upstream's automerge path (adding incoming formats to an
        // existing identical book) -- `lexmechanic_db::copy_to_library`'s
        // own `copy_one_book` doesn't support it either, see that
        // module's doc.
        return Err(ServerError::BadRequest("duplicate_action=add_formats_to_existing (automerge) is not supported".to_string()));
    }
    if duplicate_action != "add" && duplicate_action != "ignore" {
        return Err(ServerError::BadRequest("duplicate_action must be one of: add, ignore".to_string()));
    }
    let options = lexmechanic_db::copy_to_library::CopyOptions { check_duplicates: duplicate_action == "ignore", move_books };

    let src_cache = state
        .cache_for(source_library_id.as_deref())
        .ok_or_else(|| ServerError::NotFound(format!("no library named {:?}", source_library_id.clone().unwrap_or_default())))?;
    let dest_cache = state.cache_for(Some(&target_library_id)).ok_or_else(|| ServerError::NotFound(format!("no library named {target_library_id:?}")))?;

    // `cache_for` deliberately ignores the library id when the server
    // is serving a single library ([`AppState::cache_for`]: `None =>
    // Some(self.cache)`). That is right for read routes, whose URL
    // shape always carries a library id upstream even in
    // single-library mode -- but it is wrong here, where telling two
    // libraries apart is the entire point of the route.
    //
    // Without this check, copying to a target that does not exist
    // returned 200 and duplicated every book into the library it
    // already lived in. A data-modifying route must not succeed
    // against a target it could not resolve.
    if std::sync::Arc::ptr_eq(&src_cache, &dest_cache) {
        return Err(ServerError::BadRequest(format!(
            "cannot copy into the same library: this server is serving a single library, so {target_library_id:?} resolves to the source library itself"
        )));
    }

    if query.job {
        use crate::library_jobs::{self, CopyJob, JobKind, JobParams, Started};
        let params = JobParams { copy: Some(CopyJob { source: src_cache, book_ids, options }), ..Default::default() };
        return Ok(match library_jobs::start_with(dest_cache, JobKind::Copy, None, params) {
            Started::New(job) => {
                // Connected clients learn of the books when the job is done.
                let (watched, state) = (job.clone(), state.clone());
                tokio::spawn(async move {
                    watched.wait().await;
                    if let Some(report) = watched.report() {
                        let (_, added, removed) = legacy_response(&report);
                        publish_copy_events(&state, added, removed);
                    }
                });
                (axum::http::StatusCode::ACCEPTED, Json(serde_json::json!({"job_id": job.id, "kind": "copy", "state": "running", "already_running": false, "status_url": format!("/library-jobs/{}", job.id)}))).into_response()
            }
            Started::AlreadyRunning(job) => (axum::http::StatusCode::ACCEPTED, Json(serde_json::json!({"job_id": job.id, "kind": "copy", "state": "running", "already_running": true, "status_url": format!("/library-jobs/{}", job.id)}))).into_response(),
            Started::Busy(active) => (axum::http::StatusCode::CONFLICT, Json(serde_json::json!({"error": "another job is already running on this library", "job_id": active.id, "kind": active.kind.name()}))).into_response(),
        });
    }

    let report = tokio::task::spawn_blocking(move || {
        let control = lexmechanic_db::scan_pipeline::JobControl::default();
        lexmechanic_db::copy_to_library::copy_books(&src_cache, &dest_cache, &book_ids, options, &control)
    })
    .await
    .map_err(|e| ServerError::InternalServerError(e.to_string()))?
    .map_err(|e| ServerError::InternalServerError(format!("{e:#}")))?;
    let (response, added_ids, removed_ids) = legacy_response(&serde_json::to_value(&report).map_err(|e| ServerError::InternalServerError(e.to_string()))?);
    publish_copy_events(&state, added_ids, removed_ids);
    Ok(Json(response).into_response())
}

/// `POST /cdb/copy-to-library/{target_library_id}/{library_id}`. Port
/// of `cdb_copy_to_library`, narrowed to what
/// `lexmechanic_db::copy_to_library::copy_one_book` supports: real
/// copy/move with same-author/near-same-title duplicate detection
/// (`duplicate_action` of `add` or `ignore`); `add_formats_to_existing`
/// (automerge) isn't ported (see that module's own doc), and neither
/// is `preserve_date`/`automerge_action` -- both accepted upstream but
/// meaningless without automerge support, so this port doesn't parse
/// them at all rather than silently ignoring accepted-but-inert
/// fields.
pub async fn copy_to_library(State(state): State<AppState>, Path((target_library_id, library_id)): Path<(String, String)>, Query(query): Query<CopyToLibraryQuery>, Json(body): Json<CopyToLibraryBody>) -> Result<axum::response::Response, ServerError> {
    copy_to_library_handle(state, target_library_id, Some(library_id), query, body).await
}

/// Same as [`copy_to_library`], for a URL with no source
/// `{library_id}` segment -- always copies from the default library.
pub async fn copy_to_library_no_source(State(state): State<AppState>, Path(target_library_id): Path<String>, Query(query): Query<CopyToLibraryQuery>, Json(body): Json<CopyToLibraryBody>) -> Result<axum::response::Response, ServerError> {
    copy_to_library_handle(state, target_library_id, None, query, body).await
}

/// One `lexmechanic_db::cli` command reachable via [`cmd`] -- port of a
/// `calibre.db.cli.cmd_*` module's `version` module attribute, plus a
/// Rust closure standing in for its `implementation` function.
/// Upstream's `readonly` module attribute isn't tracked here: this
/// crate's disclosed auth model (see this module's own doc) has no
/// separate write-access gate distinct from ordinary authentication
/// for `readonly` to drive, so there'd be nothing for the field to
/// mean.
struct RemoteCommand {
    version: u32,
    run: fn(&lexmechanic_db::cache::Cache, &[Value]) -> anyhow::Result<Value>,
}

/// Port of `module_for_cmd` + each supported module's own `version`
/// attribute -- a representative subset (issue #426's own DoD
/// explicitly allows this: "not necessarily every `lexmechanic_db::cli`
/// command on day one"), covering both the read-only and write
/// shapes: `search`/`show_metadata` (read-only), `remove` (write).
/// Every other `lexmechanic_db::cli` command is a separate follow-up once
/// picked -- most of them (`list`/`add_custom_column`/
/// `set_metadata`/etc.) currently `println!` their own output and
/// take raw CLI-flag `&[String]` args rather than returning
/// structured data from a request-shaped argument list, so wiring
/// them here means writing a real `implementation`-equivalent per
/// command (as this module does for its three), not just calling
/// their existing CLI-facing `run`. Upstream's own
/// `cmd_add_custom_column.py` module has the identical gap -- its own
/// `implementation()` is `raise NotImplementedError()` -- confirming
/// this isn't a Rust-specific shortcut.
fn remote_command(which: &str) -> Option<RemoteCommand> {
    match which {
        "search" => Some(RemoteCommand { version: 0, run: run_search }),
        "show_metadata" => Some(RemoteCommand { version: 0, run: run_show_metadata }),
        "remove" => Some(RemoteCommand { version: 0, run: run_remove }),
        _ => None,
    }
}

/// Port of `cmd_search.implementation`: `args[0]` is the search query
/// string; returns every matching book id.
fn run_search(cache: &lexmechanic_db::cache::Cache, args: &[Value]) -> anyhow::Result<Value> {
    let query = args.first().and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("expected a search query string as the first argument"))?;
    let ids = lexmechanic_db::search::search(cache, query)?;
    Ok(serde_json::json!(ids))
}

/// Port of `cmd_show_metadata.implementation`: `args[0]` is a book
/// id; returns that book's metadata (this crate's `ajax::book_json`
/// shape, not upstream's own `Metadata` object -- a disclosed,
/// Rust-shaped equivalent, same as every other endpoint in this
/// crate that reports book metadata), or `null` for an unknown id
/// (matching upstream's own `return` with no value).
fn run_show_metadata(cache: &lexmechanic_db::cache::Cache, args: &[Value]) -> anyhow::Result<Value> {
    let book_id = args.first().and_then(|v| v.as_i64()).ok_or_else(|| anyhow::anyhow!("expected a book id as the first argument"))? as i32;
    let ids: std::collections::HashSet<i32> = std::iter::once(book_id).collect();
    let rows = cache.get_data_as_dict(None, false, Some(&ids), false)?;
    Ok(rows.into_iter().next().map(|row| book_json(&row)).unwrap_or(Value::Null))
}

/// Port of `cmd_remove.implementation`: `args[0]` is a list of book
/// ids, `args[1]` is `permanent` -- accepted for request-shape
/// compatibility but has no effect: like the [`delete_books`] handler,
/// the book's own files always go to the library trash, never a permanent
/// delete.
fn run_remove(cache: &lexmechanic_db::cache::Cache, args: &[Value]) -> anyhow::Result<Value> {
    let ids: Vec<i32> = args
        .first()
        .and_then(|v| v.as_array())
        .ok_or_else(|| anyhow::anyhow!("expected a list of book ids as the first argument"))?
        .iter()
        .filter_map(|v| v.as_i64())
        .map(|n| n as i32)
        .collect();
    if ids.is_empty() {
        anyhow::bail!("You must specify at least one book to remove");
    }
    for id in &ids {
        lexmechanic_db::removal::delete_with_file(cache, *id)?;
    }
    Ok(Value::Null)
}

#[derive(Debug, Deserialize)]
pub struct CmdQuery {
    library_id: Option<String>,
}

/// `POST /cdb/cmd/{which}/{version}`. Port of `cdb_run` --
/// `which` names a [`remote_command`] (a representative subset of
/// `lexmechanic_db::cli` commands, see that function's own doc for
/// scope), `version` must match its declared version (a real
/// compatibility check, matching upstream's own contract for the
/// real `calibredb` CLI talking to a remote server). The request
/// body is a JSON array of positional arguments (matching upstream's
/// own `args` tuple shape) -- always parsed as JSON regardless of
/// `Content-Type`; upstream also accepts msgpack-encoded bodies
/// (negotiated via `Content-Type`), which isn't ported (a real,
/// disclosed narrowing -- a msgpack body simply fails JSON parsing
/// and gets a 400, same as any other malformed body). On success,
/// returns `{"result": ...}`; on a command error, returns `{"err":
/// "...", "tb": ""}` **with a 200 status**, matching upstream's own
/// behavior of reporting command failures inside the response body
/// rather than as an HTTP error status (`tb` is always empty -- this
/// crate has no Python-style traceback capture).
///
/// This crate's disclosed auth model (see this module's own doc) has
/// no separate write-access gate distinct from ordinary
/// authentication, so upstream's own `readonly`-gated
/// `ctx.check_for_write_access` call has nothing to port here -- see
/// [`RemoteCommand`]'s own doc.
pub async fn cmd(State(state): State<AppState>, Path((which, version)): Path<(String, String)>, Query(q): Query<CmdQuery>, headers: axum::http::HeaderMap, body: Bytes) -> Result<Json<Value>, ServerError> {
    // The body is parsed as JSON whatever it claims to be, so a cross-site
    // `text/plain` form post (which needs no CORS preflight) would be a valid
    // command. Requiring the JSON type forces a preflight, which this server
    // never grants.
    if !body.is_empty() {
        let is_json = headers.get(axum::http::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).is_some_and(|ct| ct.trim().to_ascii_lowercase().starts_with("application/json"));
        if !is_json {
            return Err(ServerError::BadRequest("Content-Type must be application/json".to_string()));
        }
    }
    let Some(command) = remote_command(&which) else {
        return Err(ServerError::NotFound(format!("No module named: {which}")));
    };
    let Ok(requested_version) = version.parse::<u32>() else {
        return Err(ServerError::NotFound(format!("The module {which} is not available in version: {version}. Make sure the version of calibre used for the server and calibredb match")));
    };
    if requested_version != command.version {
        return Err(ServerError::NotFound(format!(
            "The module {which} is not available in version: {version}. Make sure the version of calibre used for the server and calibredb match"
        )));
    }

    let args: Vec<Value> = if body.is_empty() {
        Vec::new()
    } else {
        serde_json::from_slice(&body).map_err(|_| ServerError::BadRequest("args are not valid encoded data".to_string()))?
    };

    let cache = state
        .cache_for(q.library_id.as_deref())
        .ok_or_else(|| ServerError::NotFound(format!("no library named {:?}", q.library_id.unwrap_or_default())))?;

    let result = tokio::task::spawn_blocking(move || (command.run)(&cache, &args))
        .await
        .map_err(|e| ServerError::InternalServerError(e.to_string()))?;

    Ok(Json(match result {
        Ok(value) => serde_json::json!({"result": value}),
        Err(err) => serde_json::json!({"err": err.to_string(), "tb": ""}),
    }))
}

#[cfg(test)]
mod tests {
    use axum::body::{to_bytes, Body};
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    use lexmechanic_db::cache::Cache;

    const JPEG_MAGIC: &[u8] = &[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F'];

    fn add_test_book(dir: &std::path::Path, cache: &Cache, title: &str, author: &str) -> i32 {
        let source = dir.join(format!("{title}.epub"));
        std::fs::write(&source, b"fake epub bytes").unwrap();
        let mut meta = lexmechanic_ebooks::metadata::MetaInformation::default();
        meta.title = title.to_string();
        meta.authors = vec![author.to_string()];
        cache.add_book(&source, &meta).unwrap()
    }

    /// Split out of [`test_app`] so a test that needs to keep its own
    /// handle on the `Cache` (to read a cover back off disk, say) can
    /// build a router around that same handle rather than a second one
    /// over the same database.
    fn test_state(cache: std::sync::Arc<Cache>) -> crate::AppState {
        crate::AppState { libraries: None, cache, opts: std::sync::Arc::new(crate::opts::ServerOptions::default()), auth: None, changes: crate::web_socket::new_change_broadcaster(), reader_profiles: std::sync::Arc::new(crate::reader_profiles::ProfileStore::new_in_memory().unwrap()), book_cache: std::sync::Arc::new(crate::books_cache::BookCache::open_temp()), jobs: std::sync::Arc::new(crate::jobs::JobsManager::new(4, std::time::Duration::from_secs(3600))), render_jobs: std::sync::Arc::new(crate::render_endpoints::RenderJobRegistry::new()), conversion_jobs: std::sync::Arc::new(crate::convert::ConversionJobRegistry::new()), news_jobs: std::sync::Arc::new(crate::news::NewsJobRegistry::new()), tweak_sessions: std::sync::Arc::new(crate::tweak::TweakSessionRegistry::new()), news_schedules: std::sync::Arc::new(crate::news_scheduler::NewsScheduleStore::new_in_memory().unwrap()), tts_voice: None, plugin_store: None, plugin_registry: std::sync::Arc::new(std::sync::Mutex::new(lexmechanic_customize::registry::PluginRegistry::new())), }
    }

    fn test_app(book_count: usize) -> (tempfile::TempDir, axum::Router) {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::new(dir.path()).unwrap();
        for i in 0..book_count {
            add_test_book(dir.path(), &cache, &format!("Book {i}"), "Author");
        }
        let router = crate::test_router(test_state(std::sync::Arc::new(cache)));
        (dir, router)
    }

    async fn get_json(router: &axum::Router, uri: &str) -> (StatusCode, serde_json::Value) {
        let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
        let resp = router.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let value = if body.is_empty() { serde_json::Value::Null } else { serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null) };
        (status, value)
    }

    async fn post_json(router: &axum::Router, uri: &str, body: serde_json::Value) -> (StatusCode, serde_json::Value) {
        let req = Request::builder().method("POST").uri(uri).header("content-type", "application/json").body(Body::from(body.to_string())).unwrap();
        let resp = router.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let value = if body.is_empty() { serde_json::Value::Null } else { serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null) };
        (status, value)
    }

    async fn post_bytes(router: &axum::Router, uri: &str, body: &[u8]) -> (StatusCode, serde_json::Value) {
        let req = Request::builder().method("POST").uri(uri).body(Body::from(body.to_vec())).unwrap();
        let resp = router.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let value = if body.is_empty() { serde_json::Value::Null } else { serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null) };
        (status, value)
    }

    /// The same two-page fixture `lexmechanic_ebooks::pdf::rasterize` uses
    /// -- one PDF, checked in once. Page 1 draws a blue rectangle and
    /// page 2 a red one, which is how the tests below tell which page
    /// actually became the cover.
    const TWO_PAGE_PDF: &[u8] = include_bytes!("../../lexmechanic_ebooks/tests/data/two-page.pdf");

    /// Adds a PDF the way the `/cdb/add-book` route does -- through
    /// `get_metadata`, not a hand-built `MetaInformation`. That matters
    /// here: rendering page 1 as the cover is something `get_metadata`
    /// does, so a test that supplied its own metadata would silently
    /// not be testing the import-time cover at all.
    fn add_pdf_book(dir: &std::path::Path, cache: &Cache, title: &str) -> i32 {
        let source = dir.join(format!("{title}.pdf"));
        std::fs::write(&source, TWO_PAGE_PDF).unwrap();
        let mut meta = lexmechanic_ebooks::metadata::get_metadata(&source).unwrap();
        // The fixture carries no Info dictionary, and a title is what
        // the library folder is named after.
        meta.title = title.to_string();
        meta.authors = vec!["Author".to_string()];
        cache.add_book(&source, &meta).unwrap()
    }

    /// Skips rather than fails without PDFium installed -- see
    /// `rasterize`'s own tests for why that is the right default.
    fn require_pdfium() -> bool {
        if lexmechanic_ebooks::pdf::rasterize::is_available() {
            return true;
        }
        eprintln!("skipping: no PDFium library available");
        false
    }

    /// Which of the fixture's pages a stored cover came from, read off
    /// the colour of the rectangle that page draws.
    ///
    /// Reports the dominant channel rather than an exact pixel: covers
    /// are stored as JPEG, so the blue rectangle comes back as
    /// (0, 0, 254) and an equality check would fail for a reason that
    /// has nothing to do with which page was rendered.
    fn cover_page(cache: &Cache, book_id: i32) -> &'static str {
        let path = lexmechanic_db::covers::cover_path(cache, book_id).unwrap();
        let img = image::load_from_memory(&std::fs::read(path).unwrap()).unwrap().to_rgb8();
        let scale = img.width() as f32 / 612.0;
        let px = img.get_pixel((200.0 * scale) as u32, ((792.0 - 350.0) * scale) as u32);
        match (px[0], px[2]) {
            (r, b) if b > 200 && r < 60 => "page 1 (blue)",
            (r, b) if r > 200 && b < 60 => "page 2 (red)",
            _ => "neither page's rectangle",
        }
    }

    #[tokio::test]
    async fn cover_from_pdf_page_replaces_the_cover_with_the_page_asked_for() {
        if !require_pdfium() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let cache = std::sync::Arc::new(Cache::new(dir.path()).unwrap());
        let book_id = add_pdf_book(dir.path(), &cache, "Scanned");
        let router = crate::test_router(test_state(cache.clone()));

        // Importing already gave it page 1 (blue).
        assert!(cache.has_cover(book_id).unwrap(), "a PDF should get a cover on import");
        assert_eq!(cover_page(&cache, book_id), "page 1 (blue)");

        // Re-cover from page 2 (red) -- the case this route exists
        // for: page 1 was a blank scan or a title sheet.
        let (status, body) = post_json(&router, &format!("/cdb/cover-from-pdf-page/{book_id}/2"), serde_json::json!(null)).await;
        assert_eq!(status, StatusCode::OK, "got: {body}");
        assert_eq!(cover_page(&cache, book_id), "page 2 (red)");
    }

    #[tokio::test]
    async fn cover_from_pdf_page_rejects_a_page_past_the_end() {
        if !require_pdfium() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let cache = std::sync::Arc::new(Cache::new(dir.path()).unwrap());
        let book_id = add_pdf_book(dir.path(), &cache, "Scanned");
        let router = crate::test_router(test_state(cache.clone()));

        let (status, _) = post_json(&router, &format!("/cdb/cover-from-pdf-page/{book_id}/9"), serde_json::json!(null)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        // And the cover it already had is untouched.
        assert_eq!(cover_page(&cache, book_id), "page 1 (blue)");
    }

    #[tokio::test]
    async fn cover_from_pdf_page_404s_for_a_book_with_no_pdf() {
        // Book 1 is the EPUB `test_app` adds -- a real book, just not
        // one with a PDF to render.
        let (_dir, router) = test_app(1);
        let (status, _) = post_json(&router, "/cdb/cover-from-pdf-page/1/1", serde_json::json!(null)).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn delete_books_removes_only_the_requested_book() {
        let (_dir, router) = test_app(2);
        let (status, body) = post_json(&router, "/cdb/delete-books/1", serde_json::json!(null)).await;
        assert_eq!(status, StatusCode::OK, "got: {body}");

        let (status, _) = get_json(&router, "/ajax/book/1").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, book2) = get_json(&router, "/ajax/book/2").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(book2["title"], "Book 1");
    }

    /// A failing book in the middle of a bulk delete must not stop the books
    /// after it, and the ones that did go are reported (so announced).
    #[tokio::test]
    async fn a_bulk_delete_survives_one_failing_book() {
        let (_dir, router) = test_app(3);
        let (status, body) = post_json(&router, "/cdb/delete-books/1,9999,3", serde_json::json!(null)).await;
        assert_eq!(status, StatusCode::OK, "got: {body}");
        assert_eq!(body["deleted"], serde_json::json!([1, 3]), "{body}");
        let failed = body["failed"].as_array().expect("a failed list");
        assert_eq!(failed.len(), 1, "{body}");
        assert_eq!(failed[0]["book_id"], 9999);
        assert!(failed[0]["error"].as_str().is_some_and(|e| !e.is_empty()));

        assert_eq!(get_json(&router, "/ajax/book/1").await.0, StatusCode::NOT_FOUND);
        assert_eq!(get_json(&router, "/ajax/book/3").await.0, StatusCode::NOT_FOUND);
        assert_eq!(get_json(&router, "/ajax/book/2").await.0, StatusCode::OK);
    }

    #[tokio::test]
    async fn set_fields_batch_applies_one_change_to_many_books_and_reports_a_bad_id_alone() {
        let (_dir, router) = test_app(3);
        let (status, body) = post_json(&router, "/cdb/set-fields-batch/default", serde_json::json!({"book_ids": [1, 9999, 3], "changes": {"tags": ["red", "blue"], "publisher": "Acme"}})).await;
        assert_eq!(status, StatusCode::OK, "got: {body}");
        assert_eq!(body["updated"], serde_json::json!([1, 3]), "{body}");
        let failed = body["failed"].as_array().unwrap();
        assert_eq!(failed.len(), 1, "{body}");
        assert_eq!(failed[0]["book_id"], 9999);
        assert!(failed[0]["error"].as_str().is_some_and(|e| !e.is_empty()));

        for id in [1, 3] {
            let (_, book) = get_json(&router, &format!("/ajax/book/{id}")).await;
            assert_eq!(book["tags"], serde_json::json!(["red", "blue"]), "{book}");
            assert_eq!(book["publisher"], "Acme");
        }
        let (_, untouched) = get_json(&router, "/ajax/book/2").await;
        assert_eq!(untouched["tags"], serde_json::json!([]));
    }

    /// Many groups in one request are one transaction and one change-log
    /// entry (per run of 200 books), not one of each per group -- the shape
    /// of an undo of a bulk edit, which was 20 times slower than the same
    /// books in one group.
    #[tokio::test]
    async fn set_fields_batch_writes_all_its_groups_as_one_logged_batch() {
        let (dir, router) = test_app(6);
        let entries = || std::fs::read_dir(dir.path().join(".lexmechanic").join("changes")).map(|d| d.flatten().filter(|e| e.file_name().to_string_lossy().ends_with(".json")).count()).unwrap_or(0);
        let before = entries();
        let groups: Vec<serde_json::Value> = (1..=6).map(|id| serde_json::json!({"book_ids": [id], "changes": {"publisher": format!("House {id}"), "tags": [format!("tag {id}")]}})).collect();
        let (status, resp) = post_json(&router, "/cdb/set-fields-batch", serde_json::json!({ "groups": groups })).await;
        assert_eq!(status, StatusCode::OK, "got: {resp}");
        assert_eq!(resp["updated"], serde_json::json!([1, 2, 3, 4, 5, 6]));
        assert_eq!(entries() - before, 1, "six groups, one change-log entry");
        for id in 1..=6 {
            let (_, book) = get_json(&router, &format!("/ajax/book/{id}")).await;
            assert_eq!(book["publisher"], format!("House {id}"), "{book}");
        }
    }

    /// `previous: true` answers with what the written fields held, in the types a book row has, so a
    /// bulk edit can offer Undo without reading every book first; writing those values back restores them.
    #[tokio::test]
    async fn set_fields_batch_can_answer_with_the_values_it_replaced() {
        let (_dir, router) = test_app(3);
        // Give books 1 and 2 something to replace.
        post_json(&router, "/cdb/set-fields-batch/default", serde_json::json!({"book_ids": [1], "changes": {"publisher": "Old House", "tags": ["x", "y"], "rating": 3}})).await;

        let (status, body) = post_json(&router, "/cdb/set-fields-batch/default", serde_json::json!({"book_ids": [1, 2], "changes": {"publisher": "Acme", "tags": ["z"], "rating": 4}, "previous": true})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["updated"], serde_json::json!([1, 2]), "{body}");
        assert_eq!(body["previous"]["1"]["publisher"], "Old House", "{body}");
        assert_eq!(body["previous"]["1"]["tags"], serde_json::json!(["x", "y"]));
        assert_eq!(body["previous"]["1"]["rating"].as_f64(), Some(3.0), "stars, as a book row says them");
        // A book that had nothing reads as nothing: no publisher is `null`, no tags is an empty list.
        assert!(body["previous"]["2"]["publisher"].is_null() || body["previous"]["2"]["publisher"] == "", "{body}");
        assert_eq!(body["previous"]["2"]["tags"], serde_json::json!([]));

        // Not asked for: not sent.
        let (_, plain) = post_json(&router, "/cdb/set-fields-batch/default", serde_json::json!({"book_ids": [3], "changes": {"publisher": "Acme"}})).await;
        assert!(plain.get("previous").is_none(), "{plain}");

        // And the values are what writing them back needs.
        let (_, undo) = post_json(&router, "/cdb/set-fields-batch/default", serde_json::json!({"book_ids": [1], "changes": {"publisher": body["previous"]["1"]["publisher"], "tags": body["previous"]["1"]["tags"], "rating": body["previous"]["1"]["rating"]}})).await;
        assert_eq!(undo["updated"], serde_json::json!([1]), "{undo}");
        let (_, book) = get_json(&router, "/ajax/book/1").await;
        assert_eq!((book["publisher"].as_str(), &book["tags"]), (Some("Old House"), &serde_json::json!(["x", "y"])));
    }

    /// A custom column named by its bare label (what the bulk panel sends) answers `previous` too,
    /// and the answer can be written straight back. A book in two groups keeps every field's
    /// first value and is listed once (findings 1 and 7).
    #[tokio::test]
    async fn set_fields_batch_previous_covers_bare_custom_labels_and_duplicate_books() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::new(dir.path()).unwrap();
        cache.add_custom_column("genre", "Genre", "text", true).unwrap();
        cache.add_custom_column("seen", "Seen", "bool", false).unwrap();
        cache.add_custom_column("pages", "Pages", "int", false).unwrap();
        let id = add_test_book(dir.path(), &cache, "T", "A");
        cache.set_custom_column_value(id, "genre", "scifi, noir").unwrap();
        cache.set_custom_column_value(id, "seen", "true").unwrap();
        cache.set_custom_column_value(id, "pages", "300").unwrap();
        cache.set_field(id, "publisher", "Old House").unwrap();
        cache.set_field(id, "tags", "x, y").unwrap();
        let router = crate::test_router(test_state(std::sync::Arc::new(cache)));

        let (status, body) = post_json(&router, "/cdb/set-fields-batch/default", serde_json::json!({
            "groups": [
                {"book_ids": [id], "changes": {"genre": ["opera"], "seen": false, "pages": 5, "publisher": "Acme"}},
                {"book_ids": [id], "changes": {"tags": ["z"], "publisher": "Other"}}
            ],
            "previous": true
        })).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["updated"], serde_json::json!([id]), "listed once: {body}");
        let prev = &body["previous"][id.to_string()];
        assert_eq!(prev["genre"], serde_json::json!(["scifi", "noir"]), "{body}");
        assert_eq!(prev["seen"], serde_json::json!(true), "{body}");
        assert_eq!(prev["pages"].as_f64(), Some(300.0), "{body}");
        assert_eq!(prev["publisher"], "Old House", "first value wins: {body}");
        assert_eq!(prev["tags"], serde_json::json!(["x", "y"]), "fields of the second group are kept: {body}");

        // Writing the answer back restores the custom values.
        let (status, undo) = post_json(&router, "/cdb/set-fields-batch/default", serde_json::json!({"book_ids": [id], "changes": {"genre": prev["genre"], "seen": prev["seen"], "pages": prev["pages"]}})).await;
        assert_eq!(status, StatusCode::OK, "{undo}");
        assert_eq!(undo["updated"], serde_json::json!([id]), "{undo}");
        let (_, again) = post_json(&router, "/cdb/set-fields-batch/default", serde_json::json!({"book_ids": [id], "changes": {"genre": ["x"]}, "previous": true})).await;
        assert_eq!(again["previous"][id.to_string()]["genre"], serde_json::json!(["scifi", "noir"]), "{again}");
    }

    #[tokio::test]
    async fn set_fields_batch_takes_groups_of_books_with_their_own_changes() {
        let (_dir, router) = test_app(3);
        let body = serde_json::json!({"groups": [
            {"book_ids": [1, 2], "changes": {"tags": ["shared"]}},
            {"book_ids": [3], "changes": {"tags": ["shared", "extra"]}},
        ]});
        let (status, resp) = post_json(&router, "/cdb/set-fields-batch", body).await;
        assert_eq!(status, StatusCode::OK, "got: {resp}");
        assert_eq!(resp["updated"], serde_json::json!([1, 2, 3]));
        let (_, third) = get_json(&router, "/ajax/book/3").await;
        assert_eq!(third["tags"], serde_json::json!(["shared", "extra"]));
        let (_, first) = get_json(&router, "/ajax/book/1").await;
        assert_eq!(first["tags"], serde_json::json!(["shared"]));

        // A bad group refuses the whole request before any book is written.
        let bad = serde_json::json!({"groups": [
            {"book_ids": [1], "changes": {"publisher": "Nope"}},
            {"book_ids": [2], "changes": {"cover": "data:"}},
        ]});
        let (status, _) = post_json(&router, "/cdb/set-fields-batch", bad).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (_, after) = get_json(&router, "/ajax/book/1").await;
        assert_ne!(after["publisher"], "Nope", "nothing before the bad group was applied");
    }

    #[tokio::test]
    async fn set_fields_batch_refuses_cover_and_format_changes_and_an_empty_change_set() {
        let (_dir, router) = test_app(1);
        let (status, _) = post_json(&router, "/cdb/set-fields-batch/default", serde_json::json!({"book_ids": [1], "changes": {"removed_formats": ["epub"]}})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = post_json(&router, "/cdb/set-fields-batch/default", serde_json::json!({"book_ids": [1], "changes": {}})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    /// `edit_list` is what the bulk-edit panel has always computed in the browser
    /// (`applyListEdit`): removal ignores case, no duplicates (ignoring case), first
    /// spelling and order kept. Pin it against a literal copy of that algorithm.
    #[test]
    fn edit_list_matches_the_browsers_apply_list_edit() {
        fn browser(current: &[&str], mode: &str, values: &[&str]) -> Vec<String> {
            match mode {
                "add" => {
                    let mut seen = std::collections::HashSet::new();
                    current.iter().chain(values.iter()).filter(|v| seen.insert(v.to_lowercase())).map(|v| v.to_string()).collect()
                }
                _ => {
                    let drop: std::collections::HashSet<String> = values.iter().map(|v| v.to_lowercase()).collect();
                    current.iter().filter(|v| !drop.contains(&v.to_lowercase())).map(|v| v.to_string()).collect()
                }
            }
        }
        let cases: [(&[&str], &[&str]); 5] = [(&[], &["a"]), (&["a", "B", "c"], &["b", "D"]), (&["x", "X", "y"], &["Y"]), (&["Fiction", "History"], &["fiction", "fiction"]), (&["é", "É"], &["É", "z"])];
        for (current, values) in cases {
            let owned: Vec<String> = current.iter().map(|s| s.to_string()).collect();
            let vals: Vec<String> = values.iter().map(|s| s.to_string()).collect();
            assert_eq!(super::edit_list(owned.clone(), &[], &vals), browser(current, "add", values), "add {values:?} to {current:?}");
            assert_eq!(super::edit_list(owned, &vals, &[]), browser(current, "remove", values), "remove {values:?} from {current:?}");
        }
    }

    #[tokio::test]
    async fn set_fields_batch_adds_and_removes_values_without_the_client_reading_the_books() {
        let (_dir, router) = test_app(4);
        // Give the books different tag lists, as they would have in a real library.
        for (id, tags) in [(1, serde_json::json!(["Sci-Fi", "old"])), (2, serde_json::json!(["old"])), (3, serde_json::json!(["new"]))] {
            let (status, _) = post_json(&router, "/cdb/set-fields-batch/default", serde_json::json!({"book_ids": [id], "changes": {"tags": tags}})).await;
            assert_eq!(status, StatusCode::OK);
        }

        let (status, body) = post_json(&router, "/cdb/set-fields-batch/default", serde_json::json!({"book_ids": [1, 2, 3, 4, 9999], "add": {"tags": ["new", " Brand "]}, "remove": {"tags": ["OLD"]}})).await;
        assert_eq!(status, StatusCode::OK, "got: {body}");
        // Book 3 already has "new" and no "old", but still gets "Brand".
        assert_eq!(body["updated"], serde_json::json!([1, 2, 3, 4]), "{body}");
        assert_eq!(body["failed"].as_array().unwrap().len(), 1, "{body}");
        for (id, want) in [(1, serde_json::json!(["Sci-Fi", "new", "Brand"])), (2, serde_json::json!(["new", "Brand"])), (3, serde_json::json!(["new", "Brand"])), (4, serde_json::json!(["new", "Brand"]))] {
            let (_, book) = get_json(&router, &format!("/ajax/book/{id}")).await;
            assert_eq!(book["tags"], want, "book {id}: {book}");
        }

        // Doing it again changes nothing: reported as unchanged, not as updated.
        let (_, again) = post_json(&router, "/cdb/set-fields-batch/default", serde_json::json!({"book_ids": [1, 2], "add": {"tags": ["new"]}})).await;
        assert_eq!(again["updated"], serde_json::json!([]), "{again}");
        assert_eq!(again["unchanged"], serde_json::json!([1, 2]), "{again}");
    }

    /// The answer names, per changed book, the exact spellings an add put in and a
    /// remove took out -- what an exact undo needs.
    #[tokio::test]
    async fn set_fields_batch_reports_what_each_book_gained_and_lost() {
        let (_dir, router) = test_app(3);
        for (id, tags) in [(1, serde_json::json!(["Alpha"])), (2, serde_json::json!(["beta", "Gamma"]))] {
            let (status, _) = post_json(&router, "/cdb/set-fields-batch/default", serde_json::json!({"book_ids": [id], "changes": {"tags": tags}})).await;
            assert_eq!(status, StatusCode::OK);
        }
        // Book 1 has "Alpha" already (other case), so it gains only "b"; 2 gains both; 3 gains both.
        let (_, add) = post_json(&router, "/cdb/set-fields-batch/default", serde_json::json!({"book_ids": [1, 2, 3], "add": {"tags": ["alpha", "b"]}})).await;
        assert_eq!(add["changes"]["1"]["tags"], serde_json::json!({"added": ["b"], "removed": []}), "{add}");
        assert_eq!(add["changes"]["2"]["tags"], serde_json::json!({"added": ["alpha", "b"], "removed": []}), "{add}");
        assert_eq!(add["changes"]["3"]["tags"], serde_json::json!({"added": ["alpha", "b"], "removed": []}), "{add}");

        // Removal ignores case and reports the spelling the book had.
        let (_, rem) = post_json(&router, "/cdb/set-fields-batch/default", serde_json::json!({"book_ids": [1, 2, 3], "remove": {"tags": ["BETA", "gamma", "ALPHA"]}})).await;
        assert_eq!(rem["changes"]["1"]["tags"], serde_json::json!({"added": [], "removed": ["Alpha"]}), "{rem}");
        assert_eq!(rem["changes"]["2"]["tags"], serde_json::json!({"added": [], "removed": ["beta", "Gamma", "Alpha"]}), "{rem}");
        assert_eq!(rem["changes"]["3"]["tags"], serde_json::json!({"added": [], "removed": ["Alpha"]}), "{rem}");
        // A book that did not change is not in `changes`.
        let (_, again) = post_json(&router, "/cdb/set-fields-batch/default", serde_json::json!({"book_ids": [1], "remove": {"tags": ["zzz"]}})).await;
        assert_eq!(again["changes"], serde_json::json!({}), "{again}");
    }

    #[tokio::test]
    async fn set_fields_batch_add_remove_covers_authors_and_refuses_what_it_cannot_do() {
        let (_dir, router) = test_app(1);
        let (_, before) = get_json(&router, "/ajax/book/1").await;
        let (status, body) = post_json(&router, "/cdb/set-fields-batch/default", serde_json::json!({"book_ids": [1], "add": {"authors": ["Extra Person"]}})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (_, after) = get_json(&router, "/ajax/book/1").await;
        let mut want = before["authors"].as_array().cloned().unwrap_or_default();
        want.push(serde_json::json!("Extra Person"));
        assert_eq!(after["authors"], serde_json::Value::Array(want), "{after}");

        for bad in [serde_json::json!({"book_ids": [1], "add": {"title": ["x"]}}), serde_json::json!({"book_ids": [1], "add": {"tags": "x"}}), serde_json::json!({"add": {"tags": ["x"]}}), serde_json::json!({"book_ids": [1], "changes": {"tags": ["y"]}, "add": {"tags": ["x"]}})] {
            let (status, _) = post_json(&router, "/cdb/set-fields-batch/default", bad.clone()).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
        }
    }

    #[tokio::test]
    async fn set_fields_batch_add_can_be_combined_with_a_plain_change_for_the_same_books() {
        let (_dir, router) = test_app(2);
        let (status, body) = post_json(&router, "/cdb/set-fields-batch/default", serde_json::json!({"book_ids": [1, 2], "changes": {"publisher": "Acme"}, "add": {"tags": ["t"]}})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["updated"], serde_json::json!([1, 2]), "each book once: {body}");
        let (_, book) = get_json(&router, "/ajax/book/2").await;
        assert_eq!(book["publisher"], "Acme");
        assert_eq!(book["tags"], serde_json::json!(["t"]));
    }

    #[tokio::test]
    async fn delete_books_with_a_real_library_id_segment_targets_that_library() {
        // Issue #500: the real RapydScript client always sends a
        // trailing /{library_id} segment -- confirm it's honored, not
        // silently ignored, and that the book is really gone from the
        // NAMED library (checked directly through the broker's own
        // still-open Cache, since /ajax/book has no library_id-aware
        // route to check through over HTTP).
        let (src_dir, _dest_dir, broker, router) = test_app_with_two_libraries();
        let src_name = src_dir.path().file_name().unwrap().to_str().unwrap();
        let src_cache = broker.get(Some(src_name)).unwrap();
        assert!(src_cache.field_for(1, "title").unwrap().is_some(), "book 1 should exist in the source library before deleting");

        let (status, _) = post_json(&router, &format!("/cdb/delete-books/1/{src_name}"), serde_json::json!(null)).await;
        assert_eq!(status, StatusCode::OK);
        assert!(src_cache.field_for(1, "title").unwrap().is_none(), "the book should really be gone from the named library");
    }

    #[tokio::test]
    async fn delete_books_404s_for_an_unknown_library_id() {
        // Must use multi-library mode: in single-library mode
        // (`AppState::libraries == None`), `cache_for` always falls
        // back to the default library regardless of the requested
        // name (that's deliberate pre-#423 compatibility behavior,
        // not a bug) -- an unknown name can only actually 404 once a
        // real `LibraryBroker` is involved.
        let (_src_dir, _dest_dir, _broker, router) = test_app_with_two_libraries();
        let (status, _) = post_json(&router, "/cdb/delete-books/1/no-such-library", serde_json::json!(null)).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn delete_books_rejects_a_non_integer_id() {
        let (_dir, router) = test_app(1);
        let (status, _) = post_json(&router, "/cdb/delete-books/bogus", serde_json::json!(null)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn set_cover_accepts_real_jpeg_bytes() {
        let (_dir, router) = test_app(1);
        let (status, body) = post_bytes(&router, "/cdb/set-cover/1", JPEG_MAGIC).await;
        assert_eq!(status, StatusCode::OK, "got: {body}");
        assert_eq!(body, serde_json::json!([1]));
    }

    #[tokio::test]
    async fn set_cover_rejects_non_image_bytes() {
        let (_dir, router) = test_app(1);
        let (status, _) = post_bytes(&router, "/cdb/set-cover/1", b"not an image").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn set_fields_updates_title_and_returns_the_new_book_json() {
        let (_dir, router) = test_app(1);
        let (status, body) = post_json(&router, "/cdb/set-fields/1", serde_json::json!({"changes": {"title": "New Title"}})).await;
        assert_eq!(status, StatusCode::OK, "got: {body}");
        assert_eq!(body["1"]["title"], "New Title");

        let (_, book) = get_json(&router, "/ajax/book/1").await;
        assert_eq!(book["title"], "New Title");
    }

    #[tokio::test]
    async fn set_fields_returns_the_file_fields_the_table_columns_show() {
        let (_dir, router) = test_app(1);
        let (_, listed) = get_json(&router, "/ajax/books?ids=1&files=1").await;
        let before = &listed["1"];
        assert!(before["size"].is_number(), "fixture has a sized format: {before}");
        let (status, body) = post_json(&router, "/cdb/set-fields/1", serde_json::json!({"changes": {"publisher": "Acme"}})).await;
        assert_eq!(status, StatusCode::OK, "got: {body}");
        for field in ["size", "folder", "file_name"] {
            assert_eq!(body["1"][field], before[field], "{field} kept after an edit: {body}");
        }
    }

    #[tokio::test]
    async fn set_fields_updates_authors_and_tags_arrays() {
        let (_dir, router) = test_app(1);
        let (status, body) = post_json(
            &router,
            "/cdb/set-fields/1",
            serde_json::json!({"changes": {"authors": ["Jane Doe", "John Smith"], "tags": ["scifi", "classic"]}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "got: {body}");
        assert_eq!(body["1"]["authors"], serde_json::json!(["Jane Doe", "John Smith"]));
        let mut tags: Vec<&str> = body["1"]["tags"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
        tags.sort();
        assert_eq!(tags, vec!["classic", "scifi"]);
    }

    #[tokio::test]
    async fn set_fields_halves_the_display_rating_back_to_storage_scale() {
        let (_dir, router) = test_app(1);
        // Client sends the 0..5 display rating (what /ajax/book returns);
        // storage is 0..10 -- see value_to_field_string's "rating" arm.
        let (status, body) = post_json(&router, "/cdb/set-fields/1", serde_json::json!({"changes": {"rating": 4.0}})).await;
        assert_eq!(status, StatusCode::OK, "got: {body}");
        assert_eq!(body["1"]["rating"], 4.0);
    }

    #[tokio::test]
    async fn set_fields_sets_cover_from_base64_jpeg() {
        use base64::Engine;
        let (_dir, router) = test_app(1);
        let encoded = base64::engine::general_purpose::STANDARD.encode(JPEG_MAGIC);
        let (status, body) = post_json(&router, "/cdb/set-fields/1", serde_json::json!({"changes": {"cover": format!("data:image/jpeg;base64,{encoded}")}})).await;
        assert_eq!(status, StatusCode::OK, "got: {body}");
    }

    #[tokio::test]
    async fn set_fields_rejects_clearing_the_cover() {
        let (_dir, router) = test_app(1);
        let (status, _) = post_json(&router, "/cdb/set-fields/1", serde_json::json!({"changes": {"cover": null}})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn set_fields_adds_and_removes_formats() {
        use base64::Engine;
        let (_dir, router) = test_app(1);
        let encoded = base64::engine::general_purpose::STANDARD.encode(b"fake pdf bytes");
        let (status, body) = post_json(
            &router,
            "/cdb/set-fields/1",
            serde_json::json!({"changes": {"added_formats": [{"ext": "pdf", "data_url": format!("data:application/pdf;base64,{encoded}")}]}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "got: {body}");
        let formats: Vec<&str> = body["1"]["formats"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
        assert!(formats.contains(&"pdf"), "expected pdf in formats, got: {formats:?}");
        assert!(formats.contains(&"epub"), "expected epub in formats, got: {formats:?}");

        let (status, body) = post_json(&router, "/cdb/set-fields/1", serde_json::json!({"changes": {"removed_formats": ["pdf"]}})).await;
        assert_eq!(status, StatusCode::OK, "got: {body}");
        let formats: Vec<&str> = body["1"]["formats"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
        assert!(!formats.contains(&"pdf"), "expected pdf removed, got: {formats:?}");
    }

    #[tokio::test]
    async fn set_fields_rejects_an_unwritable_field() {
        let (_dir, router) = test_app(1);
        let (status, _) = post_json(&router, "/cdb/set-fields/1", serde_json::json!({"changes": {"db_id": 5}})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn set_fields_with_a_real_library_id_segment_targets_that_library() {
        let (src_dir, _dest_dir, broker, router) = test_app_with_two_libraries();
        let src_name = src_dir.path().file_name().unwrap().to_str().unwrap();
        let src_cache = broker.get(Some(src_name)).unwrap();

        let (status, body) = post_json(&router, &format!("/cdb/set-fields/1/{src_name}"), serde_json::json!({"changes": {"title": "Retitled"}})).await;
        assert_eq!(status, StatusCode::OK, "got: {body}");
        assert_eq!(body["1"]["title"], "Retitled");
        assert_eq!(src_cache.field_for(1, "title").unwrap().as_deref(), Some("Retitled"), "the write should have really landed in the named library");
    }

    #[tokio::test]
    async fn set_fields_404s_for_an_unknown_library_id() {
        // See `delete_books_404s_for_an_unknown_library_id`'s own
        // comment for why this needs multi-library mode.
        let (_src_dir, _dest_dir, _broker, router) = test_app_with_two_libraries();
        let (status, _) = post_json(&router, "/cdb/set-fields/1/no-such-library", serde_json::json!({"changes": {"title": "x"}})).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn set_fields_rejects_a_path_traversal_extension_in_added_formats() {
        // `ext` is embedded directly into a filesystem path (the temp
        // upload file here, and the book's own destination filename
        // inside `Cache::add_format`) -- a `../`-laden extension must
        // be rejected outright, not just neutralized downstream.
        use base64::Engine;
        let (dir, router) = test_app(1);
        let encoded = base64::engine::general_purpose::STANDARD.encode(b"pwned");
        let evil_ext = "../../../../../../../../tmp/cdb-traversal-poc";
        let (status, body) = post_json(
            &router,
            "/cdb/set-fields/1",
            serde_json::json!({"changes": {"added_formats": [{"ext": evil_ext, "data_url": format!("data:application/octet-stream;base64,{encoded}")}]}}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "got: {body}");
        assert!(!std::path::Path::new("/tmp/cdb-traversal-poc").exists(), "path traversal payload escaped the intended directory");
        let _ = dir; // keep the temp library alive for the duration of the request above
    }

    // `Title\n\n\nAuthor\n` is the real txt::get_metadata pattern
    // (TXT_PAT: title, three blank lines, author) -- a genuine format
    // this endpoint's metadata sniffing understands, not a stub.
    fn txt_fixture(title: &str, author: &str) -> Vec<u8> {
        format!("{title}\n\n\n{author}\n").into_bytes()
    }

    async fn post_bytes_to(router: &axum::Router, uri: &str, body: Vec<u8>) -> (StatusCode, serde_json::Value) {
        let req = Request::builder().method("POST").uri(uri).body(Body::from(body)).unwrap();
        let resp = router.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let value = if body.is_empty() { serde_json::Value::Null } else { serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null) };
        (status, value)
    }

    #[tokio::test]
    async fn add_book_extracts_real_metadata_and_adds_the_book() {
        let (_dir, router) = test_app(0);
        let (status, body) = post_bytes_to(&router, "/cdb/add-book/job1/n/new-book.txt/default", txt_fixture("Test Book", "Jane Doe")).await;
        assert_eq!(status, StatusCode::OK, "got: {body}");
        assert_eq!(body["title"], "Test Book");
        assert_eq!(body["authors"], serde_json::json!(["Jane Doe"]));
        assert_eq!(body["id"], "job1");
        let book_id = body["book_id"].as_i64().expect("expected a real book_id");

        let (_, fetched) = get_json(&router, &format!("/ajax/book/{book_id}")).await;
        assert_eq!(fetched["title"], "Test Book");
    }

    #[tokio::test]
    async fn add_book_rejects_a_filename_with_no_extension() {
        let (_dir, router) = test_app(0);
        let (status, _) = post_bytes_to(&router, "/cdb/add-book/job1/n/noext/default", txt_fixture("T", "A")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    /// Same as [`test_app`], but seeds one specific book (title/author)
    /// via the *same* `Cache` instance the router itself holds --
    /// unlike opening a second, separate `Cache::new` against the same
    /// directory (which briefly holds two independent
    /// `LibraryHandle`s against one library and can race: the first's
    /// OS-level write lock isn't always visibly released before the
    /// second tries to acquire it, intermittently failing with
    /// `AlreadyLocked`/"another process already holds the writer
    /// lock"). One shared `Cache` avoids the race entirely.
    fn test_app_with_book(title: &str, author: &str) -> (tempfile::TempDir, axum::Router) {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::new(dir.path()).unwrap();
        add_test_book(dir.path(), &cache, title, author);
        let state = crate::AppState { libraries: None, cache: std::sync::Arc::new(cache), opts: std::sync::Arc::new(crate::opts::ServerOptions::default()), auth: None, changes: crate::web_socket::new_change_broadcaster(), reader_profiles: std::sync::Arc::new(crate::reader_profiles::ProfileStore::new_in_memory().unwrap()), book_cache: std::sync::Arc::new(crate::books_cache::BookCache::open_temp()), jobs: std::sync::Arc::new(crate::jobs::JobsManager::new(4, std::time::Duration::from_secs(3600))), render_jobs: std::sync::Arc::new(crate::render_endpoints::RenderJobRegistry::new()), conversion_jobs: std::sync::Arc::new(crate::convert::ConversionJobRegistry::new()), news_jobs: std::sync::Arc::new(crate::news::NewsJobRegistry::new()), tweak_sessions: std::sync::Arc::new(crate::tweak::TweakSessionRegistry::new()), news_schedules: std::sync::Arc::new(crate::news_scheduler::NewsScheduleStore::new_in_memory().unwrap()), tts_voice: None, plugin_store: None, plugin_registry: std::sync::Arc::new(std::sync::Mutex::new(lexmechanic_customize::registry::PluginRegistry::new())), };
        let router = crate::test_router(state);
        (dir, router)
    }

    #[tokio::test]
    async fn add_book_reports_a_duplicate_without_adding_it() {
        let (_dir, router) = test_app_with_book("Test Book", "Jane Doe");

        let (status, body) = post_bytes_to(&router, "/cdb/add-book/job1/n/new-book.txt/default", txt_fixture("Test Book", "Jane Doe")).await;
        assert_eq!(status, StatusCode::OK, "got: {body}");
        assert!(body.get("book_id").is_none(), "should not have added a duplicate, got: {body}");
        let duplicates = body["duplicates"].as_array().expect("expected a duplicates list");
        assert_eq!(duplicates.len(), 1);
        assert_eq!(duplicates[0]["title"], "Test Book");
    }

    #[tokio::test]
    async fn add_book_with_add_duplicates_flag_adds_anyway() {
        let (_dir, router) = test_app_with_book("Test Book", "Jane Doe");

        let (status, body) = post_bytes_to(&router, "/cdb/add-book/job1/y/new-book.txt/default", txt_fixture("Test Book", "Jane Doe")).await;
        assert_eq!(status, StatusCode::OK, "got: {body}");
        assert!(body.get("book_id").is_some(), "add_duplicates=y should add anyway, got: {body}");

        let (_, all_books) = get_json(&router, "/ajax/books").await;
        assert_eq!(all_books.as_object().unwrap().len(), 2);
    }

    /// Two real, separately opened libraries wired into `AppState`
    /// via a real `LibraryBroker` (issue #423), the source seeded
    /// with one book -- for exercising `copy-to-library` end to end.
    /// Returns the broker itself (not just the router) so tests can
    /// inspect/seed either library through the same already-open
    /// `Cache` the router holds, rather than opening a second,
    /// independent `Cache::new` against a directory the broker (and
    /// so the still-alive router) already has open -- see
    /// `test_app_with_book`'s own doc comment above for why that
    /// race matters.
    fn test_app_with_two_libraries() -> (tempfile::TempDir, tempfile::TempDir, std::sync::Arc<crate::library_broker::LibraryBroker>, axum::Router) {
        let src_dir = tempfile::tempdir().unwrap();
        let dest_dir = tempfile::tempdir().unwrap();
        {
            let cache = Cache::new(src_dir.path()).unwrap();
            add_test_book(src_dir.path(), &cache, "Source Book", "Jane Doe");
        }
        {
            // Seeds the dest library so it has a real metadata.db of
            // its own -- `LibraryBroker::new` only opens libraries
            // that already exist. Closed again before the broker
            // opens its own handle on the same path.
            Cache::new(dest_dir.path()).unwrap();
        }
        let broker = std::sync::Arc::new(crate::library_broker::LibraryBroker::new(&[src_dir.path().to_path_buf(), dest_dir.path().to_path_buf()]).unwrap());
        let default_cache = broker.get(None).expect("the broker's default library");
        let state = crate::AppState {
            libraries: Some(broker.clone()),
            cache: default_cache,
            opts: std::sync::Arc::new(crate::opts::ServerOptions::default()),
            auth: None,
            changes: crate::web_socket::new_change_broadcaster(),
            reader_profiles: std::sync::Arc::new(crate::reader_profiles::ProfileStore::new_in_memory().unwrap()),
            book_cache: std::sync::Arc::new(crate::books_cache::BookCache::open_temp()),
            jobs: std::sync::Arc::new(crate::jobs::JobsManager::new(4, std::time::Duration::from_secs(3600))),
            render_jobs: std::sync::Arc::new(crate::render_endpoints::RenderJobRegistry::new()),
            conversion_jobs: std::sync::Arc::new(crate::convert::ConversionJobRegistry::new()), news_jobs: std::sync::Arc::new(crate::news::NewsJobRegistry::new()), tweak_sessions: std::sync::Arc::new(crate::tweak::TweakSessionRegistry::new()), news_schedules: std::sync::Arc::new(crate::news_scheduler::NewsScheduleStore::new_in_memory().unwrap()), tts_voice: None, plugin_store: None, plugin_registry: std::sync::Arc::new(std::sync::Mutex::new(lexmechanic_customize::registry::PluginRegistry::new())),
        };
        let router = crate::test_router(state);
        (src_dir, dest_dir, broker, router)
    }

    #[tokio::test]
    async fn copy_to_library_copies_a_book_into_the_target_library() {
        let (src_dir, dest_dir, broker, router) = test_app_with_two_libraries();
        let src_name = src_dir.path().file_name().unwrap().to_str().unwrap();
        let dest_name = dest_dir.path().file_name().unwrap().to_str().unwrap();

        let (status, body) = post_json(&router, &format!("/cdb/copy-to-library/{dest_name}/{src_name}"), serde_json::json!({"book_ids": [1]})).await;
        assert_eq!(status, StatusCode::OK, "got: {body}");
        assert_eq!(body["1"]["ok"], true);
        assert!(body["1"]["payload"].as_i64().is_some(), "expected the new book's id, got: {body}");

        assert_eq!(broker.get(Some(dest_name)).unwrap().all_book_ids().unwrap().len(), 1, "the book should now exist in the destination library");
        assert_eq!(broker.get(Some(src_name)).unwrap().all_book_ids().unwrap().len(), 1, "a plain copy should leave the source library untouched");
    }

    #[tokio::test]
    async fn copy_to_library_with_move_removes_the_book_from_the_source() {
        let (src_dir, dest_dir, broker, router) = test_app_with_two_libraries();
        let src_name = src_dir.path().file_name().unwrap().to_str().unwrap();
        let dest_name = dest_dir.path().file_name().unwrap().to_str().unwrap();

        let (status, body) = post_json(&router, &format!("/cdb/copy-to-library/{dest_name}/{src_name}"), serde_json::json!({"book_ids": [1], "move": true})).await;
        assert_eq!(status, StatusCode::OK, "got: {body}");
        assert_eq!(body["1"]["ok"], true);

        assert!(broker.get(Some(src_name)).unwrap().all_book_ids().unwrap().is_empty(), "move should remove the book from the source library");
        assert_eq!(broker.get(Some(dest_name)).unwrap().all_book_ids().unwrap().len(), 1);
    }

    /// #965: a copy has to bring the *files*, not just a row.
    #[tokio::test]
    async fn copy_to_library_brings_the_format_file_and_cover_along() {
        let (src_dir, dest_dir, broker, router) = test_app_with_two_libraries();
        let src_name = src_dir.path().file_name().unwrap().to_str().unwrap();
        let dest_name = dest_dir.path().file_name().unwrap().to_str().unwrap();
        let src_cache = broker.get(Some(src_name)).unwrap();
        lexmechanic_db::covers::set_cover(&src_cache, 1, b"cover bytes").unwrap();

        let (status, body) = post_json(&router, &format!("/cdb/copy-to-library/{dest_name}/{src_name}"), serde_json::json!({"book_ids": [1]})).await;
        assert_eq!(status, StatusCode::OK, "got: {body}");
        let new_id = body["1"]["payload"].as_i64().unwrap() as i32;

        let dest_cache = broker.get(Some(dest_name)).unwrap();
        let formats = dest_cache.format_file_info(new_id).unwrap();
        assert_eq!(formats.len(), 1, "the destination book has no formats");
        assert_eq!(std::fs::read(&formats[0].path).unwrap(), b"fake epub bytes");
        assert!(dest_cache.has_cover(new_id).unwrap());
        assert_eq!(dest_cache.field_for(new_id, "authors").unwrap().as_deref(), Some("Jane Doe"));
        // The source book and its file are still there after a plain copy.
        assert!(src_dir.path().join("Source Book.epub").exists());
    }

    /// The copied book is filed as `Author/Title (id)`, not dropped in the
    /// library root.
    #[tokio::test]
    async fn copy_to_library_files_the_book_under_author_and_title() {
        let (src_dir, dest_dir, broker, router) = test_app_with_two_libraries();
        let src_name = src_dir.path().file_name().unwrap().to_str().unwrap();
        let dest_name = dest_dir.path().file_name().unwrap().to_str().unwrap();

        let (status, body) = post_json(&router, &format!("/cdb/copy-to-library/{dest_name}/{src_name}"), serde_json::json!({"book_ids": [1]})).await;
        assert_eq!(status, StatusCode::OK, "got: {body}");
        let new_id = body["1"]["payload"].as_i64().unwrap() as i32;
        let dest_cache = broker.get(Some(dest_name)).unwrap();
        let path = dest_cache.field_for(new_id, "path").unwrap().unwrap();
        assert_eq!(path, format!("Jane Doe/Source Book ({new_id})"));
        let file = dest_cache.format_file_info(new_id).unwrap().remove(0).path;
        assert_eq!(file.parent().unwrap(), dest_dir.path().join(&path));
        assert!(!dest_dir.path().join("Source Book.epub").exists(), "nothing is dropped in the library root");
    }

    /// `?job=true` answers with a job id, and the job reports progress and the
    /// per-book result.
    #[tokio::test]
    async fn copy_to_library_as_a_job_reports_progress_and_what_was_copied() {
        let (src_dir, dest_dir, broker, router) = test_app_with_two_libraries();
        let src_name = src_dir.path().file_name().unwrap().to_str().unwrap();
        let dest_name = dest_dir.path().file_name().unwrap().to_str().unwrap();
        let src_cache = broker.get(Some(src_name)).unwrap();
        add_test_book(src_dir.path(), &src_cache, "Second Book", "Jane Doe");

        let (status, started) = post_json(&router, &format!("/cdb/copy-to-library/{dest_name}/{src_name}?job=true"), serde_json::json!({"book_ids": [1, 2], "duplicate_action": "ignore"})).await;
        assert_eq!(status, StatusCode::ACCEPTED, "got: {started}");
        assert_eq!(started["kind"], "copy");
        let id = started["job_id"].as_u64().unwrap();
        let mut job = serde_json::Value::Null;
        for _ in 0..400 {
            job = get_json(&router, &format!("/library-jobs/{id}")).await.1;
            if job["state"] != "running" {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert_eq!(job["state"], "finished", "{job}");
        assert_eq!(job["report"]["copied"], 2, "{job}");
        assert_eq!(job["progress"]["total"], 2);
        assert_eq!(job["progress"]["added"], 2);
        assert_eq!(broker.get(Some(dest_name)).unwrap().all_book_ids().unwrap().len(), 2);

        // Again: both are duplicates now, counted as such.
        let (_, started) = post_json(&router, &format!("/cdb/copy-to-library/{dest_name}/{src_name}?job=true"), serde_json::json!({"book_ids": [1, 2], "duplicate_action": "ignore"})).await;
        let id = started["job_id"].as_u64().unwrap();
        for _ in 0..400 {
            job = get_json(&router, &format!("/library-jobs/{id}")).await.1;
            if job["state"] != "running" {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert_eq!(job["report"]["duplicates"], 2, "{job}");
        assert_eq!(job["progress"]["already_known"], 2);
        assert_eq!(broker.get(Some(dest_name)).unwrap().all_book_ids().unwrap().len(), 2);
    }

    /// The key the web client sends, and the one the server documents.
    #[tokio::test]
    async fn copy_to_library_accepts_move_books_and_moves() {
        let (src_dir, dest_dir, broker, router) = test_app_with_two_libraries();
        let src_name = src_dir.path().file_name().unwrap().to_str().unwrap();
        let dest_name = dest_dir.path().file_name().unwrap().to_str().unwrap();

        let (status, body) = post_json(&router, &format!("/cdb/copy-to-library/{dest_name}/{src_name}"), serde_json::json!({"book_ids": [1], "move_books": true})).await;
        assert_eq!(status, StatusCode::OK, "got: {body}");
        assert_eq!(body["1"]["ok"], true, "got: {body}");

        assert!(broker.get(Some(src_name)).unwrap().all_book_ids().unwrap().is_empty(), "move_books was ignored");
        let dest_cache = broker.get(Some(dest_name)).unwrap();
        let new_id = dest_cache.all_book_ids().unwrap()[0];
        let formats = dest_cache.format_file_info(new_id).unwrap();
        assert_eq!(std::fs::read(&formats[0].path).unwrap(), b"fake epub bytes", "the moved book must keep its file");
    }

    /// A copy that cannot complete must never cost the user the source.
    #[tokio::test]
    async fn a_move_whose_copy_fails_leaves_the_source_intact() {
        let (src_dir, dest_dir, broker, router) = test_app_with_two_libraries();
        let src_name = src_dir.path().file_name().unwrap().to_str().unwrap();
        let dest_name = dest_dir.path().file_name().unwrap().to_str().unwrap();
        // The recorded format file has gone missing from the source.
        let src_cache = broker.get(Some(src_name)).unwrap();
        let file = src_cache.format_file_info(1).unwrap().remove(0).path;
        std::fs::remove_file(&file).unwrap();

        let (status, body) = post_json(&router, &format!("/cdb/copy-to-library/{dest_name}/{src_name}"), serde_json::json!({"book_ids": [1], "move_books": true})).await;
        assert_eq!(status, StatusCode::OK, "got: {body}");
        assert_eq!(body["1"]["ok"], false, "got: {body}");

        assert_eq!(src_cache.all_book_ids().unwrap(), vec![1], "the source book was deleted by a failed move");
        assert!(broker.get(Some(dest_name)).unwrap().all_book_ids().unwrap().is_empty(), "a half-copied book was left behind");
    }

    /// The route used to hard-delete a book's whole folder.
    #[tokio::test]
    async fn delete_books_leaves_a_books_folder_mates_alone() {
        let (src_dir, _dest_dir, broker, router) = test_app_with_two_libraries();
        let src_name = src_dir.path().file_name().unwrap().to_str().unwrap();
        let src_cache = broker.get(Some(src_name)).unwrap();
        let folder = src_dir.path().join("Shared");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("a.epub"), b"a").unwrap();
        std::fs::write(folder.join("b.epub"), b"b").unwrap();
        std::fs::write(folder.join("notes.zzz"), b"mine").unwrap();
        let meta = lexmechanic_ebooks::metadata::MetaInformation::default();
        let a = src_cache.register_book_in_place("Shared/a.epub", &meta).unwrap();
        let b = src_cache.register_book_in_place("Shared/b.epub", &meta).unwrap();

        let (status, body) = post_json(&router, &format!("/cdb/delete-books/{a}/{src_name}"), serde_json::json!(null)).await;
        assert_eq!(status, StatusCode::OK, "got: {body}");

        assert!(!folder.join("a.epub").exists());
        assert!(folder.join("b.epub").exists(), "a sibling book was deleted");
        assert!(folder.join("notes.zzz").exists(), "a non-book file was deleted");
        assert!(src_cache.field_for(b, "title").unwrap().is_some());
    }

    #[tokio::test]
    async fn copy_to_library_with_ignore_skips_an_existing_duplicate() {
        let (src_dir, dest_dir, broker, router) = test_app_with_two_libraries();
        let src_name = src_dir.path().file_name().unwrap().to_str().unwrap();
        let dest_name = dest_dir.path().file_name().unwrap().to_str().unwrap();
        add_test_book(dest_dir.path(), &broker.get(Some(dest_name)).unwrap(), "Source Book", "Jane Doe");

        let (status, body) = post_json(&router, &format!("/cdb/copy-to-library/{dest_name}/{src_name}"), serde_json::json!({"book_ids": [1], "duplicate_action": "ignore"})).await;
        assert_eq!(status, StatusCode::OK, "got: {body}");
        assert_eq!(body["1"]["ok"], true);
        assert!(body["1"]["payload"].is_null(), "a detected duplicate should report a null payload, got: {body}");

        assert_eq!(broker.get(Some(dest_name)).unwrap().all_book_ids().unwrap().len(), 1, "the duplicate should not have been added");
    }

    #[tokio::test]
    async fn copy_to_library_404s_for_an_unknown_target_library() {
        let (src_dir, _dest_dir, _broker, router) = test_app_with_two_libraries();
        let src_name = src_dir.path().file_name().unwrap().to_str().unwrap();

        let (status, _) = post_json(&router, &format!("/cdb/copy-to-library/NoSuchLibrary/{src_name}"), serde_json::json!({"book_ids": [1]})).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    /// Regression: in single-library mode this route used to return
    /// 200 and copy every book back into the library it already lived
    /// in, whatever target name was given.
    ///
    /// `AppState::cache_for` deliberately ignores the library id when
    /// `libraries` is `None`, which is right for read routes but wrong
    /// for the one route whose purpose is to tell two libraries apart.
    /// The existing unknown-target test only covered the *two*-library
    /// app, where `cache_for` really does return `None`, so nothing
    /// caught this.
    ///
    /// `lexmechanic_srv`'s own `main.rs` hardcodes `libraries: None`, so
    /// single-library mode is what every real desktop-app user runs.
    #[tokio::test]
    async fn copy_to_library_refuses_a_bogus_target_in_single_library_mode() {
        let (_dir, router) = test_app(1);

        let (status, _) = post_json(&router, "/cdb/copy-to-library/a-library-that-does-not-exist", serde_json::json!({"book_ids": [1]})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "copying to a target that cannot be resolved must not succeed");
    }

    /// The damage the guard above prevents: the book count must be
    /// unchanged after the refused copy.
    #[tokio::test]
    async fn a_refused_copy_does_not_duplicate_the_book() {
        let (_dir, router) = test_app(1);

        let (_, before) = get_json(&router, "/ajax/search?num=50").await;
        let (_, _) = post_json(&router, "/cdb/copy-to-library/nowhere", serde_json::json!({"book_ids": [1]})).await;
        let (_, after) = get_json(&router, "/ajax/search?num=50").await;

        assert_eq!(before["book_ids"], after["book_ids"], "a refused copy must leave the library untouched");
    }

    #[tokio::test]
    async fn copy_to_library_rejects_automerge_duplicate_action() {
        let (src_dir, dest_dir, _broker, router) = test_app_with_two_libraries();
        let src_name = src_dir.path().file_name().unwrap().to_str().unwrap();
        let dest_name = dest_dir.path().file_name().unwrap().to_str().unwrap();

        let (status, _) = post_json(&router, &format!("/cdb/copy-to-library/{dest_name}/{src_name}"), serde_json::json!({"book_ids": [1], "duplicate_action": "add_formats_to_existing"})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn cmd_search_returns_matching_book_ids() {
        let (_dir, router) = test_app_with_book("The Great Book", "Jane Doe");
        let (_, books) = get_json(&router, "/ajax/books").await;
        let book_id = books.as_object().unwrap().keys().next().unwrap().parse::<i64>().unwrap();

        let (status, body) = post_json(&router, "/cdb/cmd/search/0", serde_json::json!(["great"])).await;
        assert_eq!(status, StatusCode::OK, "got: {body}");
        assert_eq!(body["result"], serde_json::json!([book_id]));
    }

    #[tokio::test]
    async fn cmd_show_metadata_returns_the_books_json() {
        let (_dir, router) = test_app_with_book("The Great Book", "Jane Doe");
        let (_, books) = get_json(&router, "/ajax/books").await;
        let book_id = books.as_object().unwrap().keys().next().unwrap().parse::<i64>().unwrap();

        let (status, body) = post_json(&router, "/cdb/cmd/show_metadata/0", serde_json::json!([book_id])).await;
        assert_eq!(status, StatusCode::OK, "got: {body}");
        assert_eq!(body["result"]["title"], "The Great Book");
    }

    #[tokio::test]
    async fn cmd_show_metadata_returns_null_for_an_unknown_book() {
        let (_dir, router) = test_app_with_book("The Great Book", "Jane Doe");

        let (status, body) = post_json(&router, "/cdb/cmd/show_metadata/0", serde_json::json!([999999])).await;
        assert_eq!(status, StatusCode::OK, "got: {body}");
        assert!(body["result"].is_null());
    }

    #[tokio::test]
    async fn cmd_remove_deletes_the_book() {
        let (_dir, router) = test_app_with_book("The Great Book", "Jane Doe");
        let (_, books) = get_json(&router, "/ajax/books").await;
        let book_id = books.as_object().unwrap().keys().next().unwrap().parse::<i64>().unwrap();

        let (status, body) = post_json(&router, "/cdb/cmd/remove/0", serde_json::json!([[book_id], false])).await;
        assert_eq!(status, StatusCode::OK, "got: {body}");
        assert!(body.get("err").is_none(), "got: {body}");

        let (_, books_after) = get_json(&router, "/ajax/books").await;
        assert!(books_after.as_object().unwrap().is_empty());
    }

    #[tokio::test]
    async fn cmd_remove_with_no_ids_reports_an_error_not_an_http_failure() {
        let (_dir, router) = test_app_with_book("The Great Book", "Jane Doe");

        let (status, body) = post_json(&router, "/cdb/cmd/remove/0", serde_json::json!([[], false])).await;
        assert_eq!(status, StatusCode::OK, "errors are reported in the body, not the HTTP status -- got: {body}");
        assert!(body["err"].as_str().is_some(), "got: {body}");
    }

    #[tokio::test]
    async fn cmd_404s_for_an_unknown_command() {
        let (_dir, router) = test_app_with_book("The Great Book", "Jane Doe");

        let (status, _) = post_json(&router, "/cdb/cmd/no_such_command/0", serde_json::json!([])).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn cmd_404s_for_a_version_mismatch() {
        let (_dir, router) = test_app_with_book("The Great Book", "Jane Doe");

        let (status, _) = post_json(&router, "/cdb/cmd/search/99", serde_json::json!(["query"])).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    /// A real EPUB, so `set_metadata` has something it can actually write
    /// into -- `add_test_book`'s "fake epub bytes" is not a zip.
    fn add_real_epub(dir: &std::path::Path, cache: &Cache, title: &str) -> i32 {
        use std::io::Write;
        let source = dir.join(format!("{title}.epub"));
        {
            let file = std::fs::File::create(&source).unwrap();
            let mut zip = zip::ZipWriter::new(file);
            zip.start_file("mimetype", zip::write::FileOptions::default().compression_method(zip::CompressionMethod::Stored)).unwrap();
            zip.write_all(b"application/epub+zip").unwrap();
            let deflated = zip::write::FileOptions::default();
            zip.start_file("META-INF/container.xml", deflated).unwrap();
            zip.write_all(br#"<?xml version="1.0"?><container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles><rootfile full-path="content.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"#).unwrap();
            zip.start_file("content.opf", deflated).unwrap();
            zip.write_all(format!(r#"<?xml version="1.0"?><package xmlns="http://www.idpf.org/2007/opf" version="2.0" unique-identifier="uid"><metadata xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:title>{title}</dc:title><dc:identifier id="uid">urn:uuid:{title}</dc:identifier></metadata><manifest><item id="c1" href="c1.html" media-type="application/xhtml+xml"/></manifest><spine><itemref idref="c1"/></spine></package>"#).as_bytes()).unwrap();
            zip.start_file("c1.html", deflated).unwrap();
            zip.write_all(br#"<html xmlns="http://www.w3.org/1999/xhtml"><body><p>Text.</p></body></html>"#).unwrap();
            zip.finish().unwrap();
        }
        let mut meta = lexmechanic_ebooks::metadata::MetaInformation::default();
        meta.title = title.to_string();
        cache.add_book(&source, &meta).unwrap()
    }

    fn title_in_file(path: &std::path::Path) -> String {
        use std::io::Read;
        let mut archive = zip::ZipArchive::new(std::fs::File::open(path).unwrap()).unwrap();
        let mut opf = String::new();
        archive.by_name("content.opf").unwrap().read_to_string(&mut opf).unwrap();
        opf.split("<dc:title>").nth(1).and_then(|r| r.split("</dc:title>").next()).unwrap_or_default().to_string()
    }

    /// #958: the route exists so a correction made in the library reaches
    /// the file a reader app opens.
    #[tokio::test]
    async fn embed_metadata_writes_the_librarys_title_into_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let cache = std::sync::Arc::new(Cache::new(dir.path()).unwrap());
        let book_id = add_real_epub(dir.path(), &cache, "Stale");
        cache.set_field(book_id, "title", "Corrected Title").unwrap();
        let router = crate::test_router(test_state(cache.clone()));

        let (status, body) = post_json(&router, &format!("/cdb/embed-metadata/{book_id}/-"), serde_json::json!({})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["books"][book_id.to_string()]["formats"]["EPUB"]["status"], "embedded", "{body}");

        let (_, name) = cache.format_file_names(book_id).unwrap().into_iter().next().unwrap();
        let path = cache.book_dir(book_id).unwrap().unwrap().join(format!("{name}.epub"));
        assert_eq!(title_in_file(&path), "Corrected Title", "the file still has its old title");
    }

    /// A format with no writer is named, with a reason. Returning a bare
    /// success would tell the user their LIT file was updated when nothing
    /// touched it.
    #[tokio::test]
    async fn embed_metadata_names_a_format_it_cannot_write() {
        let dir = tempfile::tempdir().unwrap();
        let cache = std::sync::Arc::new(Cache::new(dir.path()).unwrap());
        let book_id = add_real_epub(dir.path(), &cache, "Stale");
        let lit = dir.path().join("extra.lit");
        std::fs::write(&lit, b"not really a lit file").unwrap();
        cache.add_format(book_id, &lit, "lit", true).unwrap();
        let router = crate::test_router(test_state(cache.clone()));

        let (status, body) = post_json(&router, &format!("/cdb/embed-metadata/{book_id}/-"), serde_json::json!({})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["books"][book_id.to_string()]["formats"]["LIT"]["status"], "no_writer", "{body}");
        assert!(body["books"][book_id.to_string()]["formats"]["LIT"]["detail"].as_str().unwrap().contains("LIT"), "{body}");
        // The writable one still got written.
        assert_eq!(body["books"][book_id.to_string()]["formats"]["EPUB"]["status"], "embedded", "{body}");
    }

    /// One unusable book must not abandon the rest of a selection.
    #[tokio::test]
    async fn embed_metadata_keeps_going_past_a_book_it_cannot_handle() {
        let dir = tempfile::tempdir().unwrap();
        let cache = std::sync::Arc::new(Cache::new(dir.path()).unwrap());
        let good = add_real_epub(dir.path(), &cache, "Good");
        let router = crate::test_router(test_state(cache.clone()));

        let (status, body) = post_json(&router, &format!("/cdb/embed-metadata/{good},9999/-"), serde_json::json!({})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["books"][good.to_string()]["formats"]["EPUB"]["status"], "embedded", "{body}");
        assert!(body["books"]["9999"]["error"].is_string(), "the missing book should be reported, not silently dropped: {body}");
    }

    #[tokio::test]
    async fn embed_metadata_rejects_an_unparseable_book_id() {
        let (_dir, router) = test_app(1);
        let (status, _) = post_json(&router, "/cdb/embed-metadata/notanumber/-", serde_json::json!({})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    /// The no-library form, kept for parity with every other route pair
    /// in this file.
    #[tokio::test]
    async fn embed_metadata_works_without_a_library_segment() {
        let dir = tempfile::tempdir().unwrap();
        let cache = std::sync::Arc::new(Cache::new(dir.path()).unwrap());
        let book_id = add_real_epub(dir.path(), &cache, "Stale");
        let router = crate::test_router(test_state(cache.clone()));

        let (status, body) = post_json(&router, &format!("/cdb/embed-metadata/{book_id}"), serde_json::json!({})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["books"][book_id.to_string()]["formats"]["EPUB"]["status"], "embedded", "{body}");
    }

    /// The compatibility trap this change had to avoid: every
    /// `{library_id}` URL the web UI builds fills that segment with `-`
    /// (see `web/src/library/api.ts`). The broker knows no library called
    /// `-`, so without normalising it in `cache_for`, every one of those
    /// calls would have started 404ing the day a second library was
    /// configured -- which is the day this change makes possible.
    #[tokio::test]
    async fn a_dash_library_id_still_means_the_default_library() {
        let (src_dir, _dest_dir, broker, router) = test_app_with_two_libraries();
        let src_name = src_dir.path().file_name().unwrap().to_str().unwrap();
        assert!(broker.get(Some("-")).is_none(), "the broker itself knows no library called `-`; that is why cache_for normalises it");

        // `delete-books` is a route the UI really calls with `-`.
        let (status, _) = post_json(&router, "/cdb/delete-books/1/-", serde_json::json!({})).await;
        assert_eq!(status, StatusCode::OK, "a `-` library id must resolve to the default library");

        assert!(broker.get(Some(src_name)).unwrap().all_book_ids().unwrap().is_empty(), "the delete should have hit the default library");
    }
}

