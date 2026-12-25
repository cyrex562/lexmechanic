//! Port of `old_src/src/calibre/srv/` (issue #60) -- calibre's Content
//! Server: a full HTTP/WebSocket server for browsing, reading, and
//! downloading a calibre library over the network (OPDS feeds for
//! e-readers, a browser-based book viewer, a REST API, user
//! management, and more).
//!
//! # This is a large, multi-increment port
//!
//! 36 files, ~12,300 lines. This crate is **not** a complete port of
//! `calibre.srv` -- it's the first of several planned increments. See
//! each module's own doc for exactly what it covers and what's
//! deliberately deferred; the GitHub issue tracks per-file status.
//!
//! # Architecture: `axum`/`tokio`, not a hand-rolled event loop
//!
//! Upstream implements its own async HTTP/1.1 server from scratch --
//! `loop.py` (an epoll/select event loop), `http_request.py`/
//! `http_response.py` (hand-written HTTP parsing/serialization),
//! `pool.py` (a worker-thread pool for handlers), and `web_socket.py`
//! (a hand-rolled WebSocket implementation) -- because calibre predates
//! mature async I/O in Python. `docs/AGENT_PORTING_GUIDE.md` already
//! names `tokio` as this workspace's async-I/O crate; `axum` (built on
//! `tokio`+`hyper`) is the natural routing/handler layer on top of it,
//! and both are dramatically more mature, better-tested, and better-
//! performing than a line-for-line port of calibre's own hand-rolled
//! networking code would be. **None of `loop.py`/`http_request.py`/
//! `http_response.py`/`pool.py`/`routes.py`/`web_socket.py` are ported
//! file-by-file** -- `axum::Router` replaces `routes.py`'s own URL-pattern
//! dispatch (which upstream's own `@endpoint('/opds/category/{category}/{which}')`
//! decorator syntax maps onto almost directly -- axum path params use
//! `:category`/`:which` instead of `{category}`/`{which}`), and
//! `axum`/`hyper`/`tokio` together replace the rest. Every other file's
//! actual *behavior* (auth logic, feed generation, book serving, etc.)
//! is what gets ported.
//!
//! # What's in this increment
//!
//! - [`opts`]: server configuration (`opts.py`, full port).
//! - [`errors`]: HTTP error types (`errors.py`, full port, as an
//!   `axum::IntoResponse` enum instead of an exception hierarchy).
//! - [`utils`]: pagination and HTTP date formatting (the still-relevant
//!   pure-logic slice of `utils.py` -- see that module's own doc for
//!   what's socket/logging plumbing this doesn't need).
//! - [`opds`]: the OPDS catalog (`opds.py`), scoped to the root feed,
//!   built-in title/newest acquisition feeds, category/categorygroup
//!   browsing (tags/authors/series/publisher/languages), and full
//!   query-language search -- see that module's doc for what's
//!   deferred (multi-library).
//! - [`content`]: book/cover/format downloads (the `/get` endpoint from
//!   `content.py`), scoped to what OPDS acquisition links need -- see
//!   that module's doc for what's deferred (etag/conditional-GET
//!   caching, thumbnail resizing, plugboard metadata transforms).
//!
//! - [`users`]: the user credential store (`users.py`'s `UserManager`,
//!   CRUD + password check only -- see that module's doc for what's
//!   deferred).
//! - [`session_auth`], [`trust`], [`route_access`]: browser login (`/login`,
//!   `/logout`, a session cookie), trusted hosts/proxies for remote access, and
//!   the read-only-user route classification (T37).
//! - [`auth`]: HTTP Basic authentication (`auth.py`, restricted to
//!   Basic -- Digest is deferred, see that module's doc), applied as a
//!   blanket `axum` middleware layer over every route in [`router`]
//!   when [`opts::ServerOptions::auth`] is set.
//! - [`users_api`]: `POST /users/change-pw` (`users_api.py`), letting an
//!   authenticated user change their own password.
//! - [`ajax`]: the read-only JSON REST API (`ajax.py`) -- book
//!   metadata, category browsing, and search as JSON instead of Atom
//!   -- see that module's doc for what's narrowed relative to
//!   upstream's full `field_metadata`-driven version.
//! - [`cdb`]: a subset of the write/mutation JSON API (`cdb.py`) --
//!   add-book, delete-books, set-cover, set-fields (metadata/cover/
//!   format edits), copy-to-library (issue #425, real two-library
//!   copy/move built on #423's multi-library support), the generic
//!   `calibredb`-CLI-over-HTTP dispatcher (issue #426, narrowed to a
//!   representative subset of commands) -- see that module's own doc
//!   for what's narrowed in each.
//! - [`books`]: cross-device reading-position sync
//!   (`book-get/set-last-read-position`) and annotation sync
//!   (`book-get/update-annotations`, issue #485, backed by
//!   `lexmechanic_db::annotations`'s real storage/merge algorithm) -- the
//!   rest of `books.py` is `render_book.py`'s in-browser EPUB
//!   rendering pipeline (issue #427), not ported here.
//! - [`books_cache`]: the disk-cache layer for that rendering
//!   pipeline's output (issue #482, part of #427) -- content-hash
//!   keying, staging/final directory lifecycle, a reaping sweep. Real
//!   and tested ahead of the pipeline itself (#481) and the HTTP
//!   endpoints that will serve from it (#483), same pattern as
//!   [`library_broker`]/[`jobs`] -- not yet wired into either.
//!
//! - [`web_socket`]: real-time push notifications over `GET
//!   /web-socket` (`web_socket.py`, transport subsumed by `axum`'s
//!   native WebSocket support) -- see that module's own doc for why
//!   this is wired up differently than upstream's own incomplete
//!   implementation.
//! - [`fts`]: full-text search over indexed book content (`fts.py`),
//!   backed by `lexmechanic_db`'s already-ported FTS5 engine -- see that
//!   module's own doc.
//! - [`notes`]: the "Notes" feature -- free-form HTML notes on a
//!   category item, with embedded image resources (a subset of
//!   `content.py`), backed by `lexmechanic_db`'s already-ported notes
//!   engine -- see that module's own doc.
//! - [`data_files`]: arbitrary files attached to a book outside its
//!   standard formats (another subset of `content.py`, issue #418),
//!   backed by `lexmechanic_db::extra_files` -- see that module's own doc.
//! - [`reader_profiles`]: named per-user in-browser-reader settings
//!   (another subset of `content.py`, issue #419) -- see that
//!   module's own doc.
//! - [`bonjour`]: mDNS/Bonjour advertisement of the running OPDS
//!   catalog (`bonjour.py`, issue #420), started from `main.rs` when
//!   `ServerOptions::use_bonjour` is set -- see that module's own doc.
//!
//! `manage_users_cli.py` is partially covered by this crate's own
//! `main.rs` binary's `users add|remove|passwd|list|readonly`
//! subcommand ([`users_cli`], around `users::UserManager`), not this
//! library crate itself -- see `main.rs`'s own doc for exactly what's
//! covered and what isn't (`change_set_password`, `libraries`).
//!
//! - [`jobs`]: background job management (`jobs.py`, issue #428) --
//!   real bounded-concurrency task tracking with status polling and
//!   best-effort abort, built on real `tokio` tasks rather than
//!   upstream's forked-subprocess model -- see that module's own doc
//!   for the disclosed consequence of that substitution. Not yet
//!   wired into [`AppState`]/any route: neither of its two real
//!   upstream consumers (`books.py`'s render-book job, `convert.py`'s
//!   server-side conversion) is ported yet, and upstream itself never
//!   exposed `jobs.py`'s own test helpers (`sleep_test`/`error_test`)
//!   over HTTP either -- inventing a synthetic endpoint here would be
//!   API surface upstream never had, not a real port.
//!
//! - [`library_broker`]: a pool of opened libraries keyed by
//!   `library_id` (`library_broker.py`'s base `LibraryBroker` class,
//!   issue #423, first slice), wired into [`AppState::libraries`] +
//!   [`AppState::cache_for`] and threaded through [`content::get`] and
//!   [`cdb::copy_to_library`] (issue #425) as real end-to-end
//!   demonstrations -- every other handler still reads
//!   [`AppState::cache`] directly and ignores its own `library_id`
//!   path segment (`AppState::libraries` defaults to `None`, so every
//!   pre-#423 single-library test and call site is unaffected).
//!   Migrating the rest of the handlers to real `library_id` routing,
//!   and exposing `library_map` for real (`ajax::library_info`'s
//!   hardcoded single entry, OPDS per-library nav entries) are
//!   separate follow-ups -- see that module's own doc.
//!
//! - [`render_endpoints`]: `book_manifest`/`book_file` (`books.py`'s
//!   in-browser-reader HTTP surface, issue #483) -- ties
//!   [`lexmechanic_ebooks::render_book`] (#481) and [`books_cache`] (#482)
//!   together via [`jobs::JobsManager`] (#428). See that module's own
//!   doc for the disclosed simplifications.
//!
//! - [`convert`]: `convert.py` (server-side ebook format conversion,
//!   issue #429) -- `POST /conversion/start`/`GET /conversion/status`/
//!   `GET /conversion/book-data`, backed by
//!   [`lexmechanic_ebooks::conversion::plumber::Plumber`] (the real
//!   format-dispatch table issue #476 found and reconciled
//!   `lexmechanic_conversion`'s own binary onto) via [`jobs::JobsManager`]
//!   (#428). See that module's own doc for the disclosed
//!   simplifications (no live conversion options or progress
//!   percentage yet).
//!
//! **Deferred to future increments** (not started):
//! `auto_reload.py` (dev-mode auto-restart), `legacy.py` (the old
//! pre-content-server API), `standalone.py`/`embedded.py`
//! (process-management entry points -- this increment has its own
//! minimal `main.rs` instead).

pub mod ajax;
pub mod auth;
pub mod bonjour;
pub mod books;
pub mod books_cache;
pub mod browse_fs;
pub mod catalog;
pub mod cdb;
pub mod check_library;
pub mod content;
pub mod convert;
pub mod custom_columns;
pub mod data_files;
pub mod duplicates;
pub mod duplicates_compare;
pub mod duplicates_review;
pub mod editor_tools;
pub mod errors;
pub mod fts;
pub mod guard;
pub mod jobs;
pub mod legacy;
pub mod library_broker;
pub mod library_export;
pub mod lists;
pub mod annotations_browse;
pub mod mapper;
pub mod mathjax;
pub mod merge_books;
pub mod metadata_search;
pub mod net_guard;
pub mod news;
pub mod news_scheduler;
pub mod notes;
pub mod opds;
pub mod plugins;
pub mod polish;
pub mod opml;
pub mod opts;
pub mod reader_profiles;
pub mod rename;
pub mod change_log_status;
pub mod orphans;
pub mod rename_files;
pub mod scan_library;
pub mod library_jobs;
pub mod library_trash;
pub mod absorb_library;
pub mod library_mirror;
pub mod organize_library;
pub mod library_folders;
pub mod retitle_library;
pub mod review_queue;
pub mod import_folder;
pub mod render_endpoints;
pub mod save_to_disk;
pub mod share;
pub mod template_tester;
pub mod tts;
pub mod tweak;
pub mod users;
pub mod content_headers;
pub mod route_access;
pub mod session_auth;
pub mod trust;
pub mod users_api;
pub mod users_cli;
pub mod upload;
pub mod utils;
pub mod web_socket;

use std::sync::Arc;

use lexmechanic_db::cache::Cache;

/// Shared application state every handler receives via `axum::extract::State`.
#[derive(Clone)]
pub struct AppState {
    pub cache: Arc<Cache>,
    pub opts: Arc<opts::ServerOptions>,
    /// `None` means authentication is disabled -- every request is
    /// allowed through, matching upstream's own unauthenticated default
    /// (`opts.auth == False`).
    pub auth: Option<Arc<auth::AuthGate>>,
    /// Broadcasts [`web_socket::ChangeEvent`]s to every connected
    /// `/web-socket` client -- see that module's doc.
    pub changes: web_socket::ChangeBroadcaster,
    /// Per-user in-browser-reader settings -- see
    /// [`reader_profiles::ProfileStore`]'s own doc.
    pub reader_profiles: Arc<reader_profiles::ProfileStore>,
    /// The full pool of opened libraries (issue #423, first slice) --
    /// `None` means single-library mode: every handler falls back to
    /// [`AppState::cache`] regardless of any `library_id` it was
    /// given, exactly matching this crate's pre-#423 behavior. `Some`
    /// libraries are addressed by id via [`AppState::cache_for`];
    /// `cache` itself still names the default library either way, so
    /// existing single-library call sites that never call
    /// `cache_for` keep working unchanged.
    pub libraries: Option<Arc<library_broker::LibraryBroker>>,
    /// Disk cache for rendered in-browser-reader output (issue #482).
    pub book_cache: Arc<books_cache::BookCache>,
    /// Background render/conversion job queue (issue #428).
    pub jobs: Arc<jobs::JobsManager>,
    /// `queued_jobs`/`failed_jobs` for the render pipeline -- see
    /// [`render_endpoints`]'s own doc.
    pub render_jobs: Arc<render_endpoints::RenderJobRegistry>,
    /// `conversion_jobs` for server-side format conversion -- see
    /// [`convert`]'s own doc.
    pub conversion_jobs: Arc<convert::ConversionJobRegistry>,
    /// `news_jobs` for real news/recipe fetch-and-add-to-library jobs
    /// -- see [`news`]'s own doc.
    pub news_jobs: Arc<news::NewsJobRegistry>,
    /// Open book-editing sessions for the `/tweak/*` routes -- see
    /// [`tweak`]'s own doc.
    pub tweak_sessions: Arc<tweak::TweakSessionRegistry>,
    /// Persisted recurring news-feed schedules -- see
    /// [`news_scheduler`]'s own doc.
    pub news_schedules: Arc<news_scheduler::NewsScheduleStore>,
    /// The single server-wide TTS voice, if `--tts-voice` was passed
    /// at startup -- see [`tts`]'s own doc.
    pub tts_voice: Option<Arc<tts::TtsVoiceConfig>>,
    /// Installed third-party WASM plugins (issue #800). `None` when no
    /// plugin directory was configured, which is the default -- a
    /// server without one behaves exactly as it did before plugins
    /// existed.
    pub plugin_store: Option<Arc<lexmechanic_plugins_wasm::PluginStore>>,
    /// In-process registry backing the plugin management UI's
    /// enable/disable (issue #801). Deliberately not persisted -- see
    /// [`crate::plugins`]'s own doc.
    pub plugin_registry: Arc<std::sync::Mutex<lexmechanic_customize::registry::PluginRegistry>>,
}

impl AppState {
    /// The library for `library_id`, or the default library
    /// ([`AppState::cache`]) when `library_id` is `None`/empty, or
    /// [`AppState::libraries`] is `None` (single-library mode).
    /// `None` only when `library_id` names a library that isn't in
    /// [`AppState::libraries`].
    pub fn cache_for(&self, library_id: Option<&str>) -> Option<Arc<Cache>> {
        match &self.libraries {
            None => Some(self.cache.clone()),
            // `-` means "no particular library" in this port's own URLs:
            // every route that takes a `{library_id}` segment needs
            // *something* in it, and the web UI fills it with `-` (see
            // `web/src/library/api.ts`, e.g.
            // `/cdb/add-book/{job}/{dup}/{name}/-`).
            //
            // It never mattered while `libraries` was always `None`,
            // because this function ignored the id entirely. The moment a
            // broker exists it matters a great deal: the broker knows no
            // library called `-`, so every one of those calls would have
            // started 404ing the day a second library was configured.
            // Normalised here rather than in the broker, which is a
            // faithful port of upstream's own `get` and has no such
            // placeholder.
            //
            // `default` is the other spelling: the job routes (`/scan-library/
            // default`, `/hash-backfill/default`, ...) have always been called
            // with it, and a broker keys libraries by folder name, so with
            // any broker at all (the desktop app serves every recent library)
            // those answered 404. A library really named `default` still wins.
            Some(broker) => broker.get(library_id.filter(|id| *id != "-")).or_else(|| (library_id == Some("default")).then(|| broker.get(None)).flatten()),
        }
    }
}

/// `Cache-Control` for what the static-file service answers. Build output under
/// `assets/` has a hash in its name, so a given URL never changes: keep it for a
/// year. Everything else (`index.html`, which names those files, and the
/// unhashed ones) must be asked about each time; `ServeDir`'s validators make
/// that a cheap `304`.
async fn static_cache_headers(request: axum::extract::Request, next: axum::middleware::Next) -> axum::response::Response {
    let under_assets = request.uri().path().starts_with("/assets/");
    let mut response = next.run(request).await;
    // A missing asset falls back to `index.html` (the SPA fallback): that must not be kept.
    let is_html = response.headers().get(axum::http::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).is_some_and(|v| v.starts_with("text/html"));
    let hashed = under_assets && !is_html;
    let ok = response.status().is_success() || response.status() == axum::http::StatusCode::NOT_MODIFIED;
    if ok && !response.headers().contains_key(axum::http::header::CACHE_CONTROL) {
        let value = if hashed { "public, max-age=31536000, immutable" } else { "no-cache" };
        response.headers_mut().insert(axum::http::header::CACHE_CONTROL, axum::http::HeaderValue::from_static(value));
    }
    response
}

/// Builds the `axum::Router` for this increment's endpoints. When
/// `state.auth` is set, every route requires a login session or HTTP Basic
/// credentials (see `auth::require_auth`), except `/login`, `/logout` and
/// `/mathjax` -- upstream exempts some others, e.g. `/static`, via each
/// `@endpoint`'s own `auth_required=False`; nothing here needs that yet.
pub fn router(state: AppState) -> axum::Router {
    use axum::extract::DefaultBodyLimit;
    use axum::middleware;
    use axum::routing::{get, post};

    let api = axum::Router::new()
        .route("/opds", get(opds::root))
        .route("/opds/navcatalog/{which}", get(opds::navcatalog))
        .route("/opds/category/{category}/{which}", get(opds::category))
        .route("/opds/categorygroup/{category}/{which}", get(opds::categorygroup))
        .route("/opds/search/{query}", get(opds::search))
        .route("/get/{what}/{book_id}/{library_id}", get(content::get))
        .route("/get/{what}/{book_id}", get(content::get_no_library))
        .route("/users/change-pw", post(users_api::change_pw))
        .route("/ajax/book/{book_id}", get(ajax::book))
        .route("/ajax/books", get(ajax::books))
        .route("/ajax/categories", get(ajax::categories_list))
        .route("/ajax/category/{name}", get(ajax::category))
        .route("/ajax/books_in/{category}/{item_id}", get(ajax::books_in))
        .route("/ajax/search", get(ajax::search))
        .route("/ajax/library-info", get(ajax::library_info))
        .route("/ajax/field-metadata", get(ajax::field_metadata))
        .route("/ajax/virtual-libraries", get(ajax::virtual_libraries))
        .route("/ajax/saved-searches", get(lists::saved_searches))
        .route("/ajax/session-data", get(ajax::get_session_data).post(ajax::set_session_data))
        .route("/vl/set/{name}", post(lists::set_virtual_library))
        .route("/vl/delete/{name}", post(lists::delete_virtual_library))
        .route("/saved-search/set/{name}", post(lists::set_saved_search))
        .route("/saved-search/delete/{name}", post(lists::delete_saved_search))
        .route("/saved-search/rename/{old_name}/{new_name}", post(lists::rename_saved_search))
        .route("/catalog/generate", get(catalog::generate))
        .route("/news/fetch", post(news::fetch_news))
        .route("/opml/import", post(opml::import))
        .route("/rename-category-item/{category}/{item_name}/{library_id}", post(rename::rename))
        .route("/news/status/{job_id}", get(news::news_status).post(news::news_status))
        .route("/news/schedules/add", post(news_scheduler::add_schedule))
        .route("/news/schedules/list", get(news_scheduler::list_schedules))
        .route("/news/schedules/remove/{id}", post(news_scheduler::remove_schedule))
        .route("/news/schedules/run-now/{id}", post(news_scheduler::run_schedule_now))
        .route("/tts/synthesize", post(tts::synthesize))
        .route("/annotations/all", get(annotations_browse::all))
        .route("/polish", post(polish::polish))
        .route("/polish/{library_id}", post(polish::polish_for_library))
        .route("/mapper/preview", post(mapper::preview))
        .route("/mapper/preview/{library_id}", post(mapper::preview_for_library))
        .route("/mapper/apply", post(mapper::apply))
        .route("/mapper/apply/{library_id}", post(mapper::apply_for_library))
        .route("/metadata/search", post(metadata_search::search))
        .route("/plugins/list", get(plugins::list))
        .route("/plugins/inspect", post(plugins::inspect))
        .route("/plugins/catalog", get(plugins::catalog))
        .route("/plugins/install-from-catalog/{name}", post(plugins::install_from_catalog))
        .route("/plugins/install", post(plugins::install))
        .route("/plugins/remove/{name}", post(plugins::remove))
        .route("/plugins/set-enabled/{name}", post(plugins::set_enabled))
        .route("/metadata/cover-proxy", get(metadata_search::cover_proxy))
        .route("/fs/roots", get(browse_fs::roots))
        .route("/fs/list", get(browse_fs::list))
        .route("/library/export/{library_id}", get(library_export::export))
        .route("/email-account", get(share::get_email_account).post(share::save_email_account))
        .route("/share/email", post(share::share_email))
        .route("/check-library/{library_id}", post(check_library::check))
        .route("/scan-library/{library_id}", post(scan_library::scan))
        .route("/enrich-library/{library_id}", post(library_jobs::enrich))
        .route("/hash-backfill/{library_id}", post(library_jobs::hash_backfill))
        .route("/pdf-fingerprint/{library_id}", post(library_jobs::pdf_fingerprint))
        .route("/prepare-library/{library_id}", post(library_jobs::prepare).get(library_jobs::prepare_status))
        .route("/library-untracked/{library_id}", get(scan_library::untracked))
        .route("/import-folder/{library_id}", post(import_folder::import))
        .route("/absorbable-libraries/{library_id}", get(absorb_library::list))
        .route("/absorb-library/{library_id}", post(absorb_library::absorb))
        .route("/unabsorb-library/{library_id}", post(absorb_library::unabsorb))
        .route("/organize-library/{library_id}", post(organize_library::organize))
        .route("/move-books/{library_id}", post(organize_library::move_books))
        .route("/unorganize-library/{library_id}", post(organize_library::unorganize))
        .route("/organize-runs/{library_id}", get(organize_library::runs))
        .route("/library-folders/{library_id}", get(library_folders::list).post(library_folders::create))
        .route("/library-folders/delete/{library_id}", post(library_folders::delete))
        .route("/rename-folder/{library_id}", post(library_folders::rename))
        .route("/naming/{library_id}", get(library_folders::naming_get).put(library_folders::naming_put))
        .route("/naming-preview/{library_id}", post(library_folders::naming_preview))
        .route("/mirror-library/{library_id}", post(library_mirror::mirror_library))
        .route("/mirror-targets/{library_id}", get(library_mirror::targets))
        .route("/mirror-targets/remove/{library_id}", post(library_mirror::forget_target))
        .route("/retitle-library/{library_id}", post(retitle_library::retitle))
        .route("/unretitle-library/{library_id}", post(retitle_library::unretitle))
        .route("/retitle-runs/{library_id}", get(retitle_library::runs))
        .route("/find-isbns/{library_id}", post(review_queue::find_isbns))
        .route("/match-metadata/{library_id}", post(review_queue::match_metadata))
        .route("/proposals/{library_id}", get(review_queue::list))
        .route("/proposals/accept/{library_id}", post(review_queue::accept))
        .route("/proposals/reject/{library_id}", post(review_queue::reject))
        .route("/proposals/undo/{library_id}", post(review_queue::undo))
        .route("/trash/{library_id}", get(library_trash::list))
        .route("/trash/restore/{library_id}", post(library_trash::restore))
        .route("/trash/delete/{library_id}", post(library_trash::delete))
        .route("/trash/empty/{library_id}", post(library_trash::empty))
        .route("/trash/expire/{library_id}", post(library_trash::expire))
        .route("/library-jobs", get(library_jobs::list))
        .route("/library-jobs/{job_id}", get(library_jobs::status))
        .route("/library-jobs/{job_id}/cancel", post(library_jobs::cancel))
        .route("/change-log/status/{library_id}", get(change_log_status::status))
        .route("/change-log/repair/{library_id}", post(change_log_status::repair))
        .route("/orphans/{library_id}", get(orphans::list))
        .route("/orphans/relocate/{book_id}/{format}/{library_id}", post(orphans::relocate))
        .route("/orphans/locate/{book_id}/{format}/{library_id}", post(orphans::locate))
        .route("/orphans/upload/{book_id}/{format}/{library_id}/{filename}", post(orphans::upload))
        .route("/orphans/forget/{book_id}/{library_id}", post(orphans::forget))
        .route("/ignored/{library_id}", get(orphans::ignored))
        .route("/ignored/unignore/{library_id}", post(orphans::unignore))
        .route("/custom-columns", get(custom_columns::list))
        .route("/custom-columns/add", post(custom_columns::add))
        .route("/custom-columns/remove/{label}", post(custom_columns::remove))
        .route("/template-tester/evaluate-bulk/{library_id}", post(template_tester::evaluate_bulk))
        .route("/template-tester/evaluate/{book_id}/{library_id}", post(template_tester::evaluate))
        .route("/save-to-disk/{library_id}", post(save_to_disk::save_to_disk))
        .route("/rename-files/{library_id}", post(rename_files::rename_files))
        .route("/duplicates/scan/{library_id}", post(duplicates::scan))
        .route("/duplicates/merge-exact/{library_id}", post(merge_books::merge_exact))
        .route("/duplicates/groups/{library_id}", get(duplicates_review::groups))
        .route("/duplicates/drop/{library_id}", post(duplicates_review::drop_route))
        .route("/duplicates/exempt/{library_id}", post(duplicates_review::exempt))
        .route("/duplicates/exemptions/{library_id}", get(duplicates_review::exemptions))
        .route("/duplicates/exemptions/remove/{library_id}", post(duplicates_review::remove_exemption))
        .route("/duplicates/resolve/{library_id}", post(duplicates_review::resolve_route))
        .route("/duplicates/compare/{library_id}", get(duplicates_compare::compare))
        .route("/duplicates/manual-groups/{library_id}", get(duplicates_compare::manual_groups_list).post(duplicates_compare::manual_groups_post))
        .route("/duplicates/manual-groups/remove/{library_id}", post(duplicates_compare::manual_groups_remove))
        .route("/duplicates/refresh-books/{library_id}", post(duplicates_compare::refresh_books))
        .route("/duplicates/runs/{library_id}", get(duplicates_review::runs))
        .route("/duplicates/runs/{library_id}/{run_id}/restore", post(duplicates_review::restore_run))
        .route("/cdb/merge-books/{library_id}", post(merge_books::merge_books))
        .route("/cdb/merge-books", post(merge_books::merge_books_no_library))
        .route("/tweak/open/{book_id}/{fmt}/{library_id}", post(tweak::open_session))
        .route("/tweak/file/{session_id}/{*name}", get(tweak::get_file).post(tweak::set_file))
        .route("/tweak/raw/{session_id}/{*name}", get(tweak::get_raw))
        .route("/tweak/diff/{session_id}", get(editor_tools::diff))
        .route("/tweak/fonts/{session_id}", get(editor_tools::fonts))
        .route("/tweak/search-replace/{session_id}", post(editor_tools::search_replace))
        .route("/tweak/spell/{session_id}", get(editor_tools::spell_check))
        .route("/tweak/check/{session_id}", get(editor_tools::check))
        .route("/tweak/check-fix/{session_id}", post(editor_tools::check_fix))
        .route("/tweak/report/{session_id}", get(editor_tools::book_report))
        .route("/tweak/commit/{session_id}", post(tweak::commit))
        .route("/tweak/discard/{session_id}", post(tweak::discard))
        .route("/tweak/toc/{session_id}", get(tweak::get_toc_route).post(tweak::set_toc_route))
        .route("/cdb/add-book/{job_id}/{add_duplicates}/{filename}/{library_id}", post(cdb::add_book))
        .route("/cdb/delete-books/{book_ids}/{library_id}", post(cdb::delete_books))
        .route("/cdb/delete-books/{book_ids}", post(cdb::delete_books_no_library))
        .route("/cdb/set-cover/{book_id}", post(cdb::set_cover))
        .route("/cdb/cover-from-pdf-page/{book_id}/{page}", post(cdb::cover_from_pdf_page))
        .route("/cdb/set-fields/{book_id}/{library_id}", post(cdb::set_fields))
        .route("/cdb/set-fields/{book_id}", post(cdb::set_fields_no_library))
        .route("/cdb/set-fields-batch/{library_id}", post(cdb::set_fields_batch))
        .route("/cdb/set-fields-batch", post(cdb::set_fields_batch_no_library))
        .route("/cdb/embed-metadata/{book_ids}/{library_id}", post(cdb::embed_metadata))
        .route("/cdb/embed-metadata/{book_ids}", post(cdb::embed_metadata_no_library))
        .route("/cdb/copy-to-library/{target_library_id}/{library_id}", post(cdb::copy_to_library))
        .route("/cdb/copy-to-library/{target_library_id}", post(cdb::copy_to_library_no_source))
        .route("/cdb/cmd/{which}/{version}", post(cdb::cmd))
        .route("/book-get-last-read-position/{library_id}/{which}", get(books::get_last_read_position))
        .route("/book-set-last-read-position/{library_id}/{book_id}/{fmt}", post(books::set_last_read_position))
        .route("/book-get-annotations/{library_id}/{which}", get(books::get_annotations))
        .route("/book-update-annotations/{library_id}/{book_id}/{fmt}", post(books::update_annotations))
        .route("/book-manifest/{book_id}/{fmt}", get(render_endpoints::book_manifest))
        .route("/book-file/{book_id}/{fmt}/{size}/{mtime}/{*name}", get(render_endpoints::book_file))
        .route("/conversion/start/{book_id}", post(convert::start_conversion))
        .route("/conversion/status/{job_id}", get(convert::conversion_status).post(convert::conversion_status))
        .route("/conversion/book-data/{book_id}", get(convert::conversion_book_data))
        .route("/web-socket", get(web_socket::upgrade))
        .route("/fts/search", get(fts::search))
        .route("/fts/disable", post(fts::disable))
        .route("/fts/reindex", post(fts::reindex))
        .route("/fts/indexing", post(fts::indexing))
        .route("/fts/snippets/{book_ids}", get(fts::snippets))
        .route("/get-note/{field}/{item_id}/{library_id}", get(notes::get_note))
        .route("/get-note-from-item-val/{field}/{item}/{library_id}", get(notes::get_note_from_val))
        .route("/get-note-resource/{scheme}/{digest}/{library_id}", get(notes::get_note_resource))
        .route("/set-note/{field}/{item_id}/{library_id}", post(notes::set_note))
        .route("/data-files/get/{book_id}/{*relpath}", get(data_files::get))
        .route("/data-files/upload/{book_id}/{library_id}", post(data_files::upload))
        .route("/data-files/remove/{book_id}/{library_id}", post(data_files::remove))
        .route("/data-files/list/{book_id}/{library_id}", get(data_files::list))
        .route("/reader-profiles/get-all", get(reader_profiles::get_all))
        .route("/reader-profiles/save", post(reader_profiles::save))
        .route("/mobile", get(legacy::mobile))
        .route("/browse", get(legacy::browse_root))
        .route("/browse/{*rest}", get(legacy::browse))
        .route("/stanza", get(legacy::stanza))
        .route("/stanza/{*rest}", get(legacy::stanza))
        .route("/legacy/get/{what}/{book_id}/{library_id}", get(legacy::legacy_get))
        .route("/legacy/get/{what}/{book_id}/{library_id}/{*filename}", get(legacy::legacy_get_with_filename));

    // Serve the browser UI's built static files (issue #432/#498), if
    // `--static-dir` names a real directory -- as a `fallback_service`
    // so it never shadows any real route above, and so any client-side
    // route (e.g. `/read/123/epub`, which has no server-side handler)
    // still resolves to `index.html` for `vue-router` to pick up,
    // matching the standard SPA-serving pattern. Behind the same auth
    // layer as everything else, matching upstream's own `index()`
    // endpoint (`auth_required=True`).
    // JSON answers over 1 KB are gzipped for a client that accepts it: the folder
    // tree, a page of books or a job report is hundreds of KB of repetitive text
    // and a LAN client waits on every byte. Only `application/json`: book files,
    // covers, page images and event streams are left exactly as they were. (The
    // static files below are compressed by their own layer.)
    let api = {
        use tower_http::compression::Predicate as _;
        let json_only = |_: axum::http::StatusCode, _: axum::http::Version, headers: &axum::http::HeaderMap, _: &axum::http::Extensions| {
            headers.get(axum::http::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).is_some_and(|ct| ct.trim_start().to_ascii_lowercase().starts_with("application/json"))
        };
        api.layer(tower_http::compression::CompressionLayer::new().gzip(true).compress_when(tower_http::compression::predicate::SizeAbove::new(1024).and(json_only)))
    };
    let api = match state.opts.static_dir.as_deref().map(std::path::Path::new).filter(|d| d.is_dir()) {
        Some(dir) => {
            // `ServeDir::not_found_service` (tower_http's other
            // fallback constructor) always forces a `404` status even
            // while serving the fallback body -- exactly wrong for a
            // real SPA route, whose whole point is a normal, cacheable
            // `200` response. `fallback` (not `not_found_service`)
            // leaves `ServeFile`'s own natural `200` status alone.
            let serve_dir = tower_http::services::ServeDir::new(dir).fallback(tower_http::services::ServeFile::new(dir.join("index.html")));
            // The files are compressed on the way out and told how long they
            // may be kept (see `static_cache_headers`): a 650 KB script that is
            // fetched again on every page load is what a LAN client waits on.
            use tower_http::compression::Predicate as _;
            let compress = tower_http::compression::CompressionLayer::new()
                .gzip(true)
                .compress_when(tower_http::compression::predicate::DefaultPredicate::new().and(tower_http::compression::predicate::NotForContentType::const_new("font/")));
            let statics = axum::Router::new().fallback_service(serve_dir).layer(middleware::from_fn(static_cache_headers)).layer(compress);
            api.fallback_service(statics)
        }
        None => api,
    };

    // `layer`, not `route_layer`: `route_layer` skips the fallback, and the
    // fallback is what serves `index.html`. With a login page to redirect to,
    // an unauthenticated browser must be sent there from `/` as well, and the
    // app's own files must not be served to someone who has not signed in.
    let api = api.layer(middleware::from_fn_with_state(state.clone(), auth::require_auth));

    // `/login` and `/logout` are outside the auth layer (they are how you get
    // past it) but inside the guard below, so a cross-site form cannot post to
    // them. Both answer 404 when login is not enabled.
    let login_routes = axum::Router::new()
        .route("/login", get(session_auth::login_form).post(session_auth::login))
        .route("/logout", post(session_auth::logout))
        .route("/owner-login", get(session_auth::owner_login));

    // `/mathjax`/`/mathjax/{*which}` (issue #484) are the one real
    // exemption from the auth layer above -- upstream's own
    // `auth_required=False`, since a reader page can reference these
    // assets from contexts where re-authenticating isn't practical,
    // and the bundle has no per-library/per-user content to protect.
    // Merged in *after* the auth layer is applied (not registered on `api`
    // before it), since a layer wraps whatever routes exist on the router at
    // the moment it's called -- see `mathjax`'s own module doc.
    let mathjax_routes = axum::Router::new().route("/mathjax", get(mathjax::mathjax_root)).route("/mathjax/{*which}", get(mathjax::mathjax_file));

    // Axum's own default body limit is 2MB, which is far below what a
    // book is: a 13MB PDF was rejected with 413, and a scanned one can
    // be 200MB. `max_request_body_size` has been in `ServerOptions`
    // since the options were ported -- carrying upstream's own 500MB
    // default -- but nothing ever read it, so the 2MB default applied
    // and the option silently did nothing.
    //
    // Applied here, outside the auth layer, so the limit is enforced
    // before a body is buffered rather than after.
    let body_limit = body_limit_bytes(state.opts.max_request_body_size);

    // Outermost, so a refused request never reaches auth, a body buffer or a
    // handler. See `guard`'s module doc.
    let guard_state = state.clone();
    api.merge(mathjax_routes)
        .merge(login_routes)
        .with_state(state)
        .layer(DefaultBodyLimit::max(body_limit))
        .layer(middleware::from_fn_with_state(guard_state, guard::require_same_site))
        // Outermost, so it also covers a refusal and the static fallback.
        .layer(middleware::from_fn(content_headers::sandbox_content))
}

/// Converts the configured megabyte limit into bytes.
///
/// Clamped rather than trusted: the option is a float taken from the
/// command line, and a negative or absurd value would otherwise become
/// a nonsense `usize` -- zero, or a wrap-around that disables the limit
/// entirely. The ceiling is generous enough for any real book and low
/// enough to stay a limit.
fn body_limit_bytes(megabytes: f64) -> usize {
    const MIN_MB: f64 = 1.0;
    const MAX_MB: f64 = 4096.0;
    // NaN is the only value with no sensible direction, so it takes
    // the floor. `clamp` already maps the infinities to the right end
    // -- treating `+inf` as "smallest possible limit" would be a
    // surprising reading of "no limit given".
    if megabytes.is_nan() {
        return (MIN_MB * 1024.0 * 1024.0) as usize;
    }
    (megabytes.clamp(MIN_MB, MAX_MB) * 1024.0 * 1024.0) as usize
}

/// [`router`], plus a mocked [`axum::extract::ConnectInfo`] so
/// `axum::Router::oneshot`-based tests (which never go through a real
/// TCP listener, so have no real connect info to extract) work with
/// `auth::require_auth`'s `ConnectInfo<SocketAddr>` extractor. Every
/// test in this crate that exercises the router through `require_auth`
/// should use this instead of calling [`router`] directly.
#[cfg(test)]
pub fn test_router(state: AppState) -> axum::Router {
    use axum::extract::connect_info::MockConnectInfo;
    use std::net::SocketAddr;
    router(state).layer(MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))))
}

#[cfg(test)]
mod tests {
    use super::*;

    mod body_limit {
        use super::*;

        #[test]
        fn the_default_is_upstreams_own_500mb() {
            let opts = opts::ServerOptions::default();
            assert_eq!(body_limit_bytes(opts.max_request_body_size), 500 * 1024 * 1024);
        }

        // Axum's default is 2MB. A 13MB PDF was rejected with 413 by a
        // real user before the configured limit was actually applied,
        // and a scanned book can be 200MB.
        #[test]
        fn the_default_admits_a_book_sized_upload() {
            let limit = body_limit_bytes(opts::ServerOptions::default().max_request_body_size);
            assert!(limit > 13 * 1024 * 1024, "a 13MB PDF must fit");
            assert!(limit > 250 * 1024 * 1024, "a scanned book can be 200MB+");
        }

        #[test]
        fn megabytes_become_bytes() {
            assert_eq!(body_limit_bytes(1.0), 1024 * 1024);
            assert_eq!(body_limit_bytes(64.0), 64 * 1024 * 1024);
        }

        // The value comes off a command line as a float, so it can be
        // anything. A negative would otherwise wrap to an enormous
        // `usize` and disable the limit entirely.
        #[test]
        fn a_nonsense_value_still_leaves_a_real_limit() {
            for bad in [-1.0, 0.0, f64::NAN, f64::NEG_INFINITY] {
                let limit = body_limit_bytes(bad);
                assert_eq!(limit, 1024 * 1024, "{bad} should clamp to the 1MB floor");
            }
        }

        /// The end-to-end version: a body larger than axum's own 2MB
        /// default must actually reach a handler through the real
        /// router, not merely compute a large number.
        ///
        /// Uses an add-book request with deliberately junk bytes: the
        /// point is the body size, and any status other than 413 proves
        /// the limit let it through. Returning 400 for unreadable
        /// contents is a pass.
        #[tokio::test]
        async fn a_body_over_axums_2mb_default_is_not_rejected_by_size() {
            let dir = tempfile::tempdir().unwrap();
            let state = test_state_with_static_dir(dir.path());
            let app = router(state).layer(axum::extract::connect_info::MockConnectInfo(
                std::net::SocketAddr::from(([127, 0, 0, 1], 12345)),
            ));

            let body = vec![0u8; 5 * 1024 * 1024];
            let request = axum::http::Request::builder()
                .method("POST")
                .uri("/cdb/add-book/job1/n/big.epub/-")
                .body(axum::body::Body::from(body))
                .unwrap();

            let response = tower::ServiceExt::oneshot(app, request).await.unwrap();
            assert_ne!(
                response.status(),
                axum::http::StatusCode::PAYLOAD_TOO_LARGE,
                "a 5MB upload was rejected on size; the configured limit is not being applied"
            );
        }

        #[test]
        fn an_absurd_value_is_capped_rather_than_trusted() {
            assert_eq!(body_limit_bytes(f64::INFINITY), 4096 * 1024 * 1024);
            assert_eq!(body_limit_bytes(1_000_000.0), 4096 * 1024 * 1024);
        }
    }

    use axum::body::{to_bytes, Body};
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    fn test_state_with_static_dir(dir: &std::path::Path) -> AppState {
        let lib_dir = tempfile::tempdir().unwrap();
        AppState {
            libraries: None,
            cache: std::sync::Arc::new(lexmechanic_db::cache::Cache::new(lib_dir.path()).unwrap()),
            opts: std::sync::Arc::new(opts::ServerOptions { static_dir: Some(dir.to_string_lossy().into_owned()), ..opts::ServerOptions::default() }),
            auth: None,
            changes: web_socket::new_change_broadcaster(),
            reader_profiles: std::sync::Arc::new(reader_profiles::ProfileStore::new_in_memory().unwrap()),
            book_cache: std::sync::Arc::new(books_cache::BookCache::open_temp()),
            jobs: std::sync::Arc::new(jobs::JobsManager::new(4, std::time::Duration::from_secs(3600))),
            render_jobs: std::sync::Arc::new(render_endpoints::RenderJobRegistry::new()),
            conversion_jobs: std::sync::Arc::new(convert::ConversionJobRegistry::new()),
            news_jobs: std::sync::Arc::new(news::NewsJobRegistry::new()), tweak_sessions: std::sync::Arc::new(crate::tweak::TweakSessionRegistry::new()), news_schedules: std::sync::Arc::new(crate::news_scheduler::NewsScheduleStore::new_in_memory().unwrap()), tts_voice: None, plugin_store: None, plugin_registry: std::sync::Arc::new(std::sync::Mutex::new(lexmechanic_customize::registry::PluginRegistry::new())),
        }
    }

    async fn get(router: &axum::Router, uri: &str) -> (StatusCode, String) {
        let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
        let resp = router.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    #[tokio::test]
    async fn no_static_dir_leaves_every_existing_route_working_and_serves_nothing_new() {
        let lib_dir = tempfile::tempdir().unwrap();
        let state = AppState {
            libraries: None,
            cache: std::sync::Arc::new(lexmechanic_db::cache::Cache::new(lib_dir.path()).unwrap()),
            opts: std::sync::Arc::new(opts::ServerOptions::default()),
            auth: None,
            changes: web_socket::new_change_broadcaster(),
            reader_profiles: std::sync::Arc::new(reader_profiles::ProfileStore::new_in_memory().unwrap()),
            book_cache: std::sync::Arc::new(books_cache::BookCache::open_temp()),
            jobs: std::sync::Arc::new(jobs::JobsManager::new(4, std::time::Duration::from_secs(3600))),
            render_jobs: std::sync::Arc::new(render_endpoints::RenderJobRegistry::new()),
            conversion_jobs: std::sync::Arc::new(convert::ConversionJobRegistry::new()),
            news_jobs: std::sync::Arc::new(news::NewsJobRegistry::new()), tweak_sessions: std::sync::Arc::new(crate::tweak::TweakSessionRegistry::new()), news_schedules: std::sync::Arc::new(crate::news_scheduler::NewsScheduleStore::new_in_memory().unwrap()), tts_voice: None, plugin_store: None, plugin_registry: std::sync::Arc::new(std::sync::Mutex::new(lexmechanic_customize::registry::PluginRegistry::new())),
        };
        let router = test_router(state);
        let (status, _) = get(&router, "/opds").await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = get(&router, "/no-such-route-at-all").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "with no static_dir there's no SPA fallback to catch this");
    }

    #[tokio::test]
    async fn a_real_static_dir_serves_its_own_files_and_falls_back_to_index_html_for_unmatched_routes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index.html"), "<html>the reader app</html>").unwrap();
        std::fs::create_dir_all(dir.path().join("assets")).unwrap();
        std::fs::write(dir.path().join("assets/app.js"), "console.log('hi')").unwrap();

        let router = test_router(test_state_with_static_dir(dir.path()));

        let (status, body) = get(&router, "/assets/app.js").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "console.log('hi')");

        let (status, body) = get(&router, "/").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("the reader app"));

        // A client-side route with no server-side handler (e.g.
        // vue-router's /read/:bookId/:fmt) falls back to index.html
        // for the SPA's own router to pick up.
        let (status, body) = get(&router, "/read/123/epub").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("the reader app"));
    }

    async fn get_with(router: &axum::Router, uri: &str, headers: &[(&str, &str)]) -> axum::response::Response {
        let mut req = Request::builder().uri(uri);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        router.clone().oneshot(req.body(Body::empty()).unwrap()).await.unwrap()
    }

    /// Hashed build output is kept for a year, `index.html` (and the SPA fallback
    /// that serves it) is revalidated, scripts are gzipped for a client that asks.
    #[tokio::test]
    async fn static_files_are_compressed_and_cached_by_kind() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index.html"), "<html>the reader app</html>").unwrap();
        std::fs::create_dir_all(dir.path().join("assets")).unwrap();
        let script = "console.log('hello hello hello hello');
".repeat(200);
        std::fs::write(dir.path().join("assets/app-abc123.js"), &script).unwrap();
        std::fs::write(dir.path().join("favicon.svg"), "<svg xmlns='http://www.w3.org/2000/svg'/>").unwrap();
        let router = test_router(test_state_with_static_dir(dir.path()));

        let js = get_with(&router, "/assets/app-abc123.js", &[("accept-encoding", "gzip")]).await;
        assert_eq!(js.status(), StatusCode::OK);
        assert_eq!(js.headers()["cache-control"], "public, max-age=31536000, immutable");
        assert_eq!(js.headers()["content-encoding"], "gzip");
        let bytes = to_bytes(js.into_body(), usize::MAX).await.unwrap();
        assert!(bytes.len() < script.len() / 4, "gzipped: {} of {}", bytes.len(), script.len());
        assert_eq!(&bytes[..2], &[0x1f, 0x8b], "a gzip stream");

        // A client that does not ask for gzip gets the plain bytes.
        let plain = get_with(&router, "/assets/app-abc123.js", &[]).await;
        assert!(plain.headers().get("content-encoding").is_none());
        assert_eq!(to_bytes(plain.into_body(), usize::MAX).await.unwrap(), script.as_bytes());

        for uri in ["/", "/index.html", "/read/12/pdf", "/favicon.svg"] {
            let r = get_with(&router, uri, &[]).await;
            assert_eq!(r.headers()["cache-control"], "no-cache", "{uri}");
        }
        // A hashed name that is gone falls back to index.html: that must not be kept for a year.
        let missing = get_with(&router, "/assets/old-deadbeef.js", &[]).await;
        assert_eq!(missing.headers()["cache-control"], "no-cache");
    }

    #[tokio::test]
    async fn a_static_dir_never_shadows_a_real_api_route() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index.html"), "<html>the reader app</html>").unwrap();

        let router = test_router(test_state_with_static_dir(dir.path()));
        let (status, body) = get(&router, "/opds").await;
        assert_eq!(status, StatusCode::OK);
        assert!(!body.contains("the reader app"), "the real /opds route must win over the static fallback");
    }

    #[tokio::test]
    async fn mathjax_bypasses_auth_but_every_other_route_still_requires_it() {
        let lib_dir = tempfile::tempdir().unwrap();
        let users_dir = tempfile::tempdir().unwrap();
        let users = users::UserManager::new(&users_dir.path().join("users.sqlite")).unwrap();
        users.add_user("alice", "hunter2", false).unwrap();
        let state = AppState {
            libraries: None,
            cache: std::sync::Arc::new(lexmechanic_db::cache::Cache::new(lib_dir.path()).unwrap()),
            opts: std::sync::Arc::new(opts::ServerOptions::default()),
            auth: Some(std::sync::Arc::new(auth::AuthGate::new(users, "calibre".to_string(), 0, 5))),
            changes: web_socket::new_change_broadcaster(),
            reader_profiles: std::sync::Arc::new(reader_profiles::ProfileStore::new_in_memory().unwrap()),
            book_cache: std::sync::Arc::new(books_cache::BookCache::open_temp()),
            jobs: std::sync::Arc::new(jobs::JobsManager::new(4, std::time::Duration::from_secs(3600))),
            render_jobs: std::sync::Arc::new(render_endpoints::RenderJobRegistry::new()),
            conversion_jobs: std::sync::Arc::new(convert::ConversionJobRegistry::new()),
            news_jobs: std::sync::Arc::new(news::NewsJobRegistry::new()), tweak_sessions: std::sync::Arc::new(crate::tweak::TweakSessionRegistry::new()), news_schedules: std::sync::Arc::new(crate::news_scheduler::NewsScheduleStore::new_in_memory().unwrap()), tts_voice: None, plugin_store: None, plugin_registry: std::sync::Arc::new(std::sync::Mutex::new(lexmechanic_customize::registry::PluginRegistry::new())),
        };
        let router = test_router(state);

        // No credentials supplied at all -- /mathjax must still work
        // (issue #484's auth_required=False); every other route must
        // still be rejected.
        let (status, _) = get(&router, "/mathjax").await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = get(&router, "/mathjax/core.js").await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = get(&router, "/opds").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
}

#[cfg(test)]
#[path = "compare_and_move_tests.rs"]
mod compare_and_move_tests;

#[cfg(test)]
mod hardening_tests;

#[cfg(test)]
mod remote_access_tests;
