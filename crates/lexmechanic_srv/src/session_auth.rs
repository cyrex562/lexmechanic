//! Browser login: `GET`/`POST /login`, `POST /logout`, and the session cookie.
//!
//! HTTP Basic is a poor way to sign in from a browser: no sign-out, a native
//! dialog for every API call that fails, and the password re-sent with every
//! request. So a browser logs in once here, receives a random token in an
//! `HttpOnly; SameSite=Strict` cookie, and the server keeps only that token's
//! SHA-256 (`users::UserManager::create_session`). Basic still works beside it
//! -- OPDS e-readers and calibre-compatible tools cannot use a cookie -- see
//! [`crate::auth::require_auth`].
//!
//! `/login` is a route of its own and not part of the single-page app, so it
//! works before the app has loaded, with no external assets.
//!
//! Neither handler logs a password, a token or a cookie.

use std::net::SocketAddr;

use axum::body::Bytes;
use axum::extract::{ConnectInfo, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::Engine;

use crate::trust;
use crate::AppState;

/// The session cookie's name.
pub const COOKIE_NAME: &str = "lm_session";

/// How long the browser keeps the cookie. The server's own limit is 30 days
/// *idle*, which is what actually ends a session; this only lets the browser
/// remember it across restarts.
const COOKIE_MAX_AGE_SECS: i64 = 30 * 24 * 60 * 60;

/// The session token in a request's `Cookie` header, if any.
pub fn cookie_token(headers: &HeaderMap) -> Option<&str> {
    for value in headers.get_all(header::COOKIE) {
        let Ok(value) = value.to_str() else { continue };
        for pair in value.split(';') {
            if let Some((name, token)) = pair.trim().split_once('=') {
                if name == COOKIE_NAME && !token.is_empty() {
                    return Some(token);
                }
            }
        }
    }
    None
}

/// A `Set-Cookie` value for a new session. `Secure` only when the browser
/// reached us over HTTPS (see [`trust::Client::https`]): a `Secure` cookie on a
/// plain-http LAN address would never be sent back and login would loop.
pub fn session_cookie(token: &str, secure: bool) -> String {
    format!("{COOKIE_NAME}={token}; HttpOnly; SameSite=Strict; Path=/; Max-Age={COOKIE_MAX_AGE_SECS}{}", if secure { "; Secure" } else { "" })
}

/// A `Set-Cookie` value that removes the cookie.
pub fn clearing_cookie(secure: bool) -> String {
    format!("{COOKIE_NAME}=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0{}", if secure { "; Secure" } else { "" })
}

/// Where to go after login: `next` if it is a path on this site, else `/`.
///
/// Anything that a browser could resolve to another site is refused:
/// `//evil.example`, `/\evil.example`, `https://evil.example`, a
/// scheme-relative or backslashed path, and control characters (a CR/LF would
/// split the `Location` header).
pub fn safe_next(next: &str) -> String {
    let next = next.trim();
    let ok = next.starts_with('/')
        && !next.starts_with("//")
        && !next.contains('\\')
        && !next.chars().any(|c| c.is_control())
        // Back to the login page would be a loop, not a destination.
        && next != "/login"
        && !next.starts_with("/login?");
    if ok { next.to_string() } else { "/".to_string() }
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#39;")
}

/// The login page. Self-contained (inline style, no script, no external
/// asset), so it renders before the app exists and cannot be broken by it.
/// A plain form post, so it works in a browser with scripting off.
pub fn login_page(next: &str, error: Option<&str>) -> String {
    let error = error.map(|e| format!("<p class=\"error\" role=\"alert\">{}</p>", html_escape(e))).unwrap_or_default();
    format!(
        r##"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="robots" content="noindex">
<title>Sign in - Lexmechanic</title>
<style>
:root {{ color-scheme: dark; }}
body {{ margin: 0; min-height: 100vh; display: flex; align-items: center; justify-content: center; background: #2f2f33; color: #e8e8ec; font: 13px/1.4 Tahoma, "Segoe UI", Verdana, sans-serif; }}
main {{ width: 300px; background: #2f2f33; border: 1px solid #6a6a73; box-shadow: 0 0 0 1px #111114; }}
h1 {{ margin: 0; padding: 6px 10px; font-size: 13px; background: #0a246a; color: #fff; }}
form {{ padding: 14px; display: grid; gap: 10px; }}
label {{ display: grid; gap: 3px; color: #b4b4bc; }}
input {{ font: inherit; padding: 4px 6px; background: #1b1b1e; color: #e8e8ec; border: 1px solid #6a6a73; }}
input:focus {{ outline: 1px solid #7cb0ff; }}
button {{ font: inherit; padding: 4px 12px; background: #3b3b42; color: #e8e8ec; border: 1px solid #6a6a73; cursor: pointer; justify-self: end; }}
button:hover {{ background: #45454d; }}
.error {{ margin: 0; padding: 6px 8px; background: #3a1d1d; border: 1px solid #8a3a3a; color: #ffb4b4; }}
</style>
</head>
<body>
<main>
<h1>Lexmechanic</h1>
<form method="post" action="/login">
{error}
<label>User name<input name="username" autocomplete="username" autocapitalize="none" autofocus required></label>
<label>Password<input name="password" type="password" autocomplete="current-password" required></label>
<input type="hidden" name="next" value="{next}">
<button type="submit">Sign in</button>
</form>
</main>
</body>
</html>
"##,
        next = html_escape(&safe_next(next)),
    )
}

fn html(status: StatusCode, body: String) -> Response {
    (status, [(header::CONTENT_TYPE, "text/html; charset=utf-8"), (header::CACHE_CONTROL, "no-store")], body).into_response()
}

fn see_other(location: &str) -> Response {
    let mut resp = StatusCode::SEE_OTHER.into_response();
    if let Ok(v) = HeaderValue::from_str(location) {
        resp.headers_mut().insert(header::LOCATION, v);
    }
    resp
}

/// `GET /login`.
pub async fn login_form(State(state): State<AppState>, Query(q): Query<std::collections::HashMap<String, String>>) -> Response {
    if state.auth.is_none() {
        return (StatusCode::NOT_FOUND, "Login is not enabled on this server").into_response();
    }
    html(StatusCode::OK, login_page(q.get("next").map(String::as_str).unwrap_or("/"), None))
}

/// What a login request carries, from either a form or a JSON body.
struct Credentials {
    username: String,
    password: String,
    next: String,
    json: bool,
}

fn parse_credentials(headers: &HeaderMap, body: &Bytes) -> Option<Credentials> {
    let content_type = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").to_ascii_lowercase();
    if content_type.starts_with("application/json") {
        let v: serde_json::Value = serde_json::from_slice(body).ok()?;
        let field = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
        return Some(Credentials { username: field("username"), password: field("password"), next: field("next"), json: true });
    }
    let mut c = Credentials { username: String::new(), password: String::new(), next: String::new(), json: false };
    for (k, v) in url::form_urlencoded::parse(body) {
        match k.as_ref() {
            "username" => c.username = v.into_owned(),
            "password" => c.password = v.into_owned(),
            "next" => c.next = v.into_owned(),
            _ => {}
        }
    }
    Some(c)
}

fn failure(creds: &Credentials, status: StatusCode, message: &str) -> Response {
    if creds.json {
        (status, [(header::CACHE_CONTROL, "no-store")], axum::Json(serde_json::json!({ "ok": false, "error": message }))).into_response()
    } else {
        html(status, login_page(&creds.next, Some(message)))
    }
}

/// `POST /login`. A form (`username`, `password`, optional `next`) or JSON
/// `{username, password}`. A wrong user name and a wrong password get the same
/// answer, in the same time (see `UserManager::verify`).
pub async fn login(State(state): State<AppState>, ConnectInfo(peer): ConnectInfo<SocketAddr>, headers: HeaderMap, body: Bytes) -> Response {
    let Some(gate) = state.auth.clone() else {
        return (StatusCode::NOT_FOUND, "Login is not enabled on this server").into_response();
    };
    let Some(creds) = parse_credentials(&headers, &body) else {
        return (StatusCode::BAD_REQUEST, "Malformed login request").into_response();
    };
    let client = trust::client_info(&state.opts, peer.ip(), &headers);
    let ban_key = client.ip.to_string();
    if gate.ban_list.is_banned(&ban_key) {
        return failure(&creds, StatusCode::FORBIDDEN, "Too many failed attempts. Try again later.");
    }

    let (username, password) = (creds.username.clone(), creds.password.clone());
    let verify_gate = gate.clone();
    // argon2 is deliberately slow: off the async workers.
    let ok = tokio::task::spawn_blocking(move || verify_gate.users.verify(&username, &password)).await.unwrap_or(false);
    if !ok {
        gate.ban_list.failed(&ban_key);
        return failure(&creds, StatusCode::UNAUTHORIZED, "Incorrect user name or password.");
    }

    let user_agent = headers.get(header::USER_AGENT).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let token = match gate.users.create_session(&creds.username, &user_agent) {
        Ok(t) => t,
        Err(_) => return failure(&creds, StatusCode::INTERNAL_SERVER_ERROR, "Could not start a session."),
    };
    let next = safe_next(&creds.next);
    let mut resp = if creds.json { axum::Json(serde_json::json!({ "ok": true, "next": next })).into_response() } else { see_other(&next) };
    if let Ok(v) = HeaderValue::from_str(&session_cookie(&token, client.https)) {
        resp.headers_mut().append(header::SET_COOKIE, v);
    }
    resp.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

/// `POST /logout`: ends this browser's session and clears the cookie.
pub async fn logout(State(state): State<AppState>, ConnectInfo(peer): ConnectInfo<SocketAddr>, headers: HeaderMap) -> Response {
    let Some(gate) = &state.auth else {
        return (StatusCode::NOT_FOUND, "Login is not enabled on this server").into_response();
    };
    if let Some(token) = cookie_token(&headers) {
        gate.users.delete_session(token);
    }
    let secure = trust::client_info(&state.opts, peer.ip(), &headers).https;
    let mut resp = see_other("/login");
    if let Ok(v) = HeaderValue::from_str(&clearing_cookie(secure)) {
        resp.headers_mut().append(header::SET_COOKIE, v);
    }
    resp
}

/// Percent-encodes a path-and-query for the `next` parameter.
pub fn encode_next(path_and_query: &str) -> String {
    let mut out = String::new();
    for b in path_and_query.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'/') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Not part of any API: lets tests and `curl` users build a Basic header.
#[allow(dead_code)]
pub fn basic_header(username: &str, password: &str) -> String {
    format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{username}:{password}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_must_be_a_path_on_this_site() {
        assert_eq!(safe_next("/"), "/");
        assert_eq!(safe_next("/read/12/epub?x=1#top"), "/read/12/epub?x=1#top");
        for bad in ["//evil.example", "/\\evil.example", "https://evil.example/", "http://evil.example", "evil.example", "javascript:alert(1)", "", "/a\r\nSet-Cookie: x=1", "/a\\b", "/login", "/login?next=/"] {
            assert_eq!(safe_next(bad), "/", "{bad:?}");
        }
    }

    #[test]
    fn the_cookie_has_the_flags_that_matter() {
        let plain = session_cookie("tok", false);
        assert!(plain.starts_with("lm_session=tok;"));
        for flag in ["HttpOnly", "SameSite=Strict", "Path=/"] {
            assert!(plain.contains(flag), "{plain}");
        }
        assert!(!plain.contains("Secure"));
        assert!(session_cookie("tok", true).contains("; Secure"));
        assert!(clearing_cookie(false).contains("Max-Age=0"));
    }

    #[test]
    fn the_token_is_found_among_other_cookies() {
        let mut h = HeaderMap::new();
        h.insert(header::COOKIE, "theme=dark; lm_session=abc123; other=1".parse().unwrap());
        assert_eq!(cookie_token(&h), Some("abc123"));
        h.insert(header::COOKIE, "lm_session=; x=y".parse().unwrap());
        assert_eq!(cookie_token(&h), None);
        assert_eq!(cookie_token(&HeaderMap::new()), None);
    }

    #[test]
    fn the_login_page_escapes_what_it_echoes() {
        let page = login_page("/\"><script>alert(1)</script>", Some("<b>oops</b>"));
        assert!(!page.contains("<script>"));
        assert!(!page.contains("<b>oops"));
        assert!(page.contains("&lt;b&gt;oops"));
        // An unsafe `next` is replaced, not echoed.
        assert!(login_page("//evil.example", None).contains("value=\"/\""));
        assert!(!login_page("/", None).contains("http"), "no external assets");
    }

    #[test]
    fn next_survives_encoding_into_a_query() {
        assert_eq!(encode_next("/read/1?a=b&c=d"), "/read/1%3Fa%3Db%26c%3Dd");
    }
}
