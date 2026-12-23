//! Headers that make served book and user content inert.
//!
//! A book's HTML, SVG or XML, a file in a book's data folder, a note resource:
//! all of it is written by someone else, and the server hands it back from *its
//! own origin*. Opened as a page (a link, a navigation, a "view" in a new tab) a
//! script inside it would run as the signed-in user: read the library, change
//! it, and, on the desktop, call the app's commands. So every such response
//! says:
//!
//! - `Content-Security-Policy: sandbox` -- the document gets a unique opaque
//!   origin and may not run scripts, so it can do nothing as the user. Never
//!   `allow-scripts`, and not `allow-same-origin` either: the reader does not need
//!   either, because it `fetch`es book files and injects the text into its own
//!   frame (see `web/src/reader/api.ts`) rather than navigating to them.
//! - `X-Content-Type-Options: nosniff` -- the declared type is the type.
//!
//! A PDF is the one exception to the sandbox: a browser's built-in viewer does not
//! start inside a sandboxed document, and a PDF carries no script that runs in this
//! origin. It still gets `nosniff`.
//!
//! Responses that already set a `Content-Security-Policy` of their own (the cover
//! proxy's stricter one) keep it.

use axum::extract::Request;
use axum::http::{header, HeaderValue};
use axum::middleware::Next;
use axum::response::Response;

/// Path prefixes whose responses are someone else's content.
const CONTENT_PREFIXES: &[&str] = &["/book-file/", "/get/", "/data-files/get/", "/legacy/get/", "/get-note-resource/", "/tweak/raw/", "/metadata/cover-proxy"];

/// Whether `path` serves book or user content.
pub fn serves_content(path: &str) -> bool {
    CONTENT_PREFIXES.iter().any(|p| path.starts_with(p))
}

pub async fn sandbox_content(req: Request, next: Next) -> Response {
    let content = serves_content(req.uri().path());
    let mut resp = next.run(req).await;
    if !content {
        return resp;
    }
    let headers = resp.headers_mut();
    headers.entry(header::X_CONTENT_TYPE_OPTIONS).or_insert(HeaderValue::from_static("nosniff"));
    let is_pdf = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).is_some_and(|t| t.trim().to_ascii_lowercase().starts_with("application/pdf"));
    if !is_pdf {
        headers.entry(header::CONTENT_SECURITY_POLICY).or_insert(HeaderValue::from_static("sandbox"));
    }
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_prefixes_cover_what_the_server_hands_back_from_books() {
        for p in ["/book-file/1/EPUB/10/20/OEBPS/a.xhtml", "/get/EPUB/3", "/get/cover/3/default", "/data-files/get/3/a.svg", "/legacy/get/EPUB/3/default/x.epub", "/get-note-resource/sha256/ab/default"] {
            assert!(serves_content(p), "{p}");
        }
        for p in ["/ajax/book/3", "/opds", "/login", "/mobile", "/assets/app.js", "/getting-started"] {
            assert!(!serves_content(p), "{p}");
        }
    }

    async fn headers_of(path: &str, content_type: &'static str, csp: Option<&'static str>) -> axum::http::HeaderMap {
        use axum::routing::get;
        use tower::ServiceExt;
        let page = move || async move {
            let mut r = axum::response::Response::new(axum::body::Body::from("x"));
            r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
            if let Some(c) = csp {
                r.headers_mut().insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(c));
            }
            r
        };
        let app = axum::Router::new().route("/get/{x}", get(page)).route("/ajax/x", get(page)).layer(axum::middleware::from_fn(sandbox_content));
        let req = axum::http::Request::builder().uri(path).body(axum::body::Body::empty()).unwrap();
        app.oneshot(req).await.unwrap().headers().clone()
    }

    #[tokio::test]
    async fn book_content_is_sandboxed_and_not_sniffed() {
        for ct in ["text/html", "image/svg+xml", "application/xhtml+xml", "text/xml"] {
            let h = headers_of("/get/a", ct, None).await;
            assert_eq!(h[header::CONTENT_SECURITY_POLICY], "sandbox", "{ct}");
            assert_eq!(h[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
        }
        // A PDF keeps the browser's viewer; a response with its own policy keeps it.
        let pdf = headers_of("/get/a", "application/pdf", None).await;
        assert!(pdf.get(header::CONTENT_SECURITY_POLICY).is_none());
        assert_eq!(pdf[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
        let own = headers_of("/get/a", "image/png", Some("default-src 'none'; sandbox")).await;
        assert_eq!(own[header::CONTENT_SECURITY_POLICY], "default-src 'none'; sandbox");
        // The API is left alone.
        assert!(headers_of("/ajax/x", "text/html", None).await.get(header::CONTENT_SECURITY_POLICY).is_none());
    }
}
