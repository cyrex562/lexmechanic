//! Which requests a read-only user may make.
//!
//! A user flagged `readonly` (calibre's own flag, enforced here since T37) may
//! look at everything and change nothing. The rule is simple: any request with
//! a method other than `GET`/`HEAD`/`OPTIONS` is refused with 403 -- **unless**
//! it is listed in [`READ_ROUTES`], the handful of `POST`s that only read.
//!
//! Default-deny is deliberate: a route nobody classified is treated as a write,
//! which fails closed for a read-only user and is merely inconvenient.
//!
//! # The tripwire
//!
//! Nothing in the type system says whether a route writes, so
//! `every_unsafe_route_is_classified` reads this crate's own `router()` source
//! and fails when a `post`/`put`/`delete`/`patch` route appears in it that is in
//! neither [`READ_ROUTES`] nor [`WRITE_ROUTES`] (and when either list names a
//! route that no longer exists). Adding a route therefore forces a decision
//! about read-only users, in the same way the change-log audit forces one about
//! the log.
//!
//! # What "read" means here
//!
//! - Per-user state counts as read: saved reader settings, last-read position,
//!   annotations, the user's own session data and their own password. They are
//!   the user's, not the library's.
//! - A poll that can finish a job that adds files (`/conversion/status`,
//!   `/news/status`) counts as a write.
//!
//! Per-user *library restrictions* (calibre's `restriction` column) are **not**
//! enforced; see `users`.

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
    ("POST", "/plugins/inspect"),
    ("POST", "/naming-preview/{library_id}"),
    ("POST", "/template-tester/evaluate-bulk/{library_id}"),
    ("POST", "/template-tester/evaluate/{book_id}/{library_id}"),
    ("POST", "/book-set-last-read-position/{library_id}/{book_id}/{fmt}"),
    ("POST", "/book-update-annotations/{library_id}/{book_id}/{fmt}"),
    ("POST", "/reader-profiles/save"),
];

/// `(method, route pattern)` for every other non-`GET` route: they change the
/// library, the server's configuration, or start work that does.
pub const WRITE_ROUTES: &[(&str, &str)] = &[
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
    if matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS) {
        return true;
    }
    READ_ROUTES.iter().any(|(m, pattern)| *m == method.as_str() && pattern_matches(pattern, path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Method;

    /// Every `(METHOD, path)` for a non-`GET` route registered in `lib.rs`.
    fn registered_unsafe_routes() -> Vec<(String, String)> {
        let src = include_str!("lib.rs");
        let route = regex::Regex::new(r#"\.route\("([^"]+)",\s*(.*)\)\);?\s*$"#).unwrap();
        let mut out = Vec::new();
        for line in src.lines() {
            let Some(caps) = route.captures(line) else { continue };
            for method in ["post", "put", "delete", "patch"] {
                let call = regex::Regex::new(&format!(r"(^|\.){method}\(")).unwrap();
                if call.is_match(&caps[2]) {
                    out.push((method.to_ascii_uppercase(), caps[1].to_string()));
                }
            }
        }
        out
    }

    #[test]
    fn every_unsafe_route_is_classified() {
        let registered = registered_unsafe_routes();
        assert!(registered.len() > 50, "the route parser found only {} routes: did router() change shape?", registered.len());
        let classified: Vec<(String, String)> = READ_ROUTES.iter().chain(WRITE_ROUTES).map(|(m, p)| (m.to_string(), p.to_string())).collect();
        let unclassified: Vec<_> = registered.iter().filter(|r| !classified.contains(r)).collect();
        assert!(
            unclassified.is_empty(),
            "these routes change state (or might) but are in neither READ_ROUTES nor WRITE_ROUTES in route_access.rs; \
             decide whether a read-only user may call them: {unclassified:?}"
        );
        let stale: Vec<_> = classified.iter().filter(|c| !registered.contains(c)).collect();
        assert!(stale.is_empty(), "route_access.rs lists routes that router() no longer registers: {stale:?}");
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
        // An unknown route is a write until someone says otherwise.
        assert!(!allowed_for_read_only(&Method::POST, "/some/new/route"));
    }
}
