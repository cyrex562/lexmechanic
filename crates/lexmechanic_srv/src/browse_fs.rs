//! Server-side folder (and optional file) browser, restricted to configured
//! `--browse-root` directories (T38).
//!
//! Remote browser users cannot open a native OS file dialog on the server. To
//! let them pick a folder for Add folder, Export a copy, or Save to disk (or a
//! `.zip` package for plugin install) without typing raw paths, this module
//! exposes a fail-closed directory listing strictly confined to operator-chosen
//! root folders:
//!
//! - **Disabled by default:** when `--browse-root` is empty, every route returns
//!   `403 Forbidden`.
//! - **Write users only:** both routes are listed in `route_access::WRITE_ROUTES`,
//!   so read-only accounts never enumerate host directories.
//! - **Canonical containment:** every configured root, requested path, parent
//!   link, and child entry is canonicalized before checking `starts_with`, so
//!   `..` segments and symlinks pointing outside allowed roots cannot escape.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use axum::extract::{Query, State};
use axum::Json;
use serde::{Deserialize, Serialize};

use crate::errors::ServerError;
use crate::opts::ServerOptions;
use crate::AppState;

/// Hard cap on entries returned from one directory so a huge NAS folder does
/// not stall a browser or tablet UI.
const MAX_ENTRIES: usize = 2000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowseRoot {
    pub name: String,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowseEntry {
    pub name: String,
    pub path: String,
    /// `"dir"` or `"file"`.
    pub kind: &'static str,
}

#[derive(Debug, Serialize)]
pub struct RootsResponse {
    pub roots: Vec<BrowseRoot>,
}

#[derive(Debug, Serialize)]
pub struct ListResponse {
    /// Current directory being listed, or `None` when showing the allowed roots.
    pub current: Option<String>,
    /// Parent directory when it is still inside an allowed root; `None` at a
    /// root boundary (going up returns to the roots list).
    pub parent: Option<String>,
    pub entries: Vec<BrowseEntry>,
    pub truncated: bool,
}

#[derive(Debug, Deserialize)]
pub struct ListQuery {
    /// Server path to list; omitted or empty lists the configured roots.
    pub path: Option<String>,
    /// Include regular files (`1` / `true`) in addition to subdirectories.
    pub files: Option<String>,
    /// Optional comma-separated file extensions (without leading dot, e.g. `zip`)
    /// applied when `files` is enabled.
    pub ext: Option<String>,
}

/// Strips Windows' `\\?\` verbatim prefix from a canonicalized path so paths
/// shown in the UI and sent to import/mirror/save-to-disk look normal
/// (`D:\Books` or `\\nas\share\Books`). Containment checks always run on the
/// raw canonical `PathBuf`s, never on this display form.
pub(crate) fn display_path(canonical: &Path) -> String {
    let raw = canonical.to_string_lossy();
    #[cfg(windows)]
    {
        if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
            return format!(r"\\{unc}");
        }
        if let Some(rest) = raw.strip_prefix(r"\\?\") {
            return rest.to_string();
        }
    }
    raw.into_owned()
}

fn label_for_path(display: &str) -> String {
    let p = Path::new(display);
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| display.to_string())
}

/// Canonicalized, existing, deduplicated allowed root directories.
pub(crate) fn canonical_roots(opts: &ServerOptions) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in &opts.browse_root {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(canon) = std::fs::canonicalize(trimmed) else {
            continue;
        };
        if !canon.is_dir() {
            continue;
        }
        if seen.insert(canon.clone()) {
            out.push(canon);
        }
    }
    out
}

fn is_within_roots(canonical: &Path, roots: &[PathBuf]) -> bool {
    roots.iter().any(|root| canonical.starts_with(root))
}

/// Whether at least one non-blank `--browse-root` is configured.
pub(crate) fn has_configured_roots(opts: &ServerOptions) -> bool {
    opts.browse_root.iter().any(|r| !r.trim().is_empty())
}

fn require_enabled(opts: &ServerOptions) -> Result<Vec<PathBuf>, ServerError> {
    if !has_configured_roots(opts) {
        return Err(ServerError::Forbidden(
            "Server folder browsing is disabled. Configure allowed browse folders in Settings > Remote access (or pass --browse-root).".to_string(),
        ));
    }
    Ok(canonical_roots(opts))
}

/// Lexical containment check run *before* `std::fs::canonicalize` touches the OS.
///
/// Prevents two classes of abuse on Windows and Unix:
/// 1. Outbound SMB/NTLM connections or device-namespace opens when a caller sends
///    `\\attacker\share\...`, `\\.\...`, or `\\?\...` (Windows `CreateFileW`).
/// 2. Probing arbitrary paths outside allowed roots by distinguishing `403`
///    (exists) from `404` (does not exist).
fn precheck_requested_path(requested: &str, roots: &[PathBuf]) -> Result<(), ServerError> {
    use std::path::Component;
    let path = Path::new(requested);
    if !path.is_absolute() {
        return Err(ServerError::Forbidden("That path is outside the allowed browse folders.".to_string()));
    }
    let mut req_components: Vec<String> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::ParentDir => {
                return Err(ServerError::Forbidden("That path is outside the allowed browse folders.".to_string()));
            }
            Component::CurDir => continue,
            Component::Prefix(p) => {
                use std::path::Prefix;
                match p.kind() {
                    Prefix::Verbatim(_) | Prefix::VerbatimUNC(_, _) | Prefix::VerbatimDisk(_) | Prefix::DeviceNS(_) => {
                        return Err(ServerError::Forbidden("That path is outside the allowed browse folders.".to_string()));
                    }
                    _ => req_components.push(p.as_os_str().to_string_lossy().to_ascii_lowercase()),
                }
            }
            Component::RootDir => req_components.push("/".to_string()),
            Component::Normal(s) => {
                let text = s.to_string_lossy();
                req_components.push(if cfg!(windows) { text.to_ascii_lowercase() } else { text.into_owned() });
            }
        }
    }
    let within_any = roots.iter().any(|root| {
        let disp = display_path(root);
        let root_components: Vec<String> = Path::new(&disp)
            .components()
            .filter_map(|c| match c {
                Component::CurDir => None,
                Component::Prefix(p) => Some(p.as_os_str().to_string_lossy().to_ascii_lowercase()),
                Component::RootDir => Some("/".to_string()),
                Component::Normal(s) => {
                    let text = s.to_string_lossy();
                    Some(if cfg!(windows) { text.to_ascii_lowercase() } else { text.into_owned() })
                }
                Component::ParentDir => None,
            })
            .collect();
        !root_components.is_empty() && req_components.len() >= root_components.len() && req_components[..root_components.len()] == root_components[..]
    });
    if !within_any {
        return Err(ServerError::Forbidden("That path is outside the allowed browse folders.".to_string()));
    }
    Ok(())
}

/// `GET /fs/roots` — lists the configured allowed browse roots.
pub async fn roots(State(state): State<AppState>) -> Result<Json<RootsResponse>, ServerError> {
    let opts = state.opts.clone();
    let roots = tokio::task::spawn_blocking(move || require_enabled(&opts))
        .await
        .map_err(|e| ServerError::InternalServerError(e.to_string()))??;
    let items = roots
        .iter()
        .map(|r| {
            let path = display_path(r);
            BrowseRoot { name: label_for_path(&path), path }
        })
        .collect();
    Ok(Json(RootsResponse { roots: items }))
}

/// `GET /fs/list` — lists subdirectories (and optionally files) inside an
/// allowed browse root, or lists the roots themselves when `path` is omitted.
pub async fn list(State(state): State<AppState>, Query(q): Query<ListQuery>) -> Result<Json<ListResponse>, ServerError> {
    let opts = state.opts.clone();
    let resp = tokio::task::spawn_blocking(move || list_blocking(&opts, &q))
        .await
        .map_err(|e| ServerError::InternalServerError(e.to_string()))??;
    Ok(Json(resp))
}

fn parse_extensions(raw: Option<&str>) -> Vec<String> {
    raw.unwrap_or("")
        .split(',')
        .map(|s| s.trim().trim_start_matches('.').to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect()
}

fn list_blocking(opts: &ServerOptions, q: &ListQuery) -> Result<ListResponse, ServerError> {
    let roots = require_enabled(opts)?;
    let requested = q.path.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let Some(requested) = requested else {
        let entries = roots
            .iter()
            .map(|r| {
                let path = display_path(r);
                BrowseEntry { name: label_for_path(&path), path, kind: "dir" }
            })
            .collect();
        return Ok(ListResponse { current: None, parent: None, entries, truncated: false });
    };

    precheck_requested_path(requested, &roots)?;

    let target = std::fs::canonicalize(requested).map_err(|_| ServerError::NotFound(format!("Folder not found: {requested}")))?;
    if !is_within_roots(&target, &roots) {
        return Err(ServerError::Forbidden("That path is outside the allowed browse folders.".to_string()));
    }
    if !target.is_dir() {
        return Err(ServerError::BadRequest("Path is not a directory.".to_string()));
    }

    let parent = target.parent().filter(|p| is_within_roots(p, &roots)).map(display_path);
    let include_files = q.files.as_deref().is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    let exts = parse_extensions(q.ext.as_deref());

    let read_dir = std::fs::read_dir(&target).map_err(|e| ServerError::BadRequest(format!("Could not read folder: {e}")))?;
    let mut entries = Vec::new();
    for item in read_dir.flatten() {
        // Check `file_type()` first (populated from directory enumeration with
        // no extra stat/open round-trip, and does not follow symlinks). On a
        // large NAS folder of PDFs, this avoids opening thousands of files only
        // to discard them in folder-only or filtered-extension mode.
        if let Ok(ft) = item.file_type() {
            if ft.is_file() {
                if !include_files {
                    continue;
                }
                if !exts.is_empty() {
                    let ext = Path::new(&item.file_name()).extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).unwrap_or_default();
                    if !exts.contains(&ext) {
                        continue;
                    }
                }
            }
        }
        let Ok(canon) = std::fs::canonicalize(item.path()) else {
            continue;
        };
        if !is_within_roots(&canon, &roots) {
            // Symlink or junction escaping the allowed roots: hide it.
            continue;
        }
        let name = item.file_name().to_string_lossy().into_owned();
        if canon.is_dir() {
            entries.push(BrowseEntry { name, path: display_path(&canon), kind: "dir" });
        } else if include_files && canon.is_file() {
            if !exts.is_empty() {
                let ext = canon.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).unwrap_or_default();
                if !exts.contains(&ext) {
                    continue;
                }
            }
            entries.push(BrowseEntry { name, path: display_path(&canon), kind: "file" });
        }
    }

    entries.sort_by(|a, b| {
        let rank = |k: &str| if k == "dir" { 0 } else { 1 };
        rank(a.kind)
            .cmp(&rank(b.kind))
            .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
            .then_with(|| a.name.cmp(&b.name))
    });

    let truncated = entries.len() > MAX_ENTRIES;
    if truncated {
        entries.truncate(MAX_ENTRIES);
    }

    Ok(ListResponse { current: Some(display_path(&target)), parent, entries, truncated })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{to_bytes, Body};
    use axum::http::{Request, StatusCode};
    use lexmechanic_db::cache::Cache;
    use tower::ServiceExt;

    fn app_with_roots(roots: Vec<String>) -> (tempfile::TempDir, axum::Router) {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::new(dir.path()).unwrap();
        let opts = ServerOptions { browse_root: roots, ..ServerOptions::default() };
        let state = crate::AppState {
            libraries: None,
            cache: std::sync::Arc::new(cache),
            opts: std::sync::Arc::new(opts),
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
        (dir, crate::test_router(state))
    }

    async fn get_json(router: &axum::Router, uri: &str) -> (StatusCode, serde_json::Value) {
        let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
        let resp = router.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let val = serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
        (status, val)
    }

    fn encode(s: &str) -> String {
        url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
    }

    #[tokio::test]
    async fn disabled_by_default_when_no_roots_configured() {
        let (_d, router) = app_with_roots(vec![]);
        let (st, _) = get_json(&router, "/fs/roots").await;
        assert_eq!(st, StatusCode::FORBIDDEN);
        let (st, _) = get_json(&router, "/fs/list").await;
        assert_eq!(st, StatusCode::FORBIDDEN);

        // Whitespace-only entries still count as disabled.
        let (_d2, router2) = app_with_roots(vec!["   ".to_string()]);
        let (st, _) = get_json(&router2, "/fs/roots").await;
        assert_eq!(st, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn lists_roots_subfolders_and_filtered_files() {
        let tree = tempfile::tempdir().unwrap();
        let root = tree.path().join("Allowed");
        let sub_b = root.join("Beta");
        let sub_a = root.join("alpha");
        std::fs::create_dir_all(&sub_b).unwrap();
        std::fs::create_dir_all(&sub_a).unwrap();
        std::fs::write(root.join("plugin.zip"), b"zip").unwrap();
        std::fs::write(root.join("notes.txt"), b"txt").unwrap();

        let (_d, router) = app_with_roots(vec![root.to_string_lossy().into_owned()]);

        // Roots list
        let (st, body) = get_json(&router, "/fs/roots").await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body["roots"].as_array().unwrap().len(), 1);
        assert_eq!(body["roots"][0]["name"], "Allowed");

        // Bare /fs/list returns roots as entries with no current/parent.
        let (st, body) = get_json(&router, "/fs/list").await;
        assert_eq!(st, StatusCode::OK);
        assert!(body["current"].is_null());
        assert!(body["parent"].is_null());
        assert_eq!(body["entries"][0]["name"], "Allowed");

        // Listing root returns only dirs by default, sorted case-insensitively, with parent=null.
        let root_str = root.to_string_lossy().into_owned();
        let (st, body) = get_json(&router, &format!("/fs/list?path={}", encode(&root_str))).await;
        assert_eq!(st, StatusCode::OK);
        assert!(body["parent"].is_null(), "at a root, parent must be null so you cannot step above it");
        let names: Vec<&str> = body["entries"].as_array().unwrap().iter().map(|e| e["name"].as_str().unwrap()).collect();
        assert_eq!(names, vec!["alpha", "Beta"]);

        // With files=1&ext=zip, returns dirs first then .zip files only.
        let (st, body) = get_json(&router, &format!("/fs/list?path={}&files=1&ext=zip", encode(&root_str))).await;
        assert_eq!(st, StatusCode::OK);
        let entries: Vec<(&str, &str)> = body["entries"].as_array().unwrap().iter().map(|e| (e["name"].as_str().unwrap(), e["kind"].as_str().unwrap())).collect();
        assert_eq!(entries, vec![("alpha", "dir"), ("Beta", "dir"), ("plugin.zip", "file")]);

        // Inside subfolder, parent points back to root.
        let sub_str = sub_a.to_string_lossy().into_owned();
        let (st, body) = get_json(&router, &format!("/fs/list?path={}", encode(&sub_str))).await;
        assert_eq!(st, StatusCode::OK);
        assert!(body["parent"].as_str().unwrap().ends_with("Allowed"));
    }

    #[tokio::test]
    async fn rejects_paths_outside_allowed_roots_and_traversal() {
        let tree = tempfile::tempdir().unwrap();
        let root = tree.path().join("Allowed");
        let sibling_prefix = tree.path().join("Allowed2");
        let secret = tree.path().join("Secret");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&sibling_prefix).unwrap();
        std::fs::create_dir_all(&secret).unwrap();

        let (_d, router) = app_with_roots(vec![root.to_string_lossy().into_owned()]);

        let (st, _) = get_json(&router, &format!("/fs/list?path={}", encode(&secret.to_string_lossy()))).await;
        assert_eq!(st, StatusCode::FORBIDDEN);

        // Sibling with shared string prefix ("Allowed2" vs "Allowed") must be refused.
        let (st, _) = get_json(&router, &format!("/fs/list?path={}", encode(&sibling_prefix.to_string_lossy()))).await;
        assert_eq!(st, StatusCode::FORBIDDEN);

        // Non-existent path outside root must ALSO return 403 (not 404), preventing an existence oracle.
        let missing_outside = tree.path().join("DoesNotExistOutsideRoot");
        let (st, _) = get_json(&router, &format!("/fs/list?path={}", encode(&missing_outside.to_string_lossy()))).await;
        assert_eq!(st, StatusCode::FORBIDDEN);

        // Relative path and `..` traversal up to parent / sibling.
        let (st, _) = get_json(&router, &format!("/fs/list?path={}", encode("."))).await;
        assert_eq!(st, StatusCode::FORBIDDEN);

        let traversal = root.join("..").join("Secret");
        let (st, _) = get_json(&router, &format!("/fs/list?path={}", encode(&traversal.to_string_lossy()))).await;
        assert_eq!(st, StatusCode::FORBIDDEN);

        // Windows UNC / verbatim / device paths outside roots are rejected lexically without dialing SMB.
        if cfg!(windows) {
            for bad in [r"\\192.0.2.1\share\x", r"\\.\PhysicalDrive0", r"\\?\C:\Windows"] {
                let (st, _) = get_json(&router, &format!("/fs/list?path={}", encode(bad))).await;
                assert_eq!(st, StatusCode::FORBIDDEN, "expected 403 for {bad}");
            }
        }
    }

    #[tokio::test]
    async fn hides_and_blocks_symlinks_escaping_allowed_roots() {
        let tree = tempfile::tempdir().unwrap();
        let root = tree.path().join("Allowed");
        let outside = tree.path().join("Outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let link = root.join("escape");

        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&outside, &link);
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_dir(&outside, &link);
        if linked.is_err() {
            // Unprivileged Windows environments without Developer Mode cannot create symlinks.
            return;
        }

        let (_d, router) = app_with_roots(vec![root.to_string_lossy().into_owned()]);
        // Escaping symlink must not appear in listing.
        let (st, body) = get_json(&router, &format!("/fs/list?path={}", encode(&root.to_string_lossy()))).await;
        assert_eq!(st, StatusCode::OK);
        assert!(body["entries"].as_array().unwrap().is_empty(), "escaping symlink should be hidden: {body}");

        // Direct navigation into the escaping symlink must return 403.
        let (st, _) = get_json(&router, &format!("/fs/list?path={}", encode(&link.to_string_lossy()))).await;
        assert_eq!(st, StatusCode::FORBIDDEN);
    }
}
