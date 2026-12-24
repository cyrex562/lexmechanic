//! How the app proves to its own server that it is the machine's owner.
//!
//! With remote access on, the server asks everyone to sign in, and a loopback peer
//! or a loopback `Host` proves nothing: `tailscale serve` connects from loopback,
//! and a web page can rebind its own name to 127.0.0.1. So the server trusts one
//! thing only, a **per-launch secret**: 256 random bits made here, handed to the
//! server in its environment (never on the command line, where every process can
//! read it), and shown back by the two clients that are ours.
//!
//! - The window opens at `/owner-login?token=...`, a single-use URL the server
//!   answers with an `HttpOnly` cookie scoped to its origin.
//! - The app's own HTTP client (uploads, scans, fetching a book to open) sends the
//!   secret in a header on every request.
//!
//! The secret lives only in this process's memory.

use std::sync::OnceLock;

/// The environment variable `lexmechanic_srv` reads it from.
pub const ENV_VAR: &str = "LEXMECHANIC_OWNER_SECRET";
/// The header the app's HTTP client shows it in.
pub const HEADER: &str = "x-lexmechanic-owner";

static SECRET: OnceLock<String> = OnceLock::new();

/// This launch's secret: 64 hex characters, made on first use.
pub fn secret() -> &'static str {
    SECRET.get_or_init(|| {
        let mut bytes = [0u8; 32];
        getrandom::getrandom(&mut bytes).expect("the operating system has no random numbers to give");
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    })
}

/// An HTTP client that identifies itself as the owner to the app's own server.
///
/// Only for requests to `127.0.0.1:<the server's port>`: never hand it a URL that
/// came from anywhere else, since the header is the secret.
pub fn client() -> reqwest::Client {
    let mut headers = reqwest::header::HeaderMap::new();
    if let Ok(mut value) = reqwest::header::HeaderValue::from_str(secret()) {
        value.set_sensitive(true);
        headers.insert(HEADER, value);
    }
    reqwest::Client::builder().default_headers(headers).build().unwrap_or_default()
}

/// Where the window goes first: the one-time login that makes it the owner, then on
/// to `landing`.
pub fn login_url(port: u16, landing: &str) -> String {
    format!("http://127.0.0.1:{port}/owner-login?token={}&next={}", secret(), urlencoding::encode(landing))
}

/// The served-UI capability for exactly this server: the template in
/// `capabilities/served-ui.json` with its placeholder origin replaced by the one
/// the window is about to load.
///
/// The grant is *not* a wildcard over loopback ports: any page on any loopback port
/// (another program's, a dev server) would otherwise hold the app's commands,
/// among them the ones that create logins and open the server to the network.
pub fn served_ui_capability(template: &str, port: u16) -> Result<String, String> {
    let mut json: serde_json::Value = serde_json::from_str(template).map_err(|e| e.to_string())?;
    json["identifier"] = format!("served-ui-{port}").into();
    json["remote"] = serde_json::json!({ "urls": [format!("http://127.0.0.1:{port}")] });
    serde_json::to_string(&json).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_secret_is_long_stable_and_hex() {
        let s = secret();
        assert_eq!(s.len(), 64);
        assert!(s.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(s, secret(), "one secret per launch");
    }

    #[test]
    fn the_login_url_carries_the_landing_path_encoded() {
        let url = login_url(4123, "/settings?x=1&y=2");
        assert!(url.starts_with("http://127.0.0.1:4123/owner-login?token="));
        assert!(url.ends_with("&next=%2Fsettings%3Fx%3D1%26y%3D2"), "{url}");
    }

    #[test]
    fn the_capability_names_exactly_one_origin() {
        let template = include_str!("../capabilities/served-ui.json");
        let cap = served_ui_capability(template, 4123).unwrap();
        let json: serde_json::Value = serde_json::from_str(&cap).unwrap();
        assert_eq!(json["identifier"], "served-ui-4123");
        assert_eq!(json["remote"]["urls"], serde_json::json!(["http://127.0.0.1:4123"]));
        assert!(json["permissions"].as_array().unwrap().iter().any(|p| p == "allow-save-remote-access"));
    }

    #[test]
    fn the_client_sends_the_secret_and_marks_it_sensitive() {
        // Building one must not panic, and the header is not printed by Debug.
        let c = client();
        assert!(!format!("{c:?}").contains(secret()));
    }
}
