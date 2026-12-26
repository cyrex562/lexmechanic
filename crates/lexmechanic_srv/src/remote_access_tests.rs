//! End-to-end tests of remote access (T37): login sessions, trusted hosts and
//! proxies, the loopback rule, bans and read-only users, all through the real
//! router.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::body::{to_bytes, Body};
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{header, Request, Response, StatusCode};
use tower::ServiceExt;

use crate::auth::AuthGate;
use crate::opts::ServerOptions;
use crate::users::UserManager;
use crate::AppState;

const TAILNET: &str = "box.tailnet.ts.net";

fn tailnet_opts() -> ServerOptions {
    ServerOptions { trusted_host: vec![TAILNET.to_string()], ..ServerOptions::default() }
}

/// A server with users alice (read-write, "hunter2") and ro (read-only, "swordfish").
fn state_with(opts: ServerOptions) -> (tempfile::TempDir, AppState) {
    let dir = tempfile::tempdir().unwrap();
    let cache = lexmechanic_db::cache::Cache::new(dir.path()).unwrap();
    let users = UserManager::new(&dir.path().join("users.sqlite")).unwrap();
    users.add_user("alice", "hunter2", false).unwrap();
    users.add_user("ro", "swordfish", true).unwrap();
    let (ban_for, ban_after) = crate::trust::ban_policy(&opts);
    let auth = Some(Arc::new(AuthGate::new(users, "Lexmechanic".to_string(), ban_for, ban_after)));
    let state = AppState {
        libraries: None,
        cache: Arc::new(cache),
        opts: Arc::new(opts),
        auth,
        changes: crate::web_socket::new_change_broadcaster(),
        reader_profiles: Arc::new(crate::reader_profiles::ProfileStore::new_in_memory().unwrap()),
        book_cache: Arc::new(crate::books_cache::BookCache::open_temp()),
        jobs: Arc::new(crate::jobs::JobsManager::new(4, std::time::Duration::from_secs(3600))),
        render_jobs: Arc::new(crate::render_endpoints::RenderJobRegistry::new()),
        conversion_jobs: Arc::new(crate::convert::ConversionJobRegistry::new()),
        news_jobs: Arc::new(crate::news::NewsJobRegistry::new()),
        tweak_sessions: Arc::new(crate::tweak::TweakSessionRegistry::new()),
        news_schedules: Arc::new(crate::news_scheduler::NewsScheduleStore::new_in_memory().unwrap()),
        tts_voice: None,
        plugin_store: None,
        plugin_registry: Arc::new(std::sync::Mutex::new(lexmechanic_customize::registry::PluginRegistry::new())),
    };
    (dir, state)
}

/// One request through the router as if it came from TCP peer `peer`.
async fn send(state: &AppState, peer: &str, method: &str, uri: &str, headers: &[(&str, &str)], body: &str) -> Response<Body> {
    let router = crate::router(state.clone()).layer(MockConnectInfo(SocketAddr::new(peer.parse().unwrap(), 40000)));
    let mut req = Request::builder().method(method).uri(uri);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    router.oneshot(req.body(Body::from(body.to_string())).unwrap()).await.unwrap()
}

fn form(username: &str, password: &str, next: &str) -> String {
    format!("username={username}&password={password}&next={}", crate::session_auth::encode_next(next))
}

const FORM: (&str, &str) = ("content-type", "application/x-www-form-urlencoded");

fn set_cookie(resp: &Response<Body>) -> String {
    resp.headers().get_all(header::SET_COOKIE).iter().map(|v| v.to_str().unwrap().to_string()).collect::<Vec<_>>().join("\n")
}

/// `lm_session_<port>=<token>` out of a login response, ready to send back.
fn cookie_pair(resp: &Response<Body>) -> String {
    let all = set_cookie(resp);
    all.split(';').next().unwrap().to_string()
}

async fn text(resp: Response<Body>) -> String {
    String::from_utf8_lossy(&to_bytes(resp.into_body(), usize::MAX).await.unwrap()).into_owned()
}

fn basic(user: &str, pw: &str) -> String {
    crate::session_auth::basic_header(user, pw)
}

async fn login(state: &AppState, peer: &str, headers: &[(&str, &str)], user: &str, pw: &str) -> Response<Body> {
    let mut h = vec![FORM];
    h.extend_from_slice(headers);
    send(state, peer, "POST", "/login", &h, &form(user, pw, "/")).await
}

// ---- sessions -------------------------------------------------------------

#[tokio::test]
async fn login_sets_a_strict_http_only_cookie_and_the_cookie_authenticates() {
    let (_d, state) = state_with(ServerOptions { auth: true, listen_on: Some("127.0.0.1".into()), ..ServerOptions::default() });
    let resp = login(&state, "127.0.0.1", &[], "alice", "hunter2").await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    assert_eq!(resp.headers()[header::LOCATION], "/");
    let cookie = set_cookie(&resp);
    for flag in ["lm_session_8080=", "HttpOnly", "SameSite=Strict", "Path=/"] {
        assert!(cookie.contains(flag), "{cookie}");
    }
    assert!(!cookie.contains("Secure"), "plain http must not get a Secure cookie: {cookie}");

    let pair = cookie_pair(&resp);
    let ok = send(&state, "127.0.0.1", "GET", "/opds", &[("cookie", &pair)], "").await;
    assert_eq!(ok.status(), StatusCode::OK);
    let bad = send(&state, "127.0.0.1", "GET", "/opds", &[("cookie", "lm_session_8080=forged")], "").await;
    assert_eq!(bad.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn the_cookie_is_secure_only_behind_an_https_proxy_we_trust() {
    let (_d, state) = state_with(tailnet_opts());
    let behind_proxy = [("host", TAILNET), ("x-forwarded-proto", "https"), ("x-forwarded-for", "100.64.0.7")];
    let resp = login(&state, "127.0.0.1", &behind_proxy, "alice", "hunter2").await;
    assert!(set_cookie(&resp).contains("; Secure"), "{}", set_cookie(&resp));
    // Over https the cookie is `__Host-` prefixed (a sibling site cannot plant it), and
    // that name is the only one honored there.
    assert!(set_cookie(&resp).starts_with("__Host-lm_session="), "{}", set_cookie(&resp));
    let pair = cookie_pair(&resp);
    let mut authed = behind_proxy.to_vec();
    authed.push(("cookie", pair.as_str()));
    assert_eq!(send(&state, "127.0.0.1", "GET", "/opds", &authed, "").await.status(), StatusCode::OK);
    let plain = pair.replacen("__Host-lm_session", "lm_session_8080", 1);
    let mut planted = behind_proxy.to_vec();
    planted.push(("cookie", plain.as_str()));
    assert_eq!(send(&state, "127.0.0.1", "GET", "/opds", &planted, "").await.status(), StatusCode::UNAUTHORIZED, "a plain-named cookie is not accepted over https");

    // The proxy said http (or nothing): not Secure.
    let resp = login(&state, "127.0.0.1", &[("host", TAILNET), ("x-forwarded-proto", "http")], "alice", "hunter2").await;
    assert!(!set_cookie(&resp).contains("Secure"));
    // Someone who is not a trusted proxy cannot claim https.
    let resp = login(&state, "192.168.1.9", &behind_proxy, "alice", "hunter2").await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    assert!(!set_cookie(&resp).contains("Secure"));
}

#[tokio::test]
async fn a_wrong_password_and_an_unknown_user_get_the_same_generic_answer() {
    let (_d, state) = state_with(ServerOptions { auth: true, listen_on: Some("127.0.0.1".into()), ..ServerOptions::default() });
    let wrong = login(&state, "127.0.0.1", &[], "alice", "nope").await;
    let unknown = login(&state, "127.0.0.1", &[], "mallory", "nope").await;
    assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(unknown.status(), StatusCode::UNAUTHORIZED);
    assert!(set_cookie(&wrong).is_empty() && set_cookie(&unknown).is_empty());
    let (a, b) = (text(wrong).await, text(unknown).await);
    assert_eq!(a, b);
    assert!(a.contains("Incorrect user name or password"));
    assert!(!a.contains("alice"), "the page must not echo the name");
}

#[tokio::test]
async fn json_login_works_and_the_login_page_is_plain_html() {
    let (_d, state) = state_with(tailnet_opts());
    let resp = send(&state, "127.0.0.1", "POST", "/login", &[("host", TAILNET), ("content-type", "application/json")], r#"{"username":"alice","password":"hunter2"}"#).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(set_cookie(&resp).contains("lm_session_8080="));
    let page = send(&state, "127.0.0.1", "GET", "/login?next=%2Fread%2F1", &[("host", TAILNET)], "").await;
    assert_eq!(page.status(), StatusCode::OK);
    let html = text(page).await;
    assert!(html.contains("<form method=\"post\" action=\"/login\">") && html.contains("name=\"password\""));
    assert!(html.contains("value=\"/read/1\""));
    assert!(!html.contains("src=") && !html.contains("<link"), "no external assets");
}

#[tokio::test]
async fn login_is_not_there_when_login_is_off() {
    let (_d, mut state) = state_with(ServerOptions::default());
    state.auth = None;
    assert_eq!(send(&state, "127.0.0.1", "GET", "/login", &[], "").await.status(), StatusCode::NOT_FOUND);
    assert_eq!(login(&state, "127.0.0.1", &[], "alice", "hunter2").await.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_next_that_leaves_the_site_is_ignored() {
    let (_d, state) = state_with(tailnet_opts());
    for evil in ["//evil.example/x", "https://evil.example/", "/\\evil.example"] {
        let resp = send(&state, "127.0.0.1", "POST", "/login", &[FORM, ("host", TAILNET)], &format!("username=alice&password=hunter2&next={}", crate::session_auth::encode_next(evil))).await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER, "{evil}");
        assert_eq!(resp.headers()[header::LOCATION], "/", "{evil}");
    }
    let resp = send(&state, "127.0.0.1", "POST", "/login", &[FORM, ("host", TAILNET)], &form("alice", "hunter2", "/read/12/epub?x=1")).await;
    assert_eq!(resp.headers()[header::LOCATION], "/read/12/epub?x=1");
}

#[tokio::test]
async fn logout_ends_the_session() {
    let (_d, state) = state_with(tailnet_opts());
    let h = [("host", TAILNET)];
    let pair = cookie_pair(&login(&state, "127.0.0.1", &h, "alice", "hunter2").await);
    let authed = [("host", TAILNET), ("cookie", pair.as_str())];
    assert_eq!(send(&state, "127.0.0.1", "GET", "/opds", &authed, "").await.status(), StatusCode::OK);
    let out = send(&state, "127.0.0.1", "POST", "/logout", &authed, "").await;
    assert_eq!(out.status(), StatusCode::SEE_OTHER);
    assert!(set_cookie(&out).contains("Max-Age=0"));
    assert_eq!(send(&state, "127.0.0.1", "GET", "/opds", &authed, "").await.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn changing_a_password_signs_every_session_out() {
    let (_d, state) = state_with(tailnet_opts());
    let h = [("host", TAILNET)];
    let pair = cookie_pair(&login(&state, "127.0.0.1", &h, "alice", "hunter2").await);
    let with = [("host", TAILNET), ("cookie", pair.as_str()), ("content-type", "application/json")];
    let resp = send(&state, "127.0.0.1", "POST", "/users/change-pw", &with, r#"{"oldpw":"hunter2","newpw":"new-password"}"#).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(send(&state, "127.0.0.1", "GET", "/opds", &with, "").await.status(), StatusCode::UNAUTHORIZED);
    // And the new password logs in.
    assert_eq!(login(&state, "127.0.0.1", &h, "alice", "new-password").await.status(), StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn an_expired_session_is_refused() {
    let (_d, state) = state_with(tailnet_opts());
    let gate = state.auth.clone().unwrap();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
    let stale = gate.users.create_session_at("alice", "ua", now - crate::users::SESSION_IDLE_SECS - 100).unwrap();
    let fresh = gate.users.create_session_at("alice", "ua", now - 3600).unwrap();
    let call = |t: &str| {
        let c = format!("lm_session_8080={t}");
        let state = state.clone();
        async move { send(&state, "127.0.0.1", "GET", "/opds", &[("host", TAILNET), ("cookie", c.as_str())], "").await.status() }
    };
    assert_eq!(call(&stale).await, StatusCode::UNAUTHORIZED);
    assert_eq!(call(&fresh).await, StatusCode::OK);
}

// ---- how an unauthenticated request is answered ----------------------------

#[tokio::test]
async fn a_browser_page_goes_to_login_but_api_calls_get_a_quiet_401() {
    let (_d, state) = state_with(tailnet_opts());
    let page = send(&state, "127.0.0.1", "GET", "/mobile?x=1", &[("host", TAILNET), ("accept", "text/html,application/xhtml+xml")], "").await;
    assert_eq!(page.status(), StatusCode::SEE_OTHER);
    assert_eq!(page.headers()[header::LOCATION], "/login?next=/mobile%3Fx%3D1");

    // The app's own fetch: 401, and no Basic challenge (which would pop the native dialog).
    let api = send(&state, "127.0.0.1", "GET", "/ajax/library-info", &[("host", TAILNET), ("accept", "*/*"), ("sec-fetch-mode", "cors"), ("sec-fetch-site", "same-origin")], "").await;
    assert_eq!(api.status(), StatusCode::UNAUTHORIZED);
    assert!(api.headers().get(header::WWW_AUTHENTICATE).is_none());

    // OPDS, and anything that is not a browser (curl, an e-reader), is offered Basic.
    let opds = send(&state, "127.0.0.1", "GET", "/opds", &[("host", TAILNET), ("sec-fetch-mode", "navigate"), ("accept", "text/html")], "").await;
    assert_eq!(opds.status(), StatusCode::UNAUTHORIZED);
    assert!(opds.headers()[header::WWW_AUTHENTICATE].to_str().unwrap().starts_with("Basic"));
    let curl = send(&state, "127.0.0.1", "GET", "/ajax/library-info", &[("host", TAILNET)], "").await;
    assert!(curl.headers().contains_key(header::WWW_AUTHENTICATE));
}

#[tokio::test]
async fn basic_auth_still_works_for_opds_clients() {
    let (_d, state) = state_with(tailnet_opts());
    let ok = send(&state, "127.0.0.1", "GET", "/opds", &[("host", TAILNET), ("authorization", &basic("alice", "hunter2"))], "").await;
    assert_eq!(ok.status(), StatusCode::OK);
    let bad = send(&state, "127.0.0.1", "GET", "/opds", &[("host", TAILNET), ("authorization", &basic("alice", "wrong"))], "").await;
    assert_eq!(bad.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn the_apps_own_files_are_behind_login_too() {
    let static_dir = tempfile::tempdir().unwrap();
    std::fs::write(static_dir.path().join("index.html"), "<html>the app</html>").unwrap();
    let opts = ServerOptions { static_dir: Some(static_dir.path().to_string_lossy().into_owned()), ..tailnet_opts() };
    let (_d, state) = state_with(opts);
    let anon = send(&state, "127.0.0.1", "GET", "/", &[("host", TAILNET), ("accept", "text/html")], "").await;
    assert_eq!(anon.status(), StatusCode::SEE_OTHER, "the index must not be served before login");
    let pair = cookie_pair(&login(&state, "127.0.0.1", &[("host", TAILNET)], "alice", "hunter2").await);
    let page = send(&state, "127.0.0.1", "GET", "/", &[("host", TAILNET), ("accept", "text/html"), ("cookie", &pair)], "").await;
    assert_eq!(page.status(), StatusCode::OK);
    assert!(text(page).await.contains("the app"));
}

// ---- bans and forwarded addresses -----------------------------------------

#[tokio::test]
async fn failed_logins_ban_the_forwarded_address_not_the_proxy() {
    let (_d, state) = state_with(ServerOptions { ban_after: 2, ..tailnet_opts() });
    let gate = state.auth.clone().unwrap();
    let from = |ip: &'static str| [("host", TAILNET), ("x-forwarded-for", ip), ("x-forwarded-proto", "https")];
    for _ in 0..2 {
        assert_eq!(login(&state, "127.0.0.1", &from("100.64.0.7"), "alice", "wrong").await.status(), StatusCode::UNAUTHORIZED);
    }
    assert!(gate.ban_list.is_banned("100.64.0.7"));
    assert!(!gate.ban_list.is_banned("127.0.0.1"), "the proxy itself is not the offender");
    // Banned means banned, even with the right password...
    assert_eq!(login(&state, "127.0.0.1", &from("100.64.0.7"), "alice", "hunter2").await.status(), StatusCode::FORBIDDEN);
    // ...but the owner's other devices are unaffected.
    assert_eq!(login(&state, "127.0.0.1", &from("100.64.0.8"), "alice", "hunter2").await.status(), StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn forwarded_headers_from_an_untrusted_peer_are_ignored() {
    let (_d, state) = state_with(ServerOptions { ban_after: 2, ..tailnet_opts() });
    let gate = state.auth.clone().unwrap();
    // A LAN client claiming to be someone else, to get that address banned (or to dodge its own ban).
    for _ in 0..2 {
        login(&state, "192.168.1.9", &[("host", TAILNET), ("x-forwarded-for", "100.64.0.99")], "alice", "wrong").await;
    }
    assert!(gate.ban_list.is_banned("192.168.1.9"));
    assert!(!gate.ban_list.is_banned("100.64.0.99"));
}

#[tokio::test]
async fn bans_default_on_for_remote_access_and_off_without_it() {
    let (_d, remote) = state_with(tailnet_opts());
    for _ in 0..5 {
        login(&remote, "127.0.0.1", &[("host", TAILNET), ("x-forwarded-for", "100.64.0.7")], "alice", "wrong").await;
    }
    assert!(remote.auth.as_ref().unwrap().ban_list.is_banned("100.64.0.7"));

    let (_d2, local) = state_with(ServerOptions { auth: true, listen_on: Some("127.0.0.1".into()), ..ServerOptions::default() });
    for _ in 0..6 {
        login(&local, "127.0.0.1", &[], "alice", "wrong").await;
    }
    assert!(!local.auth.as_ref().unwrap().ban_list.is_banned("127.0.0.1"));
}

// ---- the loopback rule ----------------------------------------------------

#[tokio::test]
async fn a_loopback_peer_with_the_trusted_host_must_log_in() {
    // This is `tailscale serve`: every remote request arrives from 127.0.0.1.
    // `local_owner` is on, as it is in the desktop app: it must not help.
    let (_d, state) = state_with(ServerOptions { local_owner: true, ..tailnet_opts() });
    let remote = [("host", TAILNET), ("x-forwarded-for", "100.64.0.7"), ("x-forwarded-proto", "https")];
    assert_eq!(send(&state, "127.0.0.1", "GET", "/opds", &remote, "").await.status(), StatusCode::UNAUTHORIZED);
    let mut page = remote.to_vec();
    page.push(("accept", "text/html"));
    assert_eq!(send(&state, "127.0.0.1", "GET", "/mobile", &page, "").await.status(), StatusCode::SEE_OTHER);
    // The same without the forwarding headers (a proxy that sets only Host).
    assert_eq!(send(&state, "127.0.0.1", "GET", "/opds", &[("host", TAILNET)], "").await.status(), StatusCode::UNAUTHORIZED);
    // And with the port a proxy on another port would send.
    assert_eq!(send(&state, "127.0.0.1", "GET", "/opds", &[("host", "box.tailnet.ts.net:8443")], "").await.status(), StatusCode::UNAUTHORIZED);

    let pair = cookie_pair(&login(&state, "127.0.0.1", &remote, "alice", "hunter2").await);
    let mut with = remote.to_vec();
    with.push(("cookie", pair.as_str()));
    assert_eq!(send(&state, "127.0.0.1", "GET", "/opds", &with, "").await.status(), StatusCode::OK);
}

const SECRET: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

/// What the desktop app runs: `--local-owner` and the per-launch secret.
fn owner_opts() -> ServerOptions {
    ServerOptions { local_owner: true, owner_secret: crate::opts::OwnerSecret::new(SECRET.to_string()), port: 8080, ..tailnet_opts() }
}

/// The window's cookie, obtained the way the app does: opening `/owner-login`.
async fn owner_cookie(state: &AppState) -> String {
    let resp = send(state, "127.0.0.1", "GET", &format!("/owner-login?token={SECRET}&next=/mobile"), &[("host", "127.0.0.1:8080")], "").await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER, "{}", set_cookie(&resp));
    assert_eq!(resp.headers()[header::LOCATION], "/mobile");
    cookie_pair(&resp)
}

#[tokio::test]
async fn the_desktop_window_needs_no_login_even_with_remote_access_on() {
    let (_d, state) = state_with(owner_opts());
    // Before the window has been given its cookie it is nobody, whatever it names.
    assert_eq!(send(&state, "127.0.0.1", "GET", "/opds", &[("host", "127.0.0.1:8080")], "").await.status(), StatusCode::UNAUTHORIZED);

    let resp = send(&state, "127.0.0.1", "GET", &format!("/owner-login?token={SECRET}&next=/mobile"), &[("host", "127.0.0.1:8080")], "").await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let set = set_cookie(&resp);
    for flag in ["lm_owner_8080=", "HttpOnly", "SameSite=Strict", "Path=/"] {
        assert!(set.contains(flag), "{set}");
    }
    assert!(!set.contains(SECRET), "the cookie holds a digest, not the secret");
    let pair = cookie_pair(&resp);

    let desktop = [("host", "127.0.0.1:8080"), ("cookie", pair.as_str())];
    assert_eq!(send(&state, "127.0.0.1", "GET", "/opds", &desktop, "").await.status(), StatusCode::OK);
    let tauri_post = [("host", "127.0.0.1:8080"), ("origin", "tauri://localhost"), ("content-type", "application/json"), ("cookie", pair.as_str())];
    let resp = send(&state, "127.0.0.1", "POST", "/ajax/session-data", &tauri_post, "{}").await;
    assert_ne!(resp.status(), StatusCode::UNAUTHORIZED);
    assert_ne!(resp.status(), StatusCode::FORBIDDEN);
    assert_eq!(send(&state, "::1", "GET", "/opds", &[("host", "localhost:8080"), ("cookie", pair.as_str())], "").await.status(), StatusCode::OK);

    // The window is not a user: the user menu has nobody to show.
    let info = send(&state, "127.0.0.1", "GET", "/ajax/library-info", &desktop, "").await;
    let body: serde_json::Value = serde_json::from_str(&text(info).await).unwrap();
    assert!(body["user"].is_null());
    assert!(!body["library_path"].as_str().unwrap().is_empty(), "the desktop app still learns the library path");

    // The app's own HTTP client has no cookie jar: it sends the secret as a header.
    assert_eq!(send(&state, "127.0.0.1", "GET", "/opds", &[("host", "127.0.0.1:8080"), ("x-lexmechanic-owner", SECRET)], "").await.status(), StatusCode::OK);
    assert_eq!(send(&state, "127.0.0.1", "GET", "/opds", &[("x-lexmechanic-owner", "wrong")], "").await.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn dns_rebinding_does_not_make_a_web_page_the_owner() {
    let (_d, state) = state_with(owner_opts());
    // A page whose name was rebound to 127.0.0.1 reaches the server from loopback with its own
    // Host. None of these may be the owner; the old rule would have waved `127.` names through.
    for host in ["127.attacker.example:8080", "127.0.0.1.attacker.example", "evil.localhost:8080", "attacker.example:8080"] {
        let resp = send(&state, "127.0.0.1", "GET", "/opds", &[("host", host)], "").await;
        assert!(matches!(resp.status(), StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN), "{host}: {}", resp.status());
    }
    // And a real loopback Host without the secret is still nobody.
    assert_eq!(send(&state, "127.0.0.1", "GET", "/opds", &[("host", "127.0.0.1:8080")], "").await.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(send(&state, "127.0.0.1", "GET", "/opds", &[("host", "localhost:8080")], "").await.status(), StatusCode::UNAUTHORIZED);
    // Even with the guard's loopback test narrowed, a rebound name is refused when auth is off too.
    let (_d2, open) = state_with(ServerOptions::default());
    let mut no_auth = open.clone();
    no_auth.auth = None;
    assert_eq!(send(&no_auth, "127.0.0.1", "GET", "/opds", &[("host", "127.attacker.example:8080")], "").await.status(), StatusCode::FORBIDDEN);
    assert_eq!(send(&no_auth, "127.0.0.1", "GET", "/opds", &[("host", "127.0.0.1:8080")], "").await.status(), StatusCode::OK);
}

#[tokio::test]
async fn the_owner_token_works_once_from_loopback_only_and_only_when_right() {
    let (_d, state) = state_with(owner_opts());
    let host = ("host", "127.0.0.1:8080");
    for bad in ["wrong", "", &SECRET[..40]] {
        let resp = send(&state, "127.0.0.1", "GET", &format!("/owner-login?token={bad}"), &[host], "").await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "token {bad:?}");
        assert!(set_cookie(&resp).is_empty());
    }
    // From the network, or through a proxy, even the right token is refused (and not spent).
    let uri = format!("/owner-login?token={SECRET}");
    assert_eq!(send(&state, "192.168.1.9", "GET", &uri, &[host], "").await.status(), StatusCode::FORBIDDEN);
    assert_eq!(send(&state, "127.0.0.1", "GET", &uri, &[("host", TAILNET), ("x-forwarded-for", "100.64.0.7")], "").await.status(), StatusCode::FORBIDDEN);
    // The first use works; a replay does not.
    assert_eq!(send(&state, "127.0.0.1", "GET", &uri, &[host], "").await.status(), StatusCode::SEE_OTHER);
    assert_eq!(send(&state, "127.0.0.1", "GET", &uri, &[host], "").await.status(), StatusCode::FORBIDDEN);
    // `next` cannot send the window anywhere else.
    let (_d2, fresh) = state_with(owner_opts());
    let resp = send(&fresh, "127.0.0.1", "GET", &format!("/owner-login?token={SECRET}&next=//evil.example"), &[host], "").await;
    assert_eq!(resp.headers()[header::LOCATION], "/");
}

#[tokio::test]
async fn the_owner_cookie_does_not_help_through_a_proxy_and_there_is_no_owner_without_a_secret() {
    let (_d, state) = state_with(owner_opts());
    let pair = owner_cookie(&state).await;
    let through_proxy = [("host", TAILNET), ("x-forwarded-for", "100.64.0.7"), ("cookie", pair.as_str())];
    assert_eq!(send(&state, "127.0.0.1", "GET", "/opds", &through_proxy, "").await.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(send(&state, "192.168.1.9", "GET", "/opds", &[("cookie", pair.as_str())], "").await.status(), StatusCode::UNAUTHORIZED);

    // `--local-owner` with no secret in the environment: nobody is the owner.
    let (_d2, no_secret) = state_with(ServerOptions { local_owner: true, owner_secret: None, ..tailnet_opts() });
    assert_eq!(send(&no_secret, "127.0.0.1", "GET", "/opds", &[("host", "127.0.0.1:8080"), ("x-lexmechanic-owner", SECRET)], "").await.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(send(&no_secret, "127.0.0.1", "GET", &format!("/owner-login?token={SECRET}"), &[("host", "127.0.0.1:8080")], "").await.status(), StatusCode::FORBIDDEN);
    // A headless server on loopback with --auth: curl from the same machine logs in like anyone.
    let (_d3, headless) = state_with(ServerOptions { auth: true, listen_on: Some("127.0.0.1".into()), ..ServerOptions::default() });
    assert_eq!(send(&headless, "127.0.0.1", "GET", "/opds", &[("host", "127.0.0.1:8080")], "").await.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn the_owner_does_not_see_the_users_library_path_when_signed_in_remotely() {
    let (_d, state) = state_with(tailnet_opts());
    let resp = send(&state, "127.0.0.1", "GET", "/ajax/library-info", &[("host", TAILNET), ("authorization", &basic("alice", "hunter2"))], "").await;
    let body: serde_json::Value = serde_json::from_str(&text(resp).await).unwrap();
    assert_eq!(body["library_path"], "", "a network user is not told where the library is on the server's disk");
    assert_eq!(body["user"]["name"], "alice");
}

#[tokio::test]
async fn the_guard_still_refuses_foreign_hosts_and_cross_site_posts() {
    let (_d, state) = state_with(tailnet_opts());
    assert_eq!(send(&state, "127.0.0.1", "GET", "/login", &[("host", "evil.example")], "").await.status(), StatusCode::FORBIDDEN);
    let cross = send(&state, "127.0.0.1", "POST", "/login", &[FORM, ("host", TAILNET), ("origin", "https://evil.example")], &form("alice", "hunter2", "/")).await;
    assert_eq!(cross.status(), StatusCode::FORBIDDEN);
    let same = send(&state, "127.0.0.1", "POST", "/login", &[FORM, ("host", TAILNET), ("origin", &format!("https://{TAILNET}"))], &form("alice", "hunter2", "/")).await;
    assert_eq!(same.status(), StatusCode::SEE_OTHER);
}

// ---- read-only users ------------------------------------------------------

#[tokio::test]
async fn a_read_only_user_can_read_and_cannot_write() {
    let (_d, state) = state_with(tailnet_opts());
    let ro_auth = basic("ro", "swordfish");
    let ro = |extra: &[(&'static str, &'static str)]| {
        let mut h = vec![("host", TAILNET), ("authorization", ro_auth.as_str())];
        h.extend_from_slice(extra);
        h
    };
    let json = [("content-type", "application/json")];
    // A write: refused before the handler runs.
    let resp = send(&state, "127.0.0.1", "POST", "/cdb/set-fields/1/default", &ro(&json), r#"{"changes":{"title":"x"}}"#).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert!(text(resp).await.contains("read-only"));
    assert_eq!(send(&state, "127.0.0.1", "POST", "/trash/empty/default", &ro(&[]), "").await.status(), StatusCode::FORBIDDEN);
    assert_eq!(send(&state, "127.0.0.1", "PUT", "/naming/default", &ro(&json), "{}").await.status(), StatusCode::FORBIDDEN);
    // A read that happens to be a POST gets to its handler (which may say what it likes, but not 401/403).
    let resp = send(&state, "127.0.0.1", "POST", "/metadata/search", &ro(&json), "{}").await;
    assert!(resp.status() != StatusCode::FORBIDDEN && resp.status() != StatusCode::UNAUTHORIZED, "{}", resp.status());
    assert_eq!(send(&state, "127.0.0.1", "GET", "/opds", &ro(&[]), "").await.status(), StatusCode::OK);
    // Writes that used to hide behind GET/HEAD: refused whatever the method.
    for (method, uri) in [
        ("GET", "/cdb/cmd/remove/0"),
        ("HEAD", "/cdb/cmd/remove/0"),
        ("GET", "/conversion/start/1"),
        ("GET", "/conversion/status/abc?abort_job=1"),
        ("HEAD", "/conversion/status/abc"),
        ("GET", "/news/status/abc"),
        ("POST", "/news/status/abc"),
        ("POST", "/plugins/inspect"),
        ("GET", "/metadata/cover-proxy?url=http://example.com/c.jpg"),
        ("HEAD", "/metadata/cover-proxy?url=http://example.com/c.jpg"),
        ("GET", "/fs/roots"),
        ("GET", "/fs/list"),
    ] {
        let resp = send(&state, "127.0.0.1", method, uri, &ro(&json), r#"{"cmd":"remove","args":[[1]]}"#).await;
        let want_forbidden = !matches!(uri, "/cdb/cmd/remove/0" | "/conversion/start/1") || method == "POST";
        if want_forbidden {
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{method} {uri}");
        } else {
            // Not routable for GET at all any more: 405, not a handler that ran.
            assert!(resp.status() == StatusCode::METHOD_NOT_ALLOWED || resp.status() == StatusCode::FORBIDDEN, "{method} {uri}: {}", resp.status());
        }
    }
    // Their own state is theirs to save.
    let resp = send(&state, "127.0.0.1", "POST", "/ajax/session-data", &ro(&json), "{}").await;
    assert_eq!(resp.status(), StatusCode::OK);

    // The same call from a read-write user is not refused.
    let alice_auth = basic("alice", "hunter2");
    let alice = [("host", TAILNET), ("authorization", alice_auth.as_str()), ("content-type", "application/json")];
    let resp = send(&state, "127.0.0.1", "POST", "/cdb/set-fields/1/default", &alice, r#"{"changes":{"title":"x"}}"#).await;
    assert_ne!(resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn the_user_menu_data_is_in_library_info() {
    let (_d, state) = state_with(tailnet_opts());
    let pair = cookie_pair(&login(&state, "127.0.0.1", &[("host", TAILNET)], "ro", "swordfish").await);
    let resp = send(&state, "127.0.0.1", "GET", "/ajax/library-info", &[("host", TAILNET), ("cookie", &pair)], "").await;
    let body: serde_json::Value = serde_json::from_str(&text(resp).await).unwrap();
    assert_eq!(body["user"], serde_json::json!({ "name": "ro", "readonly": true }));
    assert_eq!(body["can_browse_fs"], false);
}

#[tokio::test]
async fn can_browse_fs_is_true_only_for_write_users_when_roots_are_configured() {
    let root = tempfile::tempdir().unwrap();
    let mut opts = tailnet_opts();
    opts.browse_root = vec![root.path().to_string_lossy().into_owned()];
    let (_d, state) = state_with(opts);

    let alice_pair = cookie_pair(&login(&state, "127.0.0.1", &[("host", TAILNET)], "alice", "hunter2").await);
    let resp = send(&state, "127.0.0.1", "GET", "/ajax/library-info", &[("host", TAILNET), ("cookie", &alice_pair)], "").await;
    let body: serde_json::Value = serde_json::from_str(&text(resp).await).unwrap();
    assert_eq!(body["can_browse_fs"], true);
    assert_eq!(send(&state, "127.0.0.1", "GET", "/fs/roots", &[("host", TAILNET), ("cookie", &alice_pair)], "").await.status(), StatusCode::OK);

    let ro_pair = cookie_pair(&login(&state, "127.0.0.1", &[("host", TAILNET)], "ro", "swordfish").await);
    let resp = send(&state, "127.0.0.1", "GET", "/ajax/library-info", &[("host", TAILNET), ("cookie", &ro_pair)], "").await;
    let body: serde_json::Value = serde_json::from_str(&text(resp).await).unwrap();
    assert_eq!(body["can_browse_fs"], false);
    assert_eq!(send(&state, "127.0.0.1", "GET", "/fs/roots", &[("host", TAILNET), ("cookie", &ro_pair)], "").await.status(), StatusCode::FORBIDDEN);
}

// ---- startup ---------------------------------------------------------------

#[test]
fn startup_refuses_remote_access_with_no_users() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("users.sqlite");
    let expect_refusal = |opts: &ServerOptions, needle: &str| {
        let err = crate::auth::build_gate(opts, &db).err().unwrap_or_else(|| panic!("should refuse: {opts:?}")).to_string();
        assert!(err.contains(needle) && err.contains("users add"), "{err}");
    };
    expect_refusal(&tailnet_opts(), "trusted host");
    expect_refusal(&ServerOptions { listen_on: Some("0.0.0.0".into()), ..ServerOptions::default() }, "0.0.0.0");
    expect_refusal(&ServerOptions { auth: true, ..ServerOptions::default() }, "listens on");

    // A purely local server needs none.
    assert!(crate::auth::build_gate(&ServerOptions::default(), &db).unwrap().is_none());
    assert!(crate::auth::build_gate(&ServerOptions { listen_on: Some("127.0.0.1".into()), ..ServerOptions::default() }, &db).unwrap().is_none());

    // With a user, it starts, with the gate on and bans defaulted.
    UserManager::new(&db).unwrap().add_user("alice", "hunter2", false).unwrap();
    assert!(crate::auth::build_gate(&tailnet_opts(), &db).unwrap().is_some());
}

#[test]
fn startup_rejects_a_trusted_host_or_proxy_that_cannot_be_one() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("users.sqlite");
    UserManager::new(&db).unwrap().add_user("alice", "hunter2", false).unwrap();
    for host in ["localhost", "127.0.0.1", "", "a b"] {
        let opts = ServerOptions { trusted_host: vec![host.to_string()], ..ServerOptions::default() };
        assert!(crate::auth::build_gate(&opts, &db).is_err(), "{host:?}");
    }
    let opts = ServerOptions { trusted_proxy: vec!["not-an-ip".to_string()], ..tailnet_opts() };
    assert!(crate::auth::build_gate(&opts, &db).is_err());
}
