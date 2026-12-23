//! Naming the public host a reverse proxy publishes the server under
//! (`box.tailnet.ts.net`): shared by the server (`--trusted-host`) and the
//! desktop app's remote-access settings, so both accept and refuse the same
//! spellings.

use std::net::IpAddr;

/// Canonical form of a `--trusted-host` value: lowercase, no scheme, no path, no
/// port, no trailing dot (`tailscale status` prints `box.tail1234.ts.net.`).
///
/// Refuses what could never be a remote name, or would defeat the loopback rule:
/// loopback names and IP literals.
pub fn normalize_trusted_host(raw: &str) -> Result<String, String> {
    let mut host = raw.trim().to_ascii_lowercase();
    for scheme in ["https://", "http://"] {
        if let Some(rest) = host.strip_prefix(scheme) {
            host = rest.to_string();
        }
    }
    if let Some((h, _)) = host.split_once('/') {
        host = h.to_string();
    }
    if let Some((h, port)) = host.rsplit_once(':') {
        if port.chars().all(|c| c.is_ascii_digit()) && !h.contains(':') {
            host = h.to_string();
        }
    }
    let host = host.trim_end_matches('.').to_string();
    let bad_char = |c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '.' || c == '_');
    if host.is_empty() || host.chars().any(bad_char) || host.starts_with('.') || host.contains("..") {
        return Err(format!("{raw:?} is not a host name (expected something like box.tailnet.ts.net)"));
    }
    if host == "localhost" || host.ends_with(".localhost") || host.parse::<IpAddr>().is_ok() {
        return Err(format!("{raw:?} is a loopback name or an IP address; a trusted host must be the public name a proxy forwards"));
    }
    Ok(host)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_trusted_host_is_normalized() {
        assert_eq!(normalize_trusted_host("Box.Tail1234.ts.net.").unwrap(), "box.tail1234.ts.net");
        assert_eq!(normalize_trusted_host("https://box.tail1234.ts.net/").unwrap(), "box.tail1234.ts.net");
        assert_eq!(normalize_trusted_host("box.tail1234.ts.net:8443").unwrap(), "box.tail1234.ts.net");
        assert!(normalize_trusted_host("").is_err());
        assert!(normalize_trusted_host("a b.example").is_err());
        assert!(normalize_trusted_host("user@box.example").is_err());
        assert!(normalize_trusted_host("localhost").is_err());
        assert!(normalize_trusted_host("127.0.0.1").is_err());
        assert!(normalize_trusted_host("app.localhost").is_err());
    }
}
