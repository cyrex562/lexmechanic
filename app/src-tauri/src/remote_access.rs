//! Remote access, from the desktop app's side: the settings, the flags they turn
//! into for the bundled `lexmechanic_srv`, finding this machine's Tailscale name,
//! and managing the logins that remote users sign in with.
//!
//! # The shape of it
//!
//! The app's own window talks to the bundled server from this machine and never
//! logs in (the server is started with `--local-owner`; see `lexmechanic_srv`'s
//! `trust` module for the exact rule). Remote access adds a way in for *other*
//! devices:
//!
//! - **Tailscale (recommended).** The server stays on `127.0.0.1`; the user runs
//!   `tailscale serve`, which publishes it on their tailnet over HTTPS and
//!   forwards each request from loopback with the tailnet name in `Host`. The
//!   server is told that name with `--trusted-host`, and asks every request that
//!   carries it to log in.
//! - **Local network.** The server listens on the LAN. Plain HTTP; the UI says so.
//!
//! This app **never runs `tailscale serve`**: it changes the owner's network
//! configuration. It shows the command; the owner runs it. (It does run the
//! read-only `tailscale status --json`, to prefill the name.)
//!
//! Logins live in a `users.sqlite` in the app's config folder, not in a library:
//! switching libraries must not change who can sign in. They are managed through
//! `lexmechanic_srv users ...`, the same engine a headless server uses, with the
//! password on stdin (never in an argument, where other users of the machine
//! could read it).

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};

pub const DEFAULT_PORT: u16 = 8080;

pub const MODE_TAILSCALE: &str = "tailscale";
pub const MODE_LAN: &str = "lan";

fn default_port() -> u16 {
    DEFAULT_PORT
}

fn default_mode() -> String {
    MODE_TAILSCALE.to_string()
}

fn default_listen_on() -> String {
    "0.0.0.0".to_string()
}

/// What the user chose, persisted in `settings.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RemoteAccess {
    pub enabled: bool,
    /// Fixed, unlike the random port the app otherwise uses: `tailscale serve`
    /// is told it once.
    pub port: u16,
    /// [`MODE_TAILSCALE`] or [`MODE_LAN`].
    pub mode: String,
    /// The public name remote devices use: `box.tailnet.ts.net`.
    pub trusted_host: String,
    /// Local-network mode: the address to listen on. Only `0.0.0.0` is accepted (see `validated`).
    pub listen_on: String,
    /// Server folders remote browsers may browse when picking a folder (Add folder,
    /// Export a copy, Save to disk, plugin install). Empty disables remote browsing.
    #[serde(default)]
    pub browse_roots: Vec<String>,
    /// Why the last attempt to turn this on failed, if it did. Cleared by the next save.
    pub last_error: Option<String>,
}

impl Default for RemoteAccess {
    fn default() -> RemoteAccess {
        RemoteAccess { enabled: false, port: default_port(), mode: default_mode(), trusted_host: String::new(), listen_on: default_listen_on(), browse_roots: Vec::new(), last_error: None }
    }
}

impl RemoteAccess {
    /// Checks and canonicalizes what the settings page sent.
    pub fn validated(&self) -> Result<RemoteAccess, String> {
        let mut out = self.clone();
        out.last_error = None;
        if out.port < 1024 {
            return Err("Choose a port from 1024 up (lower ports need administrator rights).".to_string());
        }
        match out.mode.as_str() {
            MODE_TAILSCALE | MODE_LAN => {}
            other => return Err(format!("Unknown mode {other:?}.")),
        }
        if out.trusted_host.trim().is_empty() {
            if out.mode == MODE_TAILSCALE && out.enabled {
                return Err("Enter this machine's Tailscale name (for example box.tailnet.ts.net).".to_string());
            }
            out.trusted_host = String::new();
        } else {
            out.trusted_host = lexmechanic_utils::remote_host::normalize_trusted_host(&out.trusted_host)?;
        }
        if out.mode == MODE_LAN {
            // Not a single interface: the app's own window reaches the server on
            // 127.0.0.1, which a server bound to one LAN address would not answer.
            // Limiting which networks may connect is the firewall's job.
            let ip: std::net::IpAddr = out.listen_on.trim().parse().map_err(|_| format!("{:?} is not an IP address.", out.listen_on))?;
            if ip != std::net::IpAddr::from([0, 0, 0, 0]) {
                return Err("Local network mode listens on every interface (0.0.0.0); a single address would cut this window off from its own library.".to_string());
            }
            out.listen_on = ip.to_string();
        }
        let mut cleaned_roots = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for raw in &out.browse_roots {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let p = Path::new(trimmed);
            if !p.is_absolute() {
                return Err(format!("Allowed browse folder {trimmed:?} must be an absolute path."));
            }
            if p.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
                return Err(format!("Allowed browse folder {trimmed:?} cannot contain \"..\"."));
            }
            let key = if cfg!(windows) { trimmed.replace('/', "\\").to_lowercase() } else { trimmed.to_string() };
            if seen.insert(key) {
                cleaned_roots.push(trimmed.to_string());
            }
        }
        out.browse_roots = cleaned_roots;
        Ok(out)
    }

    /// The address the server listens on in this configuration.
    pub fn listen_address(&self) -> String {
        if self.enabled && self.mode == MODE_LAN {
            self.listen_on.clone()
        } else {
            "127.0.0.1".to_string()
        }
    }

    /// The flags that go on the server's command line, after the library, `--static-dir`
    /// and `--port`. `userdb` is the app's own login database; `library_path` is the
    /// library opened in the desktop app, which is always included as an allowed
    /// `--browse-root` when remote access is enabled so remote browsing follows
    /// whichever library the desktop app has open.
    ///
    /// `--local-owner` and `--userdb` are always passed: the first is what lets the app's
    /// own window in without a login whether or not remote access is on, the second means
    /// the logins are the app's, not whichever library happens to be open.
    pub fn server_flags(&self, userdb: &Path, library_path: &Path) -> Vec<String> {
        let mut flags = vec!["--local-owner".to_string(), "--userdb".to_string(), userdb.to_string_lossy().into_owned()];
        if !self.enabled {
            return flags;
        }
        flags.push("--auth".to_string());
        if !self.trusted_host.is_empty() {
            flags.push("--trusted-host".to_string());
            flags.push(self.trusted_host.clone());
        }
        let mut seen = std::collections::HashSet::new();
        let norm_key = |s: &str| {
            let trimmed = s.trim();
            if cfg!(windows) {
                trimmed.replace('/', "\\").trim_end_matches('\\').to_lowercase()
            } else {
                trimmed.trim_end_matches('/').to_string()
            }
        };
        let lib = library_path.to_string_lossy();
        let lib_trimmed = lib.trim();
        if !lib_trimmed.is_empty() && seen.insert(norm_key(lib_trimmed)) {
            flags.push("--browse-root".to_string());
            flags.push(lib_trimmed.to_string());
        }
        for root in &self.browse_roots {
            let trimmed = root.trim();
            if !trimmed.is_empty() && seen.insert(norm_key(trimmed)) {
                flags.push("--browse-root".to_string());
                flags.push(trimmed.to_string());
            }
        }
        flags
    }

    /// The one command the user runs, once, to publish the server on their tailnet.
    pub fn serve_command(&self) -> String {
        format!("tailscale serve --bg --https=443 http://127.0.0.1:{}", self.port)
    }

    /// Where remote devices go.
    pub fn url(&self) -> Option<String> {
        match self.mode.as_str() {
            MODE_TAILSCALE if !self.trusted_host.is_empty() => Some(format!("https://{}/", self.trusted_host)),
            MODE_LAN => {
                let host = if !self.trusted_host.is_empty() { self.trusted_host.clone() } else { "<this machine's address>".to_string() };
                Some(format!("http://{host}:{}/", self.port))
            }
            _ => None,
        }
    }
}

/// `Self.DNSName` out of `tailscale status --json`, without its trailing dot.
pub fn parse_tailscale_name(status_json: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(status_json).ok()?;
    let name = v.get("Self")?.get("DNSName")?.as_str()?;
    lexmechanic_utils::remote_host::normalize_trusted_host(name).ok()
}

/// This machine's name on its tailnet, if the `tailscale` command is installed and
/// signed in. Read-only: `tailscale status --json` changes nothing.
pub fn detect_tailscale_host() -> Option<String> {
    let mut cmd = Command::new("tailscale");
    cmd.args(["status", "--json"]).stdin(Stdio::null()).stderr(Stdio::null());
    no_console_window(&mut cmd);
    let out = cmd.output().ok().filter(|o| o.status.success())?;
    parse_tailscale_name(&String::from_utf8_lossy(&out.stdout))
}

/// Whether `listen_on:port` can be bound right now.
pub fn port_is_free(listen_on: &str, port: u16) -> Result<(), String> {
    let addr: std::net::IpAddr = listen_on.parse().map_err(|_| format!("{listen_on:?} is not an IP address"))?;
    std::net::TcpListener::bind((addr, port)).map(drop).map_err(|e| format!("port {port} is not available on {listen_on} ({e}). Another program may be using it; choose a different port."))
}

#[cfg(windows)]
fn no_console_window(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn no_console_window(_cmd: &mut Command) {}

/// One login, as the server lists it. Never a password.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteUser {
    pub name: String,
    pub readonly: bool,
}

/// Runs `lexmechanic_srv users ...` against the app's login database.
pub struct UsersTool {
    pub bin: PathBuf,
    pub userdb: PathBuf,
}

impl UsersTool {
    /// `users <sub> <flags> --userdb <db> -- <positionals>`. The `--` keeps a user name
    /// that begins with a hyphen from being read as an option (the server also refuses
    /// such names, but a list of existing users can come from an older database).
    fn run(&self, sub: &str, flags: &[&str], positionals: &[&str], stdin: Option<&str>) -> Result<String, String> {
        let mut cmd = Command::new(&self.bin);
        cmd.arg("users").arg(sub).args(flags).arg("--userdb").arg(&self.userdb).arg("--").args(positionals).stdout(Stdio::piped()).stderr(Stdio::piped());
        cmd.stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() });
        no_console_window(&mut cmd);
        let mut child = cmd.spawn().map_err(|e| format!("could not run {}: {e}", self.bin.display()))?;
        if let Some(text) = stdin {
            use std::io::Write;
            if let Some(mut pipe) = child.stdin.take() {
                pipe.write_all(text.as_bytes()).and_then(|_| pipe.write_all(b"\n")).map_err(|e| e.to_string())?;
            }
        }
        let out = child.wait_with_output().map_err(|e| e.to_string())?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        } else {
            Err(clean_error(&String::from_utf8_lossy(&out.stderr)))
        }
    }

    /// Every login. An app that has never had one has no database yet: that is an empty list.
    pub fn list(&self) -> Result<Vec<RemoteUser>, String> {
        if !self.userdb.exists() {
            return Ok(Vec::new());
        }
        parse_user_list(&self.run("list", &["--json"], &[], None)?)
    }

    pub fn add(&self, name: &str, password: &str, readonly: bool) -> Result<(), String> {
        check_password_text(password)?;
        let flags: &[&str] = if readonly { &["--readonly"] } else { &[] };
        self.run("add", flags, &[name], Some(password)).map(drop)
    }

    pub fn remove(&self, name: &str) -> Result<(), String> {
        self.run("remove", &[], &[name], None).map(drop)
    }

    pub fn set_password(&self, name: &str, password: &str) -> Result<(), String> {
        check_password_text(password)?;
        self.run("passwd", &[], &[name], Some(password)).map(drop)
    }

    pub fn set_readonly(&self, name: &str, readonly: bool) -> Result<(), String> {
        self.run("readonly", &[], &[name, if readonly { "set" } else { "reset" }], None).map(drop)
    }
}

/// The password goes in as one line on stdin, so it cannot hold a line break.
fn check_password_text(password: &str) -> Result<(), String> {
    if password.contains(['\r', '\n']) {
        return Err("A password cannot contain a line break.".to_string());
    }
    Ok(())
}

fn parse_user_list(json: &str) -> Result<Vec<RemoteUser>, String> {
    serde_json::from_str(json.trim()).map_err(|e| format!("unexpected user list from the server: {e}"))
}

/// `Error: No such user: "bob"` -> `No such user: "bob"`.
fn clean_error(stderr: &str) -> String {
    let text = stderr.trim();
    let text = text.strip_prefix("Error:").unwrap_or(text).trim();
    // clap's own errors lead with `error:` and trail a usage block.
    let first = text.lines().next().unwrap_or("").trim();
    let first = first.strip_prefix("error:").unwrap_or(first).trim();
    if first.is_empty() { "the user command failed".to_string() } else { first.to_string() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enabled(mode: &str) -> RemoteAccess {
        RemoteAccess { enabled: true, mode: mode.to_string(), trusted_host: "box.tailnet.ts.net".to_string(), ..RemoteAccess::default() }
    }

    #[test]
    fn disabled_remote_access_only_marks_the_window_as_the_owner() {
        let flags = RemoteAccess::default().server_flags(Path::new("/cfg/users.sqlite"), Path::new("/srv/lib"));
        assert_eq!(flags, ["--local-owner", "--userdb", "/cfg/users.sqlite"]);
    }

    #[test]
    fn tailscale_mode_names_the_host_turns_login_on_and_stays_on_loopback() {
        let ra = enabled(MODE_TAILSCALE);
        let flags = ra.server_flags(Path::new("/cfg/users.sqlite"), Path::new("/srv/lib"));
        assert!(flags.windows(2).any(|w| w == ["--trusted-host", "box.tailnet.ts.net"]));
        assert!(flags.windows(2).any(|w| w == ["--browse-root", "/srv/lib"]));
        assert!(flags.contains(&"--auth".to_string()) && flags.contains(&"--local-owner".to_string()));
        assert_eq!(ra.listen_address(), "127.0.0.1");
        assert_eq!(ra.port, 8080);
    }

    #[test]
    fn lan_mode_listens_on_every_interface_and_off_it_does_not() {
        let mut ra = enabled(MODE_LAN);
        assert_eq!(ra.listen_address(), "0.0.0.0");
        assert!(ra.validated().is_ok());
        ra.enabled = false;
        assert_eq!(ra.listen_address(), "127.0.0.1", "turned off, nothing listens beyond this machine");
    }

    #[test]
    fn the_command_and_the_address_follow_the_chosen_port() {
        let ra = RemoteAccess { port: 9090, ..enabled(MODE_TAILSCALE) };
        assert_eq!(ra.serve_command(), "tailscale serve --bg --https=443 http://127.0.0.1:9090");
        assert_eq!(ra.url().as_deref(), Some("https://box.tailnet.ts.net/"));
        let lan = RemoteAccess { trusted_host: String::new(), ..enabled(MODE_LAN) };
        assert_eq!(lan.url().as_deref(), Some("http://<this machine's address>:8080/"));
    }

    #[test]
    fn validation_normalizes_and_refuses() {
        let ok = RemoteAccess { trusted_host: "Box.Tailnet.ts.net.".to_string(), ..enabled(MODE_TAILSCALE) }.validated().unwrap();
        assert_eq!(ok.trusted_host, "box.tailnet.ts.net");
        assert!(RemoteAccess { port: 80, ..enabled(MODE_TAILSCALE) }.validated().is_err());
        assert!(RemoteAccess { trusted_host: "127.0.0.1".to_string(), ..enabled(MODE_TAILSCALE) }.validated().is_err());
        assert!(RemoteAccess { trusted_host: String::new(), ..enabled(MODE_TAILSCALE) }.validated().is_err(), "tailscale mode needs the name to enable");
        assert!(RemoteAccess { mode: "carrier-pigeon".to_string(), ..enabled(MODE_TAILSCALE) }.validated().is_err());
        assert!(RemoteAccess { listen_on: "not-an-ip".to_string(), ..enabled(MODE_LAN) }.validated().is_err());
        assert!(RemoteAccess { listen_on: "192.168.1.20".to_string(), ..enabled(MODE_LAN) }.validated().is_err(), "a single interface would strand the window");
        // Switched off, an unfilled name is fine: there is nothing to enforce.
        assert!(RemoteAccess { enabled: false, trusted_host: String::new(), ..RemoteAccess::default() }.validated().is_ok());
    }

    #[test]
    fn an_old_settings_file_without_the_key_means_off() {
        let ra: RemoteAccess = serde_json::from_str("{}").unwrap();
        assert_eq!(ra, RemoteAccess::default());
        assert!(!ra.enabled);
        assert!(ra.browse_roots.is_empty());
    }

    #[test]
    fn browse_roots_are_validated_deduplicated_and_passed_to_server() {
        let lib = if cfg!(windows) { r"C:\Books\Library" } else { "/srv/books/library" };
        let root_a = if cfg!(windows) { r"C:\Books\Inbox" } else { "/srv/books/inbox" };
        let root_b = if cfg!(windows) { r"D:\Exports" } else { "/srv/exports" };
        let ra = RemoteAccess {
            browse_roots: vec![format!("  {root_a}  "), "".to_string(), lib.to_string(), root_a.to_string(), root_b.to_string()],
            ..enabled(MODE_TAILSCALE)
        }
        .validated()
        .unwrap();
        assert_eq!(ra.browse_roots, vec![root_a, lib, root_b]);
        let flags = ra.server_flags(Path::new("/cfg/users.sqlite"), Path::new(lib));
        let roots: Vec<&str> = flags.windows(2).filter(|w| w[0] == "--browse-root").map(|w| w[1].as_str()).collect();
        // Open library leads, deduplicated against any matching extra root.
        assert_eq!(roots, vec![lib, root_a, root_b]);

        // Relative paths and `..` are rejected.
        assert!(RemoteAccess { browse_roots: vec!["relative/dir".into()], ..enabled(MODE_TAILSCALE) }.validated().is_err());
        let parent = if cfg!(windows) { r"C:\Books\..\Secret" } else { "/srv/books/../secret" };
        assert!(RemoteAccess { browse_roots: vec![parent.into()], ..enabled(MODE_TAILSCALE) }.validated().is_err());
    }

    #[test]
    fn the_tailscale_name_comes_from_self_dnsname_without_the_dot() {
        let json = r#"{"Version":"1.80","Self":{"HostName":"box","DNSName":"box.tail1234.ts.net.","Online":true},"Peer":{}}"#;
        assert_eq!(parse_tailscale_name(json).as_deref(), Some("box.tail1234.ts.net"));
        assert_eq!(parse_tailscale_name(r#"{"Self":{}}"#), None);
        assert_eq!(parse_tailscale_name("not json"), None);
        assert_eq!(parse_tailscale_name(r#"{"Self":{"DNSName":""}}"#), None);
    }

    #[test]
    fn a_port_in_use_is_reported_and_a_free_one_is_not() {
        let held = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = held.local_addr().unwrap().port();
        let err = port_is_free("127.0.0.1", port).unwrap_err();
        assert!(err.contains(&port.to_string()));
        drop(held);
        assert!(port_is_free("127.0.0.1", port).is_ok());
    }

    #[test]
    fn user_list_and_error_text_are_parsed() {
        let users = parse_user_list(r#"[{"name":"alice","readonly":false},{"name":"bob","readonly":true}]"#).unwrap();
        assert_eq!(users, vec![RemoteUser { name: "alice".into(), readonly: false }, RemoteUser { name: "bob".into(), readonly: true }]);
        assert!(parse_user_list("oops").is_err());
        assert_eq!(clean_error("Error: No such user: \"bob\"\n"), "No such user: \"bob\"");
        assert_eq!(clean_error("error: unexpected argument\n\nUsage: ..."), "unexpected argument");
        assert_eq!(clean_error(""), "the user command failed");
    }

    #[test]
    fn a_password_with_a_line_break_is_refused_before_it_reaches_the_tool() {
        let tool = UsersTool { bin: PathBuf::from("does-not-exist"), userdb: PathBuf::from("none.sqlite") };
        assert!(tool.add("alice", "a\nb", false).unwrap_err().contains("line break"));
        assert!(tool.set_password("alice", "a\r").is_err());
    }

    #[test]
    fn no_database_yet_is_no_users() {
        let dir = tempfile::tempdir().unwrap();
        let tool = UsersTool { bin: PathBuf::from("does-not-exist"), userdb: dir.path().join("none.sqlite") };
        assert_eq!(tool.list().unwrap(), Vec::new());
    }
}
