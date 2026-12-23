//! Who is asking, and whether they have to log in: the trusted-host and
//! trusted-proxy rules behind remote access (T37).
//!
//! The deployment this is built for is `tailscale serve`: the server listens on
//! `127.0.0.1` only, and Tailscale's own daemon terminates TLS and forwards each
//! remote request to it **from loopback**, with `Host: box.tailnet.ts.net` and
//! `X-Forwarded-For`/`X-Forwarded-Proto` set. So "the TCP peer is loopback"
//! says nothing about whether a human at the keyboard sent the request; the
//! only thing that does is *which name it was addressed to*.
//!
//! # The rule
//!
//! A request is **local owner** traffic -- allowed without a login -- only if
//! the server was started with `--local-owner` **and** a per-launch secret in
//! `LEXMECHANIC_OWNER_SECRET` (only the desktop app does either), and all of:
//!
//! 1. its TCP peer is a loopback address;
//! 2. it carries no forwarding header (`X-Forwarded-*`, `Forwarded`,
//!    `X-Real-IP`);
//! 3. it presents the secret: the window with an `HttpOnly` cookie it was given
//!    by `/owner-login?token=...` (a one-time URL the app opens it at), the
//!    app's own HTTP client with the `X-Lexmechanic-Owner` header.
//!
//! The owner is **not inferred from `Host` or the peer address**. Both can be
//! made to look local: a web page in the owner's browser can rebind its own name
//! to 127.0.0.1, and a proxy in TCP-passthrough mode forwards a loopback `Host`.
//! A cookie cannot be: it is scoped to the exact origin the app's window was
//! sent to, and a rebound page is another origin.
//!
//! Anything else -- a trusted `Host`, a forwarded request, a peer on the LAN, a
//! loopback request without the secret -- must authenticate, however it got
//! here. `X-Forwarded-*` are *believed* (for the ban key, the `Secure` cookie,
//! logs) only when the peer is a trusted proxy, so a LAN client cannot pick the
//! IP it is banned under.

use std::net::IpAddr;

use axum::http::HeaderMap;
use sha2::{Digest, Sha256};

use crate::guard::{effective_listen_on, is_loopback_listen};
use crate::opts::ServerOptions;

/// Ban for this long, and after this many failures, when remote access is on and
/// `--ban-for` was not given.
pub const DEFAULT_REMOTE_BAN_MINUTES: i64 = 10;

pub use lexmechanic_utils::remote_host::normalize_trusted_host;

/// The trusted hosts, canonical. An entry that does not normalize is dropped
/// here; startup refuses such an entry before the server is built.
pub fn trusted_hosts(opts: &ServerOptions) -> Vec<String> {
    opts.trusted_host.iter().filter_map(|h| normalize_trusted_host(h).ok()).collect()
}

/// Whether `host` (no port) is one of the trusted hosts.
pub fn is_trusted_host(opts: &ServerOptions, host: &str) -> bool {
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    opts.trusted_host.iter().filter_map(|h| normalize_trusted_host(h).ok()).any(|t| t == host)
}

/// The proxies whose forwarded headers are believed: `--trusted-proxy`, or
/// loopback when any trusted host is set and none is named.
pub fn trusted_proxies(opts: &ServerOptions) -> Vec<IpAddr> {
    let mut out: Vec<IpAddr> = opts.trusted_proxy.iter().filter_map(|p| p.trim().trim_start_matches('[').trim_end_matches(']').parse().ok()).collect();
    if out.is_empty() && !opts.trusted_host.is_empty() {
        out = vec![IpAddr::from([127, 0, 0, 1]), IpAddr::from(std::net::Ipv6Addr::LOCALHOST)];
    }
    out
}

/// The server is reachable by someone other than a program on this machine: it
/// is published under a trusted host, or listens beyond loopback.
pub fn remote_access(opts: &ServerOptions) -> bool {
    !opts.trusted_host.is_empty() || !is_loopback_listen(&effective_listen_on(opts))
}

/// Whether the server must ask for a login: `--auth`, or remote access.
pub fn auth_required(opts: &ServerOptions) -> bool {
    opts.auth || remote_access(opts)
}

/// `(minutes, failures)` for the ban list. An explicit `--ban-for` wins (0 turns
/// banning off); otherwise banning is on for remote access and off for a server
/// only this machine can reach.
pub fn ban_policy(opts: &ServerOptions) -> (i64, i64) {
    let minutes = match opts.ban_for {
        Some(m) => m,
        None if remote_access(opts) => DEFAULT_REMOTE_BAN_MINUTES,
        None => 0,
    };
    (minutes, opts.ban_after)
}

/// The facts about a request's origin that are safe to act on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Client {
    /// The address the client is believed to have: the last `X-Forwarded-For`
    /// hop when the peer is a trusted proxy, else the TCP peer.
    pub ip: IpAddr,
    /// Whether the client reached the proxy over HTTPS (believed only from a trusted proxy).
    pub https: bool,
    /// The TCP peer was a trusted proxy.
    pub via_trusted_proxy: bool,
}

/// The value of the last header named `name` (a request can repeat one).
fn last_header_value<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get_all(name).iter().next_back().and_then(|v| v.to_str().ok())
}

/// See [`Client`]. `peer` is the TCP peer address.
pub fn client_info(opts: &ServerOptions, peer: IpAddr, headers: &HeaderMap) -> Client {
    let peer = canonical_ip(peer);
    if !trusted_proxies(opts).contains(&peer) {
        return Client { ip: peer, https: false, via_trusted_proxy: false };
    }
    // The *last* hop is the one our own proxy appended; earlier entries are
    // whatever the client claimed.
    // A proxy may add its own header instead of appending to one: the last
    // header's last entry is the hop our proxy wrote.
    let ip = last_header_value(headers, "x-forwarded-for")
        .and_then(|v| v.rsplit(',').next())
        .and_then(|hop| hop.trim().trim_start_matches('[').trim_end_matches(']').parse::<IpAddr>().ok())
        .map(canonical_ip)
        .unwrap_or(peer);
    let https = last_header_value(headers, "x-forwarded-proto").and_then(|v| v.rsplit(',').next()).is_some_and(|p| p.trim().eq_ignore_ascii_case("https"));
    Client { ip, https, via_trusted_proxy: true }
}

/// An IPv4-mapped IPv6 address (`::ffff:127.0.0.1`, which a dual-stack listener
/// reports) as the IPv4 address it stands for.
pub(crate) fn canonical_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(IpAddr::V6(v6)),
        v4 => v4,
    }
}

/// A header only a proxy adds.
pub(crate) fn has_forwarding_header(headers: &HeaderMap) -> bool {
    ["x-forwarded-for", "x-forwarded-host", "x-forwarded-proto", "x-forwarded-port", "forwarded", "x-real-ip"].iter().any(|h| headers.contains_key(*h))
}

/// The header the app's own HTTP client presents the owner secret in.
pub const OWNER_HEADER: &str = "x-lexmechanic-owner";

fn sha256_hex(text: &str) -> String {
    Sha256::digest(text.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

/// Equality that takes the same time wherever the strings differ: both are
/// hashed to a fixed length, then compared without an early exit.
pub fn ct_eq(a: &str, b: &str) -> bool {
    let (x, y) = (Sha256::digest(a.as_bytes()), Sha256::digest(b.as_bytes()));
    x.iter().zip(y.iter()).fold(0u8, |acc, (p, q)| acc | (p ^ q)) == 0
}

/// The name of the owner cookie. Per port: cookies are not isolated by port, and
/// the app's server moves between launches.
pub fn owner_cookie_name(opts: &ServerOptions) -> String {
    format!("lm_owner_{}", opts.port)
}

/// What the owner cookie holds: a digest of the secret, not the secret.
pub fn owner_cookie_value(secret: &crate::opts::OwnerSecret) -> String {
    sha256_hex(&format!("lexmechanic-owner-cookie:{}", secret.0))
}

/// The server is willing to recognize an owner at all.
pub fn owner_enabled(opts: &ServerOptions) -> bool {
    opts.local_owner && opts.owner_secret.is_some()
}

/// Whether `token` (from `/owner-login`) is the secret.
pub fn is_owner_token(opts: &ServerOptions, token: &str) -> bool {
    opts.owner_secret.as_ref().is_some_and(|s| owner_enabled(opts) && ct_eq(&s.0, token))
}

/// The rule in this module's doc.
pub fn is_local_owner(opts: &ServerOptions, peer: IpAddr, headers: &HeaderMap) -> bool {
    let Some(secret) = opts.owner_secret.as_ref().filter(|_| opts.local_owner) else {
        return false;
    };
    if !canonical_ip(peer).is_loopback() || has_forwarding_header(headers) {
        return false;
    }
    if last_header_value(headers, OWNER_HEADER).is_some_and(|v| ct_eq(&secret.0, v)) {
        return true;
    }
    crate::session_auth::cookie_value(headers, &owner_cookie_name(opts)).is_some_and(|v| ct_eq(&owner_cookie_value(secret), v))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::header;

    fn opts_with(hosts: &[&str], proxies: &[&str]) -> ServerOptions {
        ServerOptions { trusted_host: hosts.iter().map(|s| s.to_string()).collect(), trusted_proxy: proxies.iter().map(|s| s.to_string()).collect(), ..ServerOptions::default() }
    }

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(header::HeaderName::from_bytes(k.as_bytes()).unwrap(), v.parse().unwrap());
        }
        h
    }

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn loopback_is_the_default_proxy_only_with_a_trusted_host() {
        assert!(trusted_proxies(&opts_with(&[], &[])).is_empty());
        assert!(trusted_proxies(&opts_with(&["box.ts.net"], &[])).contains(&ip("127.0.0.1")));
        assert_eq!(trusted_proxies(&opts_with(&["box.ts.net"], &["10.0.0.5"])), vec![ip("10.0.0.5")]);
    }

    #[test]
    fn forwarded_headers_are_believed_only_from_a_trusted_proxy() {
        let o = opts_with(&["box.ts.net"], &[]);
        let h = headers(&[("x-forwarded-for", "1.1.1.1, 100.64.0.7"), ("x-forwarded-proto", "https")]);
        let c = client_info(&o, ip("127.0.0.1"), &h);
        assert_eq!(c, Client { ip: ip("100.64.0.7"), https: true, via_trusted_proxy: true });
        // The same headers from a LAN peer are a client lying about itself.
        let c = client_info(&o, ip("192.168.1.9"), &h);
        assert_eq!(c, Client { ip: ip("192.168.1.9"), https: false, via_trusted_proxy: false });
        // No trusted host, no trusted proxy: loopback is just a peer.
        let c = client_info(&opts_with(&[], &[]), ip("127.0.0.1"), &h);
        assert_eq!(c.ip, ip("127.0.0.1"));
        assert!(!c.https);
    }

    #[test]
    fn a_garbled_forwarded_for_falls_back_to_the_peer() {
        let o = opts_with(&["box.ts.net"], &[]);
        let c = client_info(&o, ip("127.0.0.1"), &headers(&[("x-forwarded-for", "not-an-ip")]));
        assert_eq!(c.ip, ip("127.0.0.1"));
    }

    fn owner_opts() -> ServerOptions {
        ServerOptions { local_owner: true, owner_secret: crate::opts::OwnerSecret::new("s".repeat(64)), port: 8080, ..ServerOptions::default() }
    }

    fn cookie_for(o: &ServerOptions) -> String {
        format!("{}={}", owner_cookie_name(o), owner_cookie_value(o.owner_secret.as_ref().unwrap()))
    }

    #[test]
    fn local_owner_needs_the_secret_a_loopback_peer_and_no_proxy_headers() {
        let o = owner_opts();
        let with_cookie = headers(&[("host", "127.0.0.1:8080"), ("cookie", &cookie_for(&o))]);
        assert!(is_local_owner(&o, ip("127.0.0.1"), &with_cookie));
        assert!(is_local_owner(&o, ip("::ffff:127.0.0.1"), &with_cookie));
        let with_header = headers(&[(OWNER_HEADER, &"s".repeat(64))]);
        assert!(is_local_owner(&o, ip("::1"), &with_header), "the app's own client");
        // Looking local is not enough: no secret, no owner, whatever Host says (DNS rebinding).
        for host in ["127.0.0.1:8080", "localhost:8080", "127.attacker.example:8080", "box.tailnet.ts.net"] {
            assert!(!is_local_owner(&o, ip("127.0.0.1"), &headers(&[("host", host)])), "{host}");
        }
        assert!(!is_local_owner(&o, ip("127.0.0.1"), &HeaderMap::new()));
        // A wrong secret, in either place.
        assert!(!is_local_owner(&o, ip("127.0.0.1"), &headers(&[(OWNER_HEADER, "nope")])));
        assert!(!is_local_owner(&o, ip("127.0.0.1"), &headers(&[("cookie", "lm_owner_8080=nope")])));
        // The cookie belongs to this port.
        assert!(!is_local_owner(&o, ip("127.0.0.1"), &headers(&[("cookie", &cookie_for(&o).replace("8080", "9090"))])));
        // The secret through a proxy is still a proxied request.
        let mut proxied = with_cookie.clone();
        proxied.insert("x-forwarded-for", "100.64.0.7".parse().unwrap());
        assert!(!is_local_owner(&o, ip("127.0.0.1"), &proxied));
        // Not from this machine.
        assert!(!is_local_owner(&o, ip("192.168.1.9"), &with_cookie));
    }

    #[test]
    fn there_is_no_owner_without_the_flag_and_the_secret() {
        let mut o = owner_opts();
        let h = headers(&[("cookie", &cookie_for(&o))]);
        o.local_owner = false;
        assert!(!is_local_owner(&o, ip("127.0.0.1"), &h));
        let mut o = owner_opts();
        o.owner_secret = None;
        assert!(!is_local_owner(&o, ip("127.0.0.1"), &h));
        assert!(!is_owner_token(&o, "anything"));
        assert!(is_owner_token(&owner_opts(), &"s".repeat(64)));
        assert!(!is_owner_token(&owner_opts(), &"t".repeat(64)));
        assert!(crate::opts::OwnerSecret::new("short".into()).is_none(), "a weak secret is not accepted");
    }

    #[test]
    fn the_last_forwarded_header_wins_when_a_proxy_repeats_it() {
        let o = opts_with(&["box.ts.net"], &[]);
        let mut h = HeaderMap::new();
        h.append("x-forwarded-for", "9.9.9.9".parse().unwrap());
        h.append("x-forwarded-for", "100.64.0.7".parse().unwrap());
        h.append("x-forwarded-proto", "http".parse().unwrap());
        h.append("x-forwarded-proto", "https".parse().unwrap());
        let c = client_info(&o, ip("127.0.0.1"), &h);
        assert_eq!(c.ip, ip("100.64.0.7"));
        assert!(c.https);
    }

    #[test]
    fn the_secret_never_prints() {
        assert!(!format!("{:?}", owner_opts()).contains(&"s".repeat(8)));
    }

    #[test]
    fn auth_and_bans_follow_how_reachable_the_server_is() {
        let plain = ServerOptions::default();
        assert!(!auth_required(&plain));
        assert_eq!(ban_policy(&plain), (0, 5));
        // Trusted host: login, bans on, and the default listen address stays loopback.
        let tail = opts_with(&["box.ts.net"], &[]);
        assert!(auth_required(&tail));
        assert_eq!(ban_policy(&tail), (10, 5));
        assert_eq!(effective_listen_on(&tail), "127.0.0.1");
        // Listening beyond loopback.
        let lan = ServerOptions { listen_on: Some("0.0.0.0".into()), ..ServerOptions::default() };
        assert!(auth_required(&lan));
        assert_eq!(ban_policy(&lan).0, 10);
        // --auth on loopback is login without remote access: bans stay at their default (off).
        let auth_only = ServerOptions { auth: true, listen_on: Some("127.0.0.1".into()), ..ServerOptions::default() };
        assert!(auth_required(&auth_only));
        assert_eq!(ban_policy(&auth_only).0, 0);
        // An explicit --ban-for 0 turns it off even for remote access.
        let off = ServerOptions { ban_for: Some(0), ..tail };
        assert_eq!(ban_policy(&off).0, 0);
    }
}
