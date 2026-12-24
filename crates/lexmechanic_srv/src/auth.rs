//! Port of a subset of `calibre.srv.auth` -- authentication for the content
//! server -- plus the browser login sessions added for remote access (T37).
//!
//! # Two ways in
//!
//! - **A session cookie**, set by `POST /login` (see [`crate::session_auth`]).
//!   This is what a browser uses.
//! - **HTTP Basic**, on any request. OPDS e-readers and calibre-compatible
//!   tools cannot hold a cookie, so this keeps working exactly as before.
//!
//! There is no HTTP Digest. Upstream defaults to it so that passwords never
//! cross the wire; it needs the plaintext password on the server, which this
//! port does not keep (see [`crate::users`]). Credentials are therefore only as
//! private as the transport: use it over Tailscale/HTTPS, or a LAN you trust --
//! the same advice upstream gives for its own Basic mode.
//!
//! # Who must log in
//!
//! Everyone, except the **local owner** when `--local-owner` is on (the desktop
//! app): a request from this machine that carries the per-launch owner secret.
//! A request that arrived through a trusted proxy from loopback --
//! `tailscale serve` -- has no secret and is *not* the local owner, and neither
//! is a web page that rebound its name to 127.0.0.1. See [`crate::trust`] for
//! the whole rule.
//!
//! # Not ported
//!
//! The Android-cookie workaround (downloads on Android hand off to a
//! separate process that can't carry HTTP Auth headers, so upstream
//! issues a signed cookie for `/get` requests instead; the login cookie now
//! covers that case for browsers) and per-user library restrictions (the
//! `restriction` column is not enforced; see `users`) are deferred.

use std::net::SocketAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::extract::{ConnectInfo, Request, State};
use axum::http::{header, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use base64::Engine;
use indexmap::IndexMap;

use crate::session_auth;
use crate::trust;
use crate::users::UserManager;
use crate::AppState;

/// Port of `BanList`: temporarily bans a key (here, the remote IP) after
/// repeated authentication failures. Disabled entirely (matching
/// upstream's own `if not self.interval or not self.max_failures_before_ban`
/// short-circuit) when either `ban_time_in_minutes` or
/// `max_failures_before_ban` is zero -- [`crate::opts::ServerOptions`]'s
/// own `ban_for`/`ban_after` default to unset/`5`: banning is off for a
/// server only this machine can reach, matching upstream, and on (10 minutes)
/// once it is reachable remotely (see [`crate::trust::ban_policy`]).
pub struct BanList {
    interval: Duration,
    max_failures: u32,
    items: Option<Mutex<IndexMap<String, (Instant, u32)>>>,
}

impl BanList {
    pub fn new(ban_time_in_minutes: i64, max_failures_before_ban: i64) -> BanList {
        let interval = Duration::from_secs((ban_time_in_minutes.max(0) as u64) * 60);
        let max_failures = max_failures_before_ban.max(0) as u32;
        let items = if interval.is_zero() || max_failures == 0 { None } else { Some(Mutex::new(IndexMap::new())) };
        BanList { interval, max_failures, items }
    }

    /// Port of `is_banned`.
    pub fn is_banned(&self, key: &str) -> bool {
        let Some(items) = &self.items else { return false };
        let items = items.lock().unwrap();
        let Some(&(previous_fail, fail_count)) = items.get(key) else { return false };
        if fail_count < self.max_failures {
            return false;
        }
        previous_fail.elapsed() < self.interval
    }

    /// Port of `failed`: records a failed attempt for `key`, and prunes
    /// entries older than `interval` from the front (matching
    /// upstream's own `for old in reversed(self.items): ... else: break`
    /// early-stop, relying on insertion order approximating recency).
    pub fn failed(&self, key: &str) {
        let Some(items) = &self.items else { return };
        let mut items = items.lock().unwrap();
        let fail_count = items.shift_remove(key).map(|(_, c)| c).unwrap_or(0);
        let now = Instant::now();
        items.insert(key.to_string(), (now, fail_count + 1));
        // Oldest first: entries are kept in order of their last failure, so the
        // expired ones are all at the front. (Upstream walks from the newest, which
        // stops at once and never removes anything.)
        while let Some((_, &(previous_fail, _))) = items.first() {
            if now.duration_since(previous_fail) > self.interval {
                items.shift_remove_index(0);
            } else {
                break;
            }
        }
        // And a ceiling, so a flood of distinct addresses cannot grow it without end.
        while items.len() > MAX_BAN_ENTRIES {
            items.shift_remove_index(0);
        }
    }

    /// Forgets `key`'s failures: it just proved a real credential.
    pub fn clear(&self, key: &str) {
        if let Some(items) = &self.items {
            items.lock().unwrap().shift_remove(key);
        }
    }

    /// How many addresses are being tracked.
    pub fn len(&self) -> usize {
        self.items.as_ref().map(|i| i.lock().unwrap().len()).unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// The most addresses the ban list remembers.
const MAX_BAN_ENTRIES: usize = 10_000;

/// Port of the Basic-auth-relevant slice of `AuthController`, plus the pieces
/// that make password checks safe to expose: a ceiling on concurrent argon2 runs
/// and a short memory of credentials that just verified.
pub struct AuthGate {
    pub users: UserManager,
    pub realm: String,
    pub ban_list: BanList,
    /// argon2 uses ~19 MiB and tens of milliseconds a run: an unbounded flood of
    /// logins would exhaust memory and every core before the ban list reacted.
    verify_permits: tokio::sync::Semaphore,
    /// SHA-256 of `user NUL password` for credentials that verified in the last
    /// [`VERIFIED_TTL`]. An OPDS client sends Basic on every request, and a page of
    /// covers is dozens of them; each must not cost an argon2 run and a ban-list entry.
    verified: Mutex<std::collections::HashMap<[u8; 32], Instant>>,
}

/// How long a verified Basic credential is remembered. A password changed by
/// another process (the `users` command) can keep working this long.
const VERIFIED_TTL: Duration = Duration::from_secs(30);
const VERIFIED_MAX: usize = 256;
/// Concurrent password verifications.
pub const MAX_CONCURRENT_VERIFICATIONS: usize = 4;

impl AuthGate {
    pub fn new(users: UserManager, realm: String, ban_for_minutes: i64, ban_after: i64) -> AuthGate {
        AuthGate {
            users,
            realm,
            ban_list: BanList::new(ban_for_minutes, ban_after),
            verify_permits: tokio::sync::Semaphore::new(MAX_CONCURRENT_VERIFICATIONS),
            verified: Mutex::new(std::collections::HashMap::new()),
        }
    }

    fn credential_key(username: &str, password: &str) -> [u8; 32] {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(username.as_bytes());
        h.update([0]);
        h.update(password.as_bytes());
        h.finalize().into()
    }

    /// Forgets every remembered credential (a password just changed here).
    pub fn forget_verified(&self) {
        self.verified.lock().unwrap().clear();
    }

    /// Port of `check`, for a client at `ban_key`.
    ///
    /// The attempt is counted toward the ban **before** the (slow) check runs and
    /// cleared if it succeeds, so a burst of parallel guesses cannot all be in
    /// flight before the first failure is recorded. At most
    /// [`MAX_CONCURRENT_VERIFICATIONS`] checks run at once.
    pub async fn check(self: &std::sync::Arc<Self>, ban_key: &str, username: &str, password: &str) -> bool {
        if password.is_empty() {
            self.ban_list.failed(ban_key);
            return false;
        }
        let key = Self::credential_key(username, password);
        {
            let mut verified = self.verified.lock().unwrap();
            verified.retain(|_, at| at.elapsed() < VERIFIED_TTL);
            if verified.contains_key(&key) {
                return true;
            }
        }
        self.ban_list.failed(ban_key);
        let Ok(_permit) = self.verify_permits.acquire().await else { return false };
        let gate = self.clone();
        let (user, pw) = (username.to_string(), password.to_string());
        // argon2 is slow on purpose: off the async workers.
        let ok = tokio::task::spawn_blocking(move || gate.users.verify(&user, &pw)).await.unwrap_or(false);
        if ok {
            self.ban_list.clear(ban_key);
            let mut verified = self.verified.lock().unwrap();
            if verified.len() >= VERIFIED_MAX {
                verified.clear();
            }
            verified.insert(key, Instant::now());
        }
        ok
    }
}

fn decode_basic_credentials(rest: &str) -> Option<(String, String)> {
    let decoded = base64::engine::general_purpose::STANDARD.decode(rest.trim()).ok()?;
    let text = String::from_utf8(decoded).ok()?;
    let (un, pw) = text.split_once(':')?;
    if un.is_empty() || pw.is_empty() {
        return None;
    }
    Some((un.to_string(), pw.to_string()))
}

/// Port of `AuthController.do_http_auth`, extended with login sessions (see
/// this module's doc). Applied as an `axum` middleware layer over the whole
/// router when authentication is enabled -- see `lib.rs::router`.
///
/// [`BanList`] is keyed on the client's IP: the TCP peer, or -- only when that
/// peer is a trusted proxy -- the last `X-Forwarded-For` hop
/// ([`trust::client_info`]). It needs `axum`'s [`ConnectInfo`], so the server
/// is served with `Router::into_make_service_with_connect_info` (`main.rs`
/// does this); tests use `axum::extract::connect_info::MockConnectInfo`.
pub async fn require_auth(State(state): State<AppState>, ConnectInfo(addr): ConnectInfo<SocketAddr>, mut req: Request, next: Next) -> Response {
    let Some(gate) = state.auth.clone() else {
        return next.run(req).await;
    };
    // The desktop window. See `trust` for why this is a rule about the *name*
    // the request used, not about the peer being loopback.
    if trust::is_local_owner(&state.opts, addr.ip(), req.headers()) {
        return next.run(req).await;
    }
    let client = trust::client_info(&state.opts, addr.ip(), req.headers());
    let ban_key = client.ip.to_string();
    if gate.ban_list.is_banned(&ban_key) {
        return (StatusCode::FORBIDDEN, "Too many login attempts").into_response();
    }

    // 1. A login session.
    let mut user = session_auth::cookie_token(req.headers(), client.https, state.opts.port).and_then(|token| gate.users.session_user(token));

    // 2. HTTP Basic. A wrong password counts toward the ban; a header of another
    //    scheme (or none) simply means "not authenticated by this route".
    if user.is_none() {
        if let Some((username, password)) = req.headers().get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(basic_credentials) {
            if gate.check(&ban_key, &username, &password).await {
                user = Some(username);
            }
        }
    }

    let Some(user) = user else {
        return unauthenticated(&req);
    };

    // Read-only users: look, do not touch.
    if !crate::route_access::allowed_for_read_only(req.method(), req.uri().path()) && gate.users.is_readonly(&user) {
        return (StatusCode::FORBIDDEN, "This account is read-only").into_response();
    }
    // Port of `data.username = un` -- makes the authenticated user
    // available to downstream handlers (e.g. `users_api::change_pw`)
    // via the `AuthenticatedUser` request extension.
    req.extensions_mut().insert(AuthenticatedUser(user));
    next.run(req).await
}

/// `Basic` credentials from an `Authorization` header value, if it is one.
fn basic_credentials(value: &str) -> Option<(String, String)> {
    let (scheme, rest) = value.split_once(' ').unwrap_or((value, ""));
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    decode_basic_credentials(rest)
}

/// Paths whose clients are not browsers: OPDS readers and download links that
/// are handed to another program. They get a `Basic` challenge.
fn is_basic_path(path: &str) -> bool {
    ["/opds", "/stanza", "/get/", "/legacy/get/"].iter().any(|p| path == p.trim_end_matches('/') || path.starts_with(p))
}

/// Whether this is a browser asking for a page, which can be sent to the login form.
fn is_page_navigation(req: &Request) -> bool {
    matches!(*req.method(), Method::GET | Method::HEAD)
        && req.headers().get(header::ACCEPT).and_then(|v| v.to_str().ok()).is_some_and(|a| a.to_ascii_lowercase().contains("text/html"))
}

/// The answer for a request that proved nothing.
///
/// - A browser navigating to a page is redirected to `/login?next=<where it was going>`.
/// - Everything else (API calls from the app, OPDS, scripts) gets `401`. The
///   `WWW-Authenticate: Basic` challenge is added only for requests that are
///   not from a modern browser (which always sends `Sec-Fetch-*`) or that are
///   for an OPDS/download path: sending it to the app's own `fetch` calls would
///   make the browser pop its native password dialog over the login page.
fn unauthenticated(req: &Request) -> Response {
    let path = req.uri().path();
    if is_page_navigation(req) && !is_basic_path(path) {
        let target = req.uri().path_and_query().map(|pq| pq.as_str()).unwrap_or("/");
        let location = format!("/login?next={}", session_auth::encode_next(target));
        let mut resp = StatusCode::SEE_OTHER.into_response();
        if let Ok(v) = HeaderValue::from_str(&location) {
            resp.headers_mut().insert(header::LOCATION, v);
        }
        return resp;
    }
    let from_browser = req.headers().contains_key("sec-fetch-mode") || req.headers().contains_key("sec-fetch-site");
    let mut resp = (StatusCode::UNAUTHORIZED, "authentication required").into_response();
    if is_basic_path(path) || !from_browser {
        resp.headers_mut().insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Basic realm=\"Lexmechanic\", charset=\"UTF-8\""));
    }
    resp
}

/// Builds the login gate, or `None` when this server needs none.
///
/// Login is required for `--auth`, for any `--trusted-host`, and for a listen
/// address beyond loopback ([`trust::auth_required`]). In those modes a server
/// with no users would be either unusable or -- if it started without a gate --
/// open to whoever can reach it, so it refuses to start instead, saying how to
/// add one. Also rejects a `--trusted-host`/`--trusted-proxy` that cannot be
/// what it claims to be.
pub fn build_gate(opts: &crate::opts::ServerOptions, userdb: &std::path::Path) -> anyhow::Result<Option<std::sync::Arc<AuthGate>>> {
    for host in &opts.trusted_host {
        trust::normalize_trusted_host(host).map_err(anyhow::Error::msg)?;
    }
    for proxy in &opts.trusted_proxy {
        proxy.trim().trim_start_matches('[').trim_end_matches(']').parse::<std::net::IpAddr>().map_err(|_| anyhow::anyhow!("--trusted-proxy {proxy:?} is not an IP address"))?;
    }
    if !trust::auth_required(opts) {
        return Ok(None);
    }
    let users = UserManager::new(userdb)?;
    if users.list_users().is_empty() {
        let why = if !opts.trusted_host.is_empty() {
            "a trusted host is set".to_string()
        } else if trust::remote_access(opts) {
            format!("the server listens on {}, beyond this machine", crate::guard::effective_listen_on(opts))
        } else {
            "--auth is set".to_string()
        };
        anyhow::bail!(
            "login is required ({why}) but there are no users in {}. Add one first: lexmechanic_srv users add NAME --userdb {}",
            userdb.display(),
            userdb.display()
        );
    }
    let (ban_for, ban_after) = trust::ban_policy(opts);
    Ok(Some(std::sync::Arc::new(AuthGate::new(users, "Lexmechanic".to_string(), ban_for, ban_after))))
}

/// Port of `rd.username`: the username `require_auth` authenticated
/// this request as, available to handlers via `axum`'s `Extension`
/// extractor. Only present when [`require_auth`] actually ran and
/// succeeded (i.e. auth is enabled and credentials were valid).
#[derive(Debug, Clone)]
pub struct AuthenticatedUser(pub String);

/// Not part of upstream's own public API surface (upstream's
/// per-request `Authorization` header check has no standalone helper
/// like this) -- exposed for tests that want to verify credential
/// encoding without going through a full HTTP round trip.
#[allow(dead_code)]
fn basic_auth_header(username: &str, password: &str) -> String {
    let raw = format!("{username}:{password}");
    format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(raw))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::opts::ServerOptions;
    use crate::AppState;
    use axum::body::Body;
    use axum::http::{Request as HttpRequest, StatusCode};
    use std::sync::Arc;
    use tower::ServiceExt;

    fn test_state(auth_enabled: bool) -> (tempfile::TempDir, AppState) {
        let dir = tempfile::tempdir().unwrap();
        let cache = lexmechanic_db::cache::Cache::new(dir.path()).unwrap();
        let auth = if auth_enabled {
            let users = UserManager::new(&dir.path().join("users.sqlite")).unwrap();
            users.add_user("alice", "hunter2", false).unwrap();
            Some(Arc::new(AuthGate::new(users, "calibre".to_string(), 0, 5)))
        } else {
            None
        };
        (dir, AppState { libraries: None, cache: Arc::new(cache), opts: Arc::new(ServerOptions::default()), auth, changes: crate::web_socket::new_change_broadcaster(), reader_profiles: Arc::new(crate::reader_profiles::ProfileStore::new_in_memory().unwrap()), book_cache: Arc::new(crate::books_cache::BookCache::open_temp()), jobs: Arc::new(crate::jobs::JobsManager::new(4, std::time::Duration::from_secs(3600))), render_jobs: Arc::new(crate::render_endpoints::RenderJobRegistry::new()), conversion_jobs: Arc::new(crate::convert::ConversionJobRegistry::new()), news_jobs: Arc::new(crate::news::NewsJobRegistry::new()), tweak_sessions: std::sync::Arc::new(crate::tweak::TweakSessionRegistry::new()), news_schedules: std::sync::Arc::new(crate::news_scheduler::NewsScheduleStore::new_in_memory().unwrap()), tts_voice: None, plugin_store: None, plugin_registry: std::sync::Arc::new(std::sync::Mutex::new(lexmechanic_customize::registry::PluginRegistry::new())), })
    }

    #[tokio::test]
    async fn requests_without_credentials_are_rejected_when_auth_is_enabled() {
        let (_dir, state) = test_state(true);
        let router = crate::test_router(state);
        let req = HttpRequest::builder().uri("/opds").body(Body::empty()).unwrap();
        let resp = router.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn requests_with_correct_credentials_succeed() {
        let (_dir, state) = test_state(true);
        let router = crate::test_router(state);
        let req = HttpRequest::builder().uri("/opds").header(header::AUTHORIZATION, basic_auth_header("alice", "hunter2")).body(Body::empty()).unwrap();
        let resp = router.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn requests_with_wrong_password_are_rejected() {
        let (_dir, state) = test_state(true);
        let router = crate::test_router(state);
        let req = HttpRequest::builder().uri("/opds").header(header::AUTHORIZATION, basic_auth_header("alice", "wrong")).body(Body::empty()).unwrap();
        let resp = router.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn requests_succeed_with_no_credentials_when_auth_is_disabled() {
        let (_dir, state) = test_state(false);
        let router = crate::test_router(state);
        let req = HttpRequest::builder().uri("/opds").body(Body::empty()).unwrap();
        let resp = router.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[test]
    fn ban_list_bans_after_the_configured_number_of_failures() {
        let bl = BanList::new(1, 2);
        assert!(!bl.is_banned("1.2.3.4"));
        bl.failed("1.2.3.4");
        assert!(!bl.is_banned("1.2.3.4"));
        bl.failed("1.2.3.4");
        assert!(bl.is_banned("1.2.3.4"));
    }

    #[test]
    fn ban_list_is_a_no_op_when_disabled() {
        let bl = BanList::new(0, 5);
        bl.failed("1.2.3.4");
        bl.failed("1.2.3.4");
        bl.failed("1.2.3.4");
        bl.failed("1.2.3.4");
        bl.failed("1.2.3.4");
        assert!(!bl.is_banned("1.2.3.4"));
    }

    #[test]
    fn expired_ban_entries_are_pruned_from_the_oldest_side() {
        let mut bl = BanList::new(1, 5);
        bl.interval = Duration::from_millis(30);
        bl.failed("old-1");
        bl.failed("old-2");
        std::thread::sleep(Duration::from_millis(60));
        bl.failed("new");
        assert_eq!(bl.len(), 1, "the expired entries are gone once something newer is recorded");
        assert!(!bl.is_banned("old-1"));
    }

    #[test]
    fn the_ban_list_has_a_ceiling_and_forgets_on_success() {
        let bl = BanList::new(10, 5);
        for i in 0..(MAX_BAN_ENTRIES + 50) {
            bl.failed(&format!("10.0.{}.{}", i / 250, i % 250));
        }
        assert_eq!(bl.len(), MAX_BAN_ENTRIES);
        bl.failed("9.9.9.9");
        bl.clear("9.9.9.9");
        assert!(!bl.items.as_ref().unwrap().lock().unwrap().contains_key("9.9.9.9"));
    }

    fn gate() -> (tempfile::TempDir, std::sync::Arc<AuthGate>) {
        let dir = tempfile::tempdir().unwrap();
        let users = crate::users::UserManager::new(&dir.path().join("u.sqlite")).unwrap();
        users.add_user("alice", "hunter2", false).unwrap();
        (dir, std::sync::Arc::new(AuthGate::new(users, "x".into(), 10, 3)))
    }

    #[tokio::test]
    async fn a_burst_of_parallel_guesses_is_counted_before_any_of_them_is_checked() {
        let (_d, gate) = gate();
        // Counting happens up front, so the ban is in force even though every check is
        // still queued behind the verification limit.
        let tasks: Vec<_> = (0..12).map(|i| {
            let g = gate.clone();
            tokio::spawn(async move { g.check("6.6.6.6", "alice", &format!("wrong-{i}")).await })
        }).collect();
        for t in tasks {
            assert!(!t.await.unwrap());
        }
        assert!(gate.ban_list.is_banned("6.6.6.6"));
        assert!(gate.verify_permits.available_permits() == MAX_CONCURRENT_VERIFICATIONS, "permits are returned");
    }

    #[tokio::test]
    async fn a_success_clears_the_count_and_is_remembered_briefly() {
        let (_d, gate) = gate();
        assert!(!gate.check("7.7.7.7", "alice", "nope").await);
        assert!(gate.check("7.7.7.7", "alice", "hunter2").await);
        assert!(!gate.ban_list.items.as_ref().unwrap().lock().unwrap().contains_key("7.7.7.7"));
        // A repeat of the same credential (an OPDS client on every request) costs nothing and counts nothing.
        for _ in 0..10 {
            assert!(gate.check("7.7.7.7", "alice", "hunter2").await);
        }
        assert_eq!(gate.ban_list.len(), 0);
        gate.forget_verified();
        assert!(gate.verified.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_empty_password_counts_as_a_failure() {
        let (_d, gate) = gate();
        assert!(!gate.check("8.8.8.8", "alice", "").await);
        assert_eq!(gate.ban_list.len(), 1);
    }
}
