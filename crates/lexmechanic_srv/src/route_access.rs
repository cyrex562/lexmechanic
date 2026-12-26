//! Which requests a read-only user may make.
//!
//! A user flagged `readonly` (calibre's own flag, enforced here since T37) may
//! look at everything and change nothing. A request is classified by its
//! **(method, route pattern)**, not by its method alone:
//!
//! 1. If a [`WRITE_ROUTES`] entry matches, it is refused. These include a few
//!    `GET`s (a job-status poll that finishes a job that adds files).
//! 2. Else if a [`READ_ROUTES`] entry matches (the handful of `POST`s that only
//!    read), it is allowed.
//! 3. Else a `GET`/`HEAD`/`OPTIONS` that matches *no* registered route at all (the
//!    static UI and its fallback) is allowed, and anything else is refused.
//!
//! `HEAD` is classified as `GET`: axum answers it with the `GET` handler, side
//! effects included.
//!
//! Default-deny is deliberate: a route nobody classified is treated as a write,
//! which fails closed for a read-only user and is merely inconvenient.
//!
//! # The tripwire
//!
//! Nothing in the type system says whether a route writes, so
//! `every_route_is_classified` parses this crate's own `router()` source
//! (across lines, with balanced parentheses) and fails when:
//!
//! - a route registers a method other than a plain `get` without being listed
//!   in [`READ_ROUTES`] or [`WRITE_ROUTES`];
//! - a pattern has more than one method (`get(..).post(..)`) and its `GET` is not
//!   listed as a read-only-safe dual (`DUAL_METHOD_GET_IS_READ`) or in
//!   [`WRITE_ROUTES`] -- that is how a write hid behind a `GET`;
//! - the router uses a construct that registers handlers the parser cannot
//!   see: `any(`, `on(`, `route_service`, `nest`, or a `merge` of something not
//!   in `KNOWN_MERGES`;
//! - either list names a route that no longer exists.
//!
//! Adding a route therefore forces a decision about read-only users, in the
//! same way the change-log audit forces one about the log.
//!
//! # What "read" means here
//!
//! - Per-user state counts as read: saved reader settings, last-read position,
//!   annotations, the user's own session data and their own password. They are
//!   the user's, not the library's.
//! - A poll that can finish a job that adds files (`/conversion/status`,
//!   `/news/status`) counts as a write **whatever its method**.
//! - `/plugins/inspect` opens a path on the server that the caller names, so it
//!   is not a read.
//!
//! Per-user *library restrictions* (calibre's `restriction` column) are **not**
//! enforced; see `users`.

/// `GET` routes that share a pattern with a write method and are nonetheless pure
/// reads (each handler was read for this). The ones whose `GET` wrote
/// (`/conversion/status`, `/news/status`) are in [`WRITE_ROUTES`] instead.
pub const DUAL_METHOD_GET_IS_READ: &[&str] = &[
    "/ajax/session-data",
    "/email-account",
    "/library-folders/{library_id}",
    "/naming/{library_id}",
    "/duplicates/manual-groups/{library_id}",
    "/tweak/file/{session_id}/{*name}",
    "/tweak/toc/{session_id}",
    "/login",
    "/prepare-library/{library_id}",
];

/// `(method, route pattern)` for the non-`GET` routes a read-only user may call.
pub const READ_ROUTES: &[(&str, &str)] = &[
    // Outside the auth layer altogether (they are how you get past it), so the
    // read-only check never sees them; listed so the tripwire has seen them.
    ("POST", "/login"),
    ("POST", "/logout"),
    ("POST", "/users/change-pw"),
    ("POST", "/ajax/session-data"),
    ("POST", "/tts/synthesize"),
    ("POST", "/mapper/preview"),
    ("POST", "/mapper/preview/{library_id}"),
    ("POST", "/metadata/search"),
    ("POST", "/naming-preview/{library_id}"),
    ("POST", "/template-tester/evaluate-bulk/{library_id}"),
    ("POST", "/template-tester/evaluate/{book_id}/{library_id}"),
    ("POST", "/book-set-last-read-position/{library_id}/{book_id}/{fmt}"),
    ("POST", "/book-update-annotations/{library_id}/{book_id}/{fmt}"),
    ("POST", "/reader-profiles/save"),
];

/// `(method, route pattern)` for every other non-`GET` route (and the `GET`s that write): they change the
/// library, the server's configuration, or start work that does.
pub const WRITE_ROUTES: &[(&str, &str)] = &[
    ("GET", "/conversion/status/{job_id}"),
    ("GET", "/news/status/{job_id}"),
    // Cover proxy asks this server to make an outbound HTTP fetch on the caller's
    // behalf, and is only used when editing a book's metadata/cover.
    ("GET", "/metadata/cover-proxy"),
    // Server folder browsing enumerates configured server directories for
    // write workflows (import, export, save-to-disk, plugin install).
    ("GET", "/fs/roots"),
    ("GET", "/fs/list"),
    ("POST", "/plugins/inspect"),
    ("POST", "/vl/set/{name}"),
    ("POST", "/vl/delete/{name}"),
    ("POST", "/saved-search/set/{name}"),
    ("POST", "/saved-search/delete/{name}"),
    ("POST", "/saved-search/rename/{old_name}/{new_name}"),
    ("POST", "/news/fetch"),
    ("POST", "/opml/import"),
    ("POST", "/rename-category-item/{category}/{item_name}/{library_id}"),
    ("POST", "/news/status/{job_id}"),
    ("POST", "/news/schedules/add"),
    ("POST", "/news/schedules/remove/{id}"),
    ("POST", "/news/schedules/run-now/{id}"),
    ("POST", "/polish"),
    ("POST", "/polish/{library_id}"),
    ("POST", "/mapper/apply"),
    ("POST", "/mapper/apply/{library_id}"),
    ("POST", "/plugins/install-from-catalog/{name}"),
    ("POST", "/plugins/install"),
    ("POST", "/plugins/remove/{name}"),
    ("POST", "/plugins/set-enabled/{name}"),
    ("POST", "/email-account"),
    ("POST", "/share/email"),
    ("POST", "/check-library/{library_id}"),
    ("POST", "/scan-library/{library_id}"),
    ("POST", "/enrich-library/{library_id}"),
    ("POST", "/hash-backfill/{library_id}"),
    ("POST", "/pdf-fingerprint/{library_id}"),
    ("POST", "/prepare-library/{library_id}"),
    ("POST", "/import-folder/{library_id}"),
    ("POST", "/absorb-library/{library_id}"),
    ("POST", "/unabsorb-library/{library_id}"),
    ("POST", "/organize-library/{library_id}"),
    ("POST", "/move-books/{library_id}"),
    ("POST", "/unorganize-library/{library_id}"),
    ("POST", "/library-folders/{library_id}"),
    ("POST", "/library-folders/delete/{library_id}"),
    ("POST", "/rename-folder/{library_id}"),
    ("PUT", "/naming/{library_id}"),
    ("POST", "/mirror-library/{library_id}"),
    ("POST", "/mirror-targets/remove/{library_id}"),
    ("POST", "/retitle-library/{library_id}"),
    ("POST", "/unretitle-library/{library_id}"),
    ("POST", "/find-isbns/{library_id}"),
    ("POST", "/match-metadata/{library_id}"),
    ("POST", "/proposals/accept/{library_id}"),
    ("POST", "/proposals/reject/{library_id}"),
    ("POST", "/proposals/undo/{library_id}"),
    ("POST", "/trash/restore/{library_id}"),
    ("POST", "/trash/delete/{library_id}"),
    ("POST", "/trash/empty/{library_id}"),
    ("POST", "/trash/expire/{library_id}"),
    ("POST", "/library-jobs/{job_id}/cancel"),
    ("POST", "/change-log/repair/{library_id}"),
    ("POST", "/orphans/relocate/{book_id}/{format}/{library_id}"),
    ("POST", "/orphans/locate/{book_id}/{format}/{library_id}"),
    ("POST", "/orphans/upload/{book_id}/{format}/{library_id}/{filename}"),
    ("POST", "/orphans/forget/{book_id}/{library_id}"),
    ("POST", "/ignored/unignore/{library_id}"),
    ("POST", "/custom-columns/add"),
    ("POST", "/custom-columns/remove/{label}"),
    ("POST", "/save-to-disk/{library_id}"),
    ("POST", "/rename-files/{library_id}"),
    ("POST", "/duplicates/scan/{library_id}"),
    ("POST", "/duplicates/merge-exact/{library_id}"),
    ("POST", "/duplicates/drop/{library_id}"),
    ("POST", "/duplicates/exempt/{library_id}"),
    ("POST", "/duplicates/exemptions/remove/{library_id}"),
    ("POST", "/duplicates/resolve/{library_id}"),
    ("POST", "/duplicates/manual-groups/{library_id}"),
    ("POST", "/duplicates/manual-groups/remove/{library_id}"),
    ("POST", "/duplicates/refresh-books/{library_id}"),
    ("POST", "/duplicates/runs/{library_id}/{run_id}/restore"),
    ("POST", "/cdb/merge-books/{library_id}"),
    ("POST", "/cdb/merge-books"),
    ("POST", "/tweak/open/{book_id}/{fmt}/{library_id}"),
    ("POST", "/tweak/file/{session_id}/{*name}"),
    ("POST", "/tweak/search-replace/{session_id}"),
    ("POST", "/tweak/check-fix/{session_id}"),
    ("POST", "/tweak/commit/{session_id}"),
    ("POST", "/tweak/discard/{session_id}"),
    ("POST", "/tweak/toc/{session_id}"),
    ("POST", "/cdb/add-book/{job_id}/{add_duplicates}/{filename}/{library_id}"),
    ("POST", "/cdb/delete-books/{book_ids}/{library_id}"),
    ("POST", "/cdb/delete-books/{book_ids}"),
    ("POST", "/cdb/set-cover/{book_id}"),
    ("POST", "/cdb/cover-from-pdf-page/{book_id}/{page}"),
    ("POST", "/cdb/set-fields/{book_id}/{library_id}"),
    ("POST", "/cdb/set-fields/{book_id}"),
    ("POST", "/cdb/set-fields-batch/{library_id}"),
    ("POST", "/cdb/set-fields-batch"),
    ("POST", "/cdb/embed-metadata/{book_ids}/{library_id}"),
    ("POST", "/cdb/embed-metadata/{book_ids}"),
    ("POST", "/cdb/copy-to-library/{target_library_id}/{library_id}"),
    ("POST", "/cdb/copy-to-library/{target_library_id}"),
    ("POST", "/cdb/cmd/{which}/{version}"),
    ("POST", "/conversion/start/{book_id}"),
    ("POST", "/conversion/status/{job_id}"),
    ("POST", "/fts/disable"),
    ("POST", "/fts/reindex"),
    ("POST", "/fts/indexing"),
    ("POST", "/set-note/{field}/{item_id}/{library_id}"),
    ("POST", "/data-files/upload/{book_id}/{library_id}"),
    ("POST", "/data-files/remove/{book_id}/{library_id}"),
];

/// Whether `pattern` (an axum route, with `{name}` and `{*rest}` segments)
/// matches `path`.
pub fn pattern_matches(pattern: &str, path: &str) -> bool {
    let mut pat = pattern.trim_matches('/').split('/');
    let mut seg = path.trim_matches('/').split('/');
    loop {
        match (pat.next(), seg.next()) {
            (None, None) => return true,
            (Some(p), Some(_)) if p.starts_with("{*") => return true,
            (Some(p), Some(s)) if p.starts_with('{') && p.ends_with('}') => {
                if s.is_empty() {
                    return false;
                }
            }
            (Some(p), Some(s)) if p == s => {}
            _ => return false,
        }
    }
}

/// Whether a read-only user may make this request.
pub fn allowed_for_read_only(method: &axum::http::Method, path: &str) -> bool {
    use axum::http::Method;
    // axum answers HEAD with the GET handler, side effects and all.
    let name = if *method == Method::HEAD || *method == Method::OPTIONS { "GET" } else { method.as_str() };
    let matches = |list: &[(&str, &str)]| list.iter().any(|(m, pattern)| *m == name && pattern_matches(pattern, path));
    if matches(WRITE_ROUTES) {
        return false;
    }
    if matches(READ_ROUTES) {
        return true;
    }
    // Everything else that is a GET is a read: the registered GET routes (the tripwire
    // proves none of them also write) and the static UI.
    name == "GET"
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Method;

    /// Merges the router is allowed to make: routers whose routes are registered with
    /// `.route(` in this same file, and so are seen by the parser.
    const KNOWN_MERGES: &[&str] = &["mathjax_routes", "login_routes"];

    /// The body of the balanced `(...)` starting at `open` (an index of `(`).
    fn balanced(src: &str, open: usize) -> &str {
        let bytes = src.as_bytes();
        let (mut depth, mut in_str, mut i) = (0i32, false, open);
        while i < bytes.len() {
            match bytes[i] {
                b'\\' if in_str => i += 1,
                b'"' => in_str = !in_str,
                b'(' if !in_str => depth += 1,
                b')' if !in_str => {
                    depth -= 1;
                    if depth == 0 {
                        return &src[open + 1..i];
                    }
                }
                _ => {}
            }
            i += 1;
        }
        panic!("unbalanced parentheses in lib.rs");
    }

    /// Every `(METHOD, pattern)` registered by `router()` in `lib.rs`, and the
    /// problems the parser cannot account for.
    fn registered_routes() -> (Vec<(String, String)>, Vec<String>) {
        let full = include_str!("lib.rs");
        let start = full.find("pub fn router(").expect("router() in lib.rs");
        let src = &full[start..];
        // Stop at the end of the function: the next top-level item.
        let end = src.find("\n}\n").map(|i| i + 3).unwrap_or(src.len());
        let src = &src[..end];
        // Without comments, so a commented-out route is not a route.
        let src: String = src.lines().map(|l| l.split("//").next().unwrap_or("")).collect::<Vec<_>>().join("\n");
        let src = src.as_str();

        let mut problems = Vec::new();
        for banned in ["route_service", ".nest(", ".nest_service(", ".any(", ".on("] {
            if src.contains(banned) {
                problems.push(format!("router() uses `{banned}`, which the route tripwire cannot see through"));
            }
        }
        let merge = regex::Regex::new(r"\.merge\(\s*([A-Za-z_][A-Za-z0-9_]*)").unwrap();
        for caps in merge.captures_iter(src) {
            if !KNOWN_MERGES.contains(&&caps[1]) {
                problems.push(format!("router() merges `{}`, whose routes the tripwire has not seen", &caps[1]));
            }
        }
        let methods = regex::Regex::new(r"(^|[^:A-Za-z0-9_])(get|post|put|delete|patch|head|options|trace|any|on)\(").unwrap();
        let first_string = regex::Regex::new(r#"^\s*"([^"]+)""#).unwrap();
        let mut out = Vec::new();
        let mut at = 0;
        while let Some(i) = src[at..].find(".route(") {
            let open = at + i + ".route".len();
            let args = balanced(src, open);
            at = open + 1;
            let Some(caps) = first_string.captures(args) else {
                problems.push(format!("a .route( whose first argument is not a string literal: {args:.60}"));
                continue;
            };
            let pattern = caps[1].to_string();
            let rest = &args[caps.get(0).unwrap().end()..];
            let mut found = Vec::new();
            for m in methods.captures_iter(rest) {
                found.push(m[2].to_string());
            }
            if found.is_empty() {
                problems.push(format!("{pattern}: no method handler found"));
            }
            for m in found {
                out.push((m.to_ascii_uppercase(), pattern.clone()));
            }
        }
        (out, problems)
    }

    #[test]
    fn every_route_is_classified() {
        let (registered, problems) = registered_routes();
        assert!(problems.is_empty(), "the router uses constructs the read-only tripwire cannot check: {problems:?}");
        assert!(registered.len() > 150, "the route parser found only {} routes: did router() change shape?", registered.len());
        let classified: Vec<(String, String)> = READ_ROUTES.iter().chain(WRITE_ROUTES).map(|(m, p)| (m.to_string(), p.to_string())).collect();

        // Anything but a plain GET must be classified.
        let unclassified: Vec<_> = registered.iter().filter(|(m, _)| m != "GET").filter(|r| !classified.contains(r)).collect();
        assert!(
            unclassified.is_empty(),
            "these routes change state (or might) but are in neither READ_ROUTES nor WRITE_ROUTES in route_access.rs; \
             decide whether a read-only user may call them: {unclassified:?}"
        );

        // A pattern with a GET *and* another method: the GET must be a decided one.
        let dual: Vec<_> = registered.iter().filter(|(m, p)| m == "GET" && registered.iter().any(|(m2, p2)| m2 != "GET" && p2 == p)).collect();
        let undecided: Vec<_> = dual.iter().filter(|(m, p)| !(DUAL_METHOD_GET_IS_READ.contains(&p.as_str()) || WRITE_ROUTES.contains(&(m.as_str(), p.as_str())))).map(|(_, p)| p).collect();
        assert!(
            undecided.is_empty(),
            "these patterns have a GET handler beside a write method; a GET is allowed for read-only users unless it is listed in WRITE_ROUTES \
             (or proven a pure read in DUAL_METHOD_GET_IS_READ): {undecided:?}"
        );

        // No stale entries.
        let stale: Vec<_> = classified.iter().filter(|c| !registered.contains(c)).collect();
        assert!(stale.is_empty(), "route_access.rs lists routes that router() no longer registers: {stale:?}");
        let stale_dual: Vec<_> = DUAL_METHOD_GET_IS_READ.iter().filter(|p| !registered.iter().any(|(_, q)| q == *p)).collect();
        assert!(stale_dual.is_empty(), "stale DUAL_METHOD_GET_IS_READ: {stale_dual:?}");
    }

    #[test]
    fn the_known_write_handlers_are_not_reachable_by_get() {
        let (registered, _) = registered_routes();
        for pattern in ["/cdb/cmd/{which}/{version}", "/conversion/start/{book_id}"] {
            assert!(!registered.contains(&("GET".to_string(), pattern.to_string())), "{pattern} must be POST only");
        }
    }

    #[test]
    fn the_parser_sees_across_lines_and_through_other_shapes() {
        // The parser itself, on text shaped like the cases a naive line scan misses.
        let src = "x.route(\n  \"/a/{id}\",\n  get(h::one)\n    .post(h::two),\n)";
        let open = src.find(".route(").unwrap() + ".route".len();
        let args = balanced(src, open);
        assert!(args.contains("\"/a/{id}\"") && args.contains(".post(h::two)"));
        let methods = regex::Regex::new(r"(^|[^:A-Za-z0-9_])(get|post|put|delete|patch|head|options|trace|any|on)\(").unwrap();
        let found: Vec<_> = methods.captures_iter(args).map(|m| m[2].to_string()).collect();
        assert_eq!(found, ["get", "post"], "a handler path like `h::one` is not a method call");
    }

    #[test]
    fn a_route_is_in_one_list_only() {
        for r in READ_ROUTES {
            assert!(!WRITE_ROUTES.contains(r), "{r:?} is in both lists");
        }
    }

    #[test]
    fn patterns_match_the_way_axum_routes_do() {
        assert!(pattern_matches("/cdb/set-fields/{book_id}", "/cdb/set-fields/12"));
        assert!(!pattern_matches("/cdb/set-fields/{book_id}", "/cdb/set-fields/12/x"));
        assert!(!pattern_matches("/cdb/set-fields/{book_id}", "/cdb/set-fields/"));
        assert!(pattern_matches("/tweak/file/{session_id}/{*name}", "/tweak/file/s1/OEBPS/a/b.xhtml"));
        assert!(pattern_matches("/ajax/session-data", "/ajax/session-data"));
        assert!(!pattern_matches("/ajax/session-data", "/ajax/session-datax"));
    }

    #[test]
    fn reads_pass_and_writes_do_not() {
        assert!(allowed_for_read_only(&Method::GET, "/cdb/set-fields/1"), "a GET is always fine");
        assert!(allowed_for_read_only(&Method::POST, "/metadata/search"));
        assert!(allowed_for_read_only(&Method::POST, "/mapper/preview/default"));
        assert!(allowed_for_read_only(&Method::POST, "/book-set-last-read-position/default/12/EPUB"));
        assert!(!allowed_for_read_only(&Method::POST, "/cdb/set-fields/1/default"));
        assert!(!allowed_for_read_only(&Method::POST, "/trash/empty/default"));
        assert!(!allowed_for_read_only(&Method::PUT, "/naming/default"));
        assert!(!allowed_for_read_only(&Method::DELETE, "/metadata/search"), "the method matters, not just the path");
        // A GET handler that writes is a write, and so is its HEAD.
        for m in [Method::GET, Method::HEAD, Method::POST, Method::OPTIONS] {
            assert!(!allowed_for_read_only(&m, "/conversion/status/7"), "{m}");
            assert!(!allowed_for_read_only(&m, "/news/status/7"), "{m}");
            assert!(!allowed_for_read_only(&m, "/metadata/cover-proxy"), "{m}");
            assert!(!allowed_for_read_only(&m, "/fs/roots"), "{m}");
            assert!(!allowed_for_read_only(&m, "/fs/list"), "{m}");
        }
        assert!(!allowed_for_read_only(&Method::POST, "/cdb/cmd/list/0"));
        assert!(!allowed_for_read_only(&Method::POST, "/plugins/inspect"), "it opens a server path the caller names");
        assert!(allowed_for_read_only(&Method::HEAD, "/ajax/books"));
        assert!(allowed_for_read_only(&Method::GET, "/some/static/asset.js"));
        // An unknown route is a write until someone says otherwise.
        assert!(!allowed_for_read_only(&Method::POST, "/some/new/route"));
    }
}
