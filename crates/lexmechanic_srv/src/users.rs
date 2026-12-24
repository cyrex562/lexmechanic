//! Port of `calibre.srv.users`'s `UserManager` -- the server's user
//! credential store.
//!
//! # `rusqlite`, not `apsw`
//!
//! Upstream uses `apsw` (a different Python SQLite binding) for this
//! one file; every other SQLite access anywhere in this workspace goes
//! through `rusqlite`, so this port does too. Same schema, same SQL.
//!
//! # Passwords are stored as argon2id hashes
//!
//! Upstream keeps the plaintext, because HTTP Digest authentication needs the
//! server to rebuild the client's response hash from it. This port implements
//! Basic authentication and its own login sessions, never Digest, so that
//! reason does not apply here and the plaintext would be pure liability: the
//! database sits next to the library, which is often on a NAS share.
//!
//! The `pw` column holds an argon2id PHC string (default parameters, a random
//! salt per password). A database written by an older build, or by calibre
//! itself, has plaintext in that column; [`UserManager::new`] hashes those rows
//! in place, once, in a transaction. **The migration is one-way:** a
//! `users.sqlite` that calibre's own server also reads stops working there
//! afterwards (it compares the column to the plaintext digest input), so do not
//! point both servers at one file. There is deliberately no accessor that
//! returns a password -- [`UserManager::verify`] is the only way to use one.
//!
//! # Login sessions
//!
//! The `sessions` table (created alongside `users`, so a database from
//! upstream gains it on first open) holds the SHA-256 of each browser login
//! token, never the token. See [`UserManager::create_session`].
//!
//! # Not yet ported
//!
//! `restriction`/`misc_data` (per-user library-access restrictions and
//! the `allow_change_password_via_http` flag) are kept as schema
//! columns (for forward/backward compatibility with upstream's own
//! `userdb` files) but not exposed through any accessor yet. **Library
//! restrictions are not enforced**: they are search expressions that would
//! have to narrow every one of the ~150 routes that reads books, and this
//! server's per-library routes do not share a place to do that. Read-only
//! users ARE enforced (`route_access`). `session_data`
//! (issue #500, part of the #432 browser-UI epic) IS now real --
//! [`UserManager::get_session_data`]/[`UserManager::set_session_data`],
//! backing `lexmechanic_srv::ajax`'s `GET`/`POST /ajax/session-data`. `user_data`
//! (the bulk get/set-all-users property) also isn't ported; `add_user`/
//! `remove_user`/single-user accessors cover everything
//! `manage_users_cli.py`-equivalent tooling would need for now.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::Argon2;
use base64::Engine;
use rand_core::{OsRng, RngCore};
use rusqlite::{Connection, OptionalExtension};
use sha2::{Digest, Sha256};

/// A login session that has not been used for this long is gone.
pub const SESSION_IDLE_SECS: i64 = 30 * 24 * 60 * 60;

/// `last_seen` is written at most this often, so a page that fires twenty
/// requests does not turn into twenty database writes.
const SESSION_TOUCH_SECS: i64 = 60;

fn unix_now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// Hashes `password` as an argon2id PHC string with the crate's default
/// parameters and a fresh random salt.
fn hash_password(password: &str) -> Result<String, String> {
    let salt = SaltString::generate(&mut OsRng);
    Argon2::default().hash_password(password.as_bytes(), &salt).map(|h| h.to_string()).map_err(|e| format!("could not hash the password: {e}"))
}

/// A valid hash of a password nobody knows. [`UserManager::verify`] checks
/// against it for a name that does not exist, so that "no such user" costs
/// the same argon2 run as "wrong password" and the response time does not tell
/// a stranger which names are real.
fn dummy_hash() -> &'static str {
    static DUMMY: OnceLock<String> = OnceLock::new();
    DUMMY.get_or_init(|| {
        let mut junk = [0u8; 24];
        OsRng.fill_bytes(&mut junk);
        hash_password(&base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(junk)).expect("hashing a constant cannot fail")
    })
}

/// SHA-256 of a session token, hex. Only this is stored.
fn token_digest(token: &str) -> String {
    Sha256::digest(token.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

/// One row of the user list: never includes the password or its hash.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct UserInfo {
    pub name: String,
    pub readonly: bool,
}

/// Port of `validate_username`.
pub fn validate_username(username: &str) -> Option<String> {
    // A leading hyphen would be read as an option by any command line that takes the
    // name as an argument (the `users` command, and the desktop app calling it).
    if username.starts_with('-') {
        return Some("A username cannot start with a hyphen".to_string());
    }
    if username.chars().any(|c| !(c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == ' ')) {
        return Some(
            "For maximum compatibility you should use only the letters A-Z, the numbers 0-9, spaces, underscores and hyphens in the username"
                .to_string(),
        );
    }
    None
}

/// Whether `pw` is a complete argon2 PHC hash string (algorithm, parameters, salt
/// and hash), not merely something that starts like one.
fn is_argon2_hash(pw: &str) -> bool {
    argon2::password_hash::PasswordHash::new(pw).is_ok_and(|h| h.algorithm.as_str().starts_with("argon2") && h.hash.is_some() && h.salt.is_some())
}

/// Port of `validate_password`.
pub fn validate_password(pw: &str) -> Option<String> {
    if pw.is_empty() {
        return Some("Empty passwords are not allowed".to_string());
    }
    if !pw.is_ascii() {
        return Some("The password must contain only ASCII (English) characters and symbols".to_string());
    }
    None
}

/// Port of `UserManager`.
pub struct UserManager {
    conn: Mutex<Connection>,
}

impl UserManager {
    /// Port of `UserManager.__init__` + the lazy `conn` property's
    /// schema-creation code (done eagerly here instead of on first
    /// access -- no behavioral difference, `rusqlite::Connection` is
    /// already a real connection object with nothing to lazily defer).
    pub fn new(path: &Path) -> anyhow::Result<UserManager> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        let user_version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if user_version == 0 {
            conn.execute_batch(
                r#"
                CREATE TABLE users (
                    id INTEGER PRIMARY KEY,
                    name TEXT NOT NULL,
                    pw TEXT NOT NULL,
                    timestamp TEXT DEFAULT CURRENT_TIMESTAMP,
                    session_data TEXT NOT NULL DEFAULT "{}",
                    restriction TEXT NOT NULL DEFAULT "{}",
                    readonly TEXT NOT NULL DEFAULT "n",
                    misc_data TEXT NOT NULL DEFAULT "{}",
                    UNIQUE(name)
                );
                PRAGMA user_version=1;
                "#,
            )?;
        }
        // Not behind `user_version`: that number belongs to upstream's own
        // schema, and a database that calibre created gets this table too.
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS sessions (
                token_hash TEXT PRIMARY KEY,
                user TEXT NOT NULL,
                created INTEGER NOT NULL,
                last_seen INTEGER NOT NULL,
                user_agent TEXT NOT NULL DEFAULT ''
            );
            CREATE INDEX IF NOT EXISTS sessions_user ON sessions(user);
            "#,
        )?;
        let mgr = UserManager { conn: Mutex::new(conn) };
        mgr.hash_plaintext_passwords()?;
        Ok(mgr)
    }

    /// Hashes every `pw` that is not already a PHC hash string, in one
    /// transaction: either every row is migrated or none is, so a crash cannot
    /// leave a database that is half plaintext and looks finished.
    fn hash_plaintext_passwords(&self) -> anyhow::Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let plain: Vec<(i64, String)> = {
            let mut stmt = conn.prepare("SELECT id, pw FROM users")?;
            let rows: Vec<(i64, String)> = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
            // A real parse, not a prefix test: SQLite's LIKE is case-insensitive, so
            // `$ARGON2...` as a plaintext password would have been "already hashed" and
            // then never matched anything. Only a value that parses as a PHC hash is one.
            rows.into_iter().filter(|(_, pw)| !is_argon2_hash(pw)).collect()
        };
        if plain.is_empty() {
            return Ok(());
        }
        let tx = conn.transaction()?;
        for (id, pw) in plain {
            let hashed = hash_password(&pw).map_err(anyhow::Error::msg)?;
            tx.execute("UPDATE users SET pw=?1 WHERE id=?2", rusqlite::params![hashed, id])?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Convenience constructor matching upstream's own default path
    /// (`config_dir/server-users.sqlite`) -- `config_dir` isn't ported
    /// anywhere in this workspace (see other modules' own notes on that
    /// gap), so the caller supplies it explicitly.
    pub fn with_default_path(config_dir: &Path) -> anyhow::Result<UserManager> {
        Self::new(&config_dir.join("server-users.sqlite"))
    }

    /// Whether `password` is `username`'s password.
    ///
    /// Replaces upstream's `get`, which handed the stored password back for the
    /// caller to compare. There is nothing to hand back now, and a comparison
    /// done outside this module would not be constant-time.
    ///
    /// An unknown name is checked against [`dummy_hash`], so the work done does
    /// not depend on whether the user exists.
    pub fn verify(&self, username: &str, password: &str) -> bool {
        let stored: Option<String> = {
            let conn = self.conn.lock().unwrap();
            conn.query_row("SELECT pw FROM users WHERE name=?1", [username], |row| row.get(0)).ok()
        };
        let known = stored.is_some();
        let hash = stored.unwrap_or_else(|| dummy_hash().to_string());
        let Ok(parsed) = PasswordHash::new(&hash) else { return false };
        let ok = Argon2::default().verify_password(password.as_bytes(), &parsed).is_ok();
        ok && known
    }

    /// Port of `has_user`.
    pub fn has_user(&self, username: &str) -> bool {
        let conn = self.conn.lock().unwrap();
        conn.query_row("SELECT 1 FROM users WHERE name=?1", [username], |_| Ok(())).optional().ok().flatten().is_some()
    }

    /// Port of `get_session_data`: the user's stored client-prefs
    /// blob, or an empty object if the user doesn't exist or has never
    /// saved anything (matches upstream's own "no rows -> `{}`, not an
    /// error" behavior -- `session_data`'s own column default is
    /// already `"{}"`, so an existing user with no real data also
    /// falls out of this the same way).
    pub fn get_session_data(&self, username: &str) -> serde_json::Value {
        let conn = self.conn.lock().unwrap();
        let raw: Option<String> = conn.query_row("SELECT session_data FROM users WHERE name=?1", [username], |row| row.get(0)).ok();
        raw.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_else(|| serde_json::json!({}))
    }

    /// Port of `set_session_data`: overwrites the whole stored blob.
    /// Upstream's own endpoint (`interface-data/set-session-data`)
    /// merges `new_data` into the existing dict before calling this --
    /// that merge is the caller's job here too (matching upstream's own
    /// split between the endpoint doing the merge and this method just
    /// doing the write), see `lexmechanic_srv::ajax`'s own session-data
    /// handler. A `username` that doesn't exist is silently a no-op
    /// (`UPDATE` affecting zero rows is not an error), matching
    /// upstream's own anonymous-user no-op (`if rd.username: ...`).
    pub fn set_session_data(&self, username: &str, data: &serde_json::Value) -> anyhow::Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("UPDATE users SET session_data=?1 WHERE name=?2", (data.to_string(), username))?;
        Ok(())
    }

    fn validate_username_for_add(&self, username: &str) -> Option<String> {
        if self.has_user(username) {
            return Some(format!("The username {username} already exists"));
        }
        validate_username(username)
    }

    /// Port of `add_user`.
    pub fn add_user(&self, username: &str, pw: &str, readonly: bool) -> Result<(), String> {
        if let Some(msg) = self.validate_username_for_add(username).or_else(|| validate_password(pw)) {
            return Err(msg);
        }
        let hashed = hash_password(pw)?;
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO users (name, pw, restriction, readonly, misc_data) VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![username, hashed, "{}", if readonly { "y" } else { "n" }, r#"{"allow_change_password_via_http": true}"#],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Port of `remove_user`: `true` if a user was actually removed.
    pub fn remove_user(&self, username: &str) -> bool {
        let conn = self.conn.lock().unwrap();
        let removed = conn.execute("DELETE FROM users WHERE name=?1", [username]).map(|n| n > 0).unwrap_or(false);
        // A removed user must not stay signed in on a phone somewhere.
        let _ = conn.execute("DELETE FROM sessions WHERE user=?1", [username]);
        removed
    }

    /// Every user, with the read-only flag, in name order. Never the passwords.
    pub fn list_users(&self) -> Vec<UserInfo> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT name, readonly FROM users ORDER BY name COLLATE NOCASE").unwrap();
        let rows = stmt.query_map([], |row| Ok(UserInfo { name: row.get(0)?, readonly: row.get::<_, String>(1)? == "y" })).unwrap();
        rows.filter_map(Result::ok).collect()
    }

    /// Port of the `all_user_names` property.
    pub fn all_user_names(&self) -> Vec<String> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT name FROM users").unwrap();
        let rows = stmt.query_map([], |row| row.get::<_, String>(0)).unwrap();
        rows.filter_map(Result::ok).collect()
    }

    /// Port of `is_readonly`.
    pub fn is_readonly(&self, username: &str) -> bool {
        let conn = self.conn.lock().unwrap();
        conn.query_row("SELECT readonly FROM users WHERE name=?1", [username], |row| row.get::<_, String>(0))
            .map(|v| v == "y")
            .unwrap_or(false)
    }

    /// Port of `set_readonly`.
    pub fn set_readonly(&self, username: &str, value: bool) {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute("UPDATE users SET readonly=?1 WHERE name=?2", rusqlite::params![if value { "y" } else { "n" }, username]);
    }

    /// Port of `change_password`.
    pub fn change_password(&self, username: &str, pw: &str) -> Result<(), String> {
        if let Some(msg) = validate_password(pw) {
            return Err(msg);
        }
        let hashed = hash_password(pw)?;
        let conn = self.conn.lock().unwrap();
        let n = conn.execute("UPDATE users SET pw=?1 WHERE name=?2", rusqlite::params![hashed, username]).map_err(|e| e.to_string())?;
        if n == 0 {
            return Err(format!("No such user: {username}"));
        }
        // Whoever held the old password -- or a stolen cookie -- is signed out.
        let _ = conn.execute("DELETE FROM sessions WHERE user=?1", [username]);
        Ok(())
    }

    /// Starts a login session for `username` and returns its token: 256 random
    /// bits, base64url. Only the token's SHA-256 is stored, so a copy of the
    /// database cannot be turned into a logged-in browser.
    pub fn create_session(&self, username: &str, user_agent: &str) -> anyhow::Result<String> {
        self.create_session_at(username, user_agent, unix_now())
    }

    pub(crate) fn create_session_at(&self, username: &str, user_agent: &str, now: i64) -> anyhow::Result<String> {
        let mut raw = [0u8; 32];
        OsRng.fill_bytes(&mut raw);
        let token = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw);
        // A User-Agent is attacker-controlled text that ends up in a table an
        // owner may list; cap it.
        let ua: String = user_agent.chars().take(200).collect();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO sessions (token_hash, user, created, last_seen, user_agent) VALUES (?1, ?2, ?3, ?3, ?4)",
            rusqlite::params![token_digest(&token), username, now, ua],
        )?;
        // Sessions nobody has used for the idle limit are dead weight.
        let _ = conn.execute("DELETE FROM sessions WHERE last_seen < ?1", [now - SESSION_IDLE_SECS]);
        Ok(token)
    }

    /// The user a session token belongs to, or `None` for an unknown, expired
    /// or orphaned token. A hit refreshes `last_seen` (at most once a minute).
    pub fn session_user(&self, token: &str) -> Option<String> {
        self.session_user_at(token, unix_now())
    }

    pub(crate) fn session_user_at(&self, token: &str, now: i64) -> Option<String> {
        let digest = token_digest(token);
        let conn = self.conn.lock().unwrap();
        let (user, last_seen): (String, i64) =
            conn.query_row("SELECT user, last_seen FROM sessions WHERE token_hash=?1", [&digest], |r| Ok((r.get(0)?, r.get(1)?))).optional().ok().flatten()?;
        if now - last_seen > SESSION_IDLE_SECS {
            let _ = conn.execute("DELETE FROM sessions WHERE token_hash=?1", [&digest]);
            return None;
        }
        let exists = conn.query_row("SELECT 1 FROM users WHERE name=?1", [&user], |_| Ok(())).optional().ok().flatten().is_some();
        if !exists {
            let _ = conn.execute("DELETE FROM sessions WHERE token_hash=?1", [&digest]);
            return None;
        }
        if now - last_seen >= SESSION_TOUCH_SECS {
            let _ = conn.execute("UPDATE sessions SET last_seen=?1 WHERE token_hash=?2", rusqlite::params![now, digest]);
        }
        Some(user)
    }

    /// Ends one session (sign out).
    pub fn delete_session(&self, token: &str) {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute("DELETE FROM sessions WHERE token_hash=?1", [token_digest(token)]);
    }

    /// How many sessions `username` has open.
    pub fn session_count(&self, username: &str) -> usize {
        let conn = self.conn.lock().unwrap();
        conn.query_row("SELECT COUNT(*) FROM sessions WHERE user=?1", [username], |r| r.get::<_, i64>(0)).unwrap_or(0) as usize
    }
}

/// Upstream's own default (`config_dir/server-users.sqlite`), exposed
/// so callers that already have a `config_dir` don't need to hand-build
/// the path themselves. See [`UserManager::with_default_path`].
pub fn default_userdb_path(config_dir: &Path) -> PathBuf {
    config_dir.join("server-users.sqlite")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_manager() -> (tempfile::TempDir, UserManager) {
        let dir = tempfile::tempdir().unwrap();
        let mgr = UserManager::new(&dir.path().join("users.sqlite")).unwrap();
        (dir, mgr)
    }

    #[test]
    fn add_get_and_remove_a_user() {
        let (_dir, mgr) = test_manager();
        assert!(!mgr.has_user("alice"));
        mgr.add_user("alice", "hunter2", false).unwrap();
        assert!(mgr.has_user("alice"));
        assert!(mgr.verify("alice", "hunter2"));
        assert_eq!(mgr.all_user_names(), vec!["alice".to_string()]);
        assert!(mgr.remove_user("alice"));
        assert!(!mgr.has_user("alice"));
        assert!(!mgr.remove_user("alice"));
    }

    #[test]
    fn session_data_defaults_to_an_empty_object() {
        let (_dir, mgr) = test_manager();
        mgr.add_user("alice", "hunter2", false).unwrap();
        assert_eq!(mgr.get_session_data("alice"), serde_json::json!({}));
    }

    #[test]
    fn session_data_round_trips_through_set_and_get() {
        let (_dir, mgr) = test_manager();
        mgr.add_user("alice", "hunter2", false).unwrap();
        mgr.set_session_data("alice", &serde_json::json!({"font_size": 16, "theme": "dark"})).unwrap();
        assert_eq!(mgr.get_session_data("alice"), serde_json::json!({"font_size": 16, "theme": "dark"}));
    }

    #[test]
    fn set_session_data_for_an_unknown_user_is_a_silent_no_op() {
        let (_dir, mgr) = test_manager();
        // Matches upstream's own anonymous-user no-op -- an UPDATE
        // affecting zero rows is not an error here either.
        mgr.set_session_data("nobody", &serde_json::json!({"x": 1})).unwrap();
        assert_eq!(mgr.get_session_data("nobody"), serde_json::json!({}));
    }

    #[test]
    fn get_session_data_for_an_unknown_user_is_an_empty_object() {
        let (_dir, mgr) = test_manager();
        assert_eq!(mgr.get_session_data("nobody"), serde_json::json!({}));
    }

    #[test]
    fn add_user_rejects_a_duplicate_username() {
        let (_dir, mgr) = test_manager();
        mgr.add_user("alice", "hunter2", false).unwrap();
        let err = mgr.add_user("alice", "different", false).unwrap_err();
        assert!(err.contains("already exists"));
    }

    #[test]
    fn add_user_rejects_an_empty_password() {
        let (_dir, mgr) = test_manager();
        assert!(mgr.add_user("alice", "", false).is_err());
    }

    #[test]
    fn add_user_rejects_a_non_ascii_password() {
        let (_dir, mgr) = test_manager();
        assert!(mgr.add_user("alice", "h\u{00fc}nter2", false).is_err());
    }

    #[test]
    fn a_leading_hyphen_is_not_a_username() {
        assert!(validate_username("-rf").is_some());
        assert!(validate_username("--help").is_some());
        assert!(validate_username("a-b").is_none());
    }

    #[test]
    fn migration_hashes_look_alikes_and_leaves_real_hashes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("users.sqlite");
        let real = hash_password("hunter2").unwrap();
        {
            let mgr = UserManager::new(&path).unwrap();
            mgr.add_user("real", "x", false).unwrap();
            let conn = mgr.conn.lock().unwrap();
            conn.execute("UPDATE users SET pw=?1 WHERE name='real'", [&real]).unwrap();
            // Plaintext passwords that merely look like a hash prefix, in either case.
            conn.execute("INSERT INTO users (name, pw, restriction, readonly, misc_data) VALUES ('upper', '$ARGON2id$notreal', '{}', 'n', '{}')", []).unwrap();
            conn.execute("INSERT INTO users (name, pw, restriction, readonly, misc_data) VALUES ('lower', '$argon2id-but-plain', '{}', 'n', '{}')", []).unwrap();
        }
        let mgr = UserManager::new(&path).unwrap();
        assert!(mgr.verify("real", "hunter2"), "a real hash is untouched");
        assert!(mgr.verify("upper", "$ARGON2id$notreal"));
        assert!(mgr.verify("lower", "$argon2id-but-plain"));
    }

    #[test]
    fn validate_username_rejects_disallowed_characters() {
        assert!(validate_username("valid_name-123").is_none());
        assert!(validate_username("bad/name").is_some());
    }

    #[test]
    fn readonly_flag_round_trips() {
        let (_dir, mgr) = test_manager();
        mgr.add_user("alice", "hunter2", false).unwrap();
        assert!(!mgr.is_readonly("alice"));
        mgr.set_readonly("alice", true);
        assert!(mgr.is_readonly("alice"));
    }

    #[test]
    fn change_password_updates_the_stored_password() {
        let (_dir, mgr) = test_manager();
        mgr.add_user("alice", "hunter2", false).unwrap();
        mgr.change_password("alice", "new-password").unwrap();
        assert!(mgr.verify("alice", "new-password"));
        assert!(!mgr.verify("alice", "hunter2"));
    }

    #[test]
    fn change_password_errors_for_an_unknown_user() {
        let (_dir, mgr) = test_manager();
        assert!(mgr.change_password("nobody", "hunter2").is_err());
    }

    #[test]
    fn reopening_the_same_database_preserves_users() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("users.sqlite");
        {
            let mgr = UserManager::new(&path).unwrap();
            mgr.add_user("alice", "hunter2", false).unwrap();
        }
        let mgr2 = UserManager::new(&path).unwrap();
        assert!(mgr2.verify("alice", "hunter2"));
    }

    fn stored_pw(path: &Path, name: &str) -> String {
        Connection::open(path).unwrap().query_row("SELECT pw FROM users WHERE name=?1", [name], |r| r.get(0)).unwrap()
    }

    #[test]
    fn passwords_are_stored_as_argon2id_phc_strings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("users.sqlite");
        let mgr = UserManager::new(&path).unwrap();
        mgr.add_user("alice", "hunter2", false).unwrap();
        let stored = stored_pw(&path, "alice");
        assert!(stored.starts_with("$argon2id$"), "{stored}");
        assert!(!stored.contains("hunter2"));
        // Two users with the same password do not share a hash: the salt is per password.
        mgr.add_user("bob", "hunter2", false).unwrap();
        assert_ne!(stored, stored_pw(&path, "bob"));
    }

    #[test]
    fn plaintext_rows_are_migrated_once_on_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("users.sqlite");
        {
            // The shape upstream (or an older build of this one) leaves behind.
            let mgr = UserManager::new(&path).unwrap();
            mgr.add_user("alice", "placeholder", false).unwrap();
            let conn = Connection::open(&path).unwrap();
            conn.execute("UPDATE users SET pw='hunter2' WHERE name='alice'", []).unwrap();
            conn.execute("INSERT INTO users (name, pw) VALUES ('bob', 'swordfish')", []).unwrap();
        }
        assert_eq!(stored_pw(&path, "alice"), "hunter2");
        let mgr = UserManager::new(&path).unwrap();
        let alice = stored_pw(&path, "alice");
        let bob = stored_pw(&path, "bob");
        assert!(alice.starts_with("$argon2id$") && bob.starts_with("$argon2id$"));
        assert!(mgr.verify("alice", "hunter2"));
        assert!(mgr.verify("bob", "swordfish"));
        assert!(!mgr.verify("bob", "hunter2"));
        // Opening again leaves the (already hashed) rows alone rather than hashing the hashes.
        drop(mgr);
        let mgr = UserManager::new(&path).unwrap();
        assert_eq!(stored_pw(&path, "alice"), alice);
        assert!(mgr.verify("alice", "hunter2"));
    }

    #[test]
    fn verify_accepts_the_right_password_only() {
        let (_dir, mgr) = test_manager();
        mgr.add_user("alice", "hunter2", false).unwrap();
        assert!(mgr.verify("alice", "hunter2"));
        assert!(!mgr.verify("alice", "hunter3"));
        assert!(!mgr.verify("alice", ""));
        assert!(!mgr.verify("Alice", "hunter2"));
    }

    #[test]
    fn an_unknown_user_still_costs_an_argon2_run() {
        let (_dir, mgr) = test_manager();
        mgr.add_user("alice", "hunter2", false).unwrap();
        // Warm the lazily built dummy hash so it is not part of the measurement.
        let _ = mgr.verify("nobody", "x");
        let time = |user: &str| {
            let started = std::time::Instant::now();
            assert!(!mgr.verify(user, "wrong-password"));
            started.elapsed()
        };
        let known = time("alice");
        let unknown = time("nobody");
        // Without the dummy run an unknown name returns in microseconds; with it,
        // the two are the same order of magnitude.
        assert!(unknown * 4 > known, "unknown user answered in {unknown:?} against {known:?} for a known one");
        // And the dummy is a real argon2 hash, which is what makes that so.
        assert!(dummy_hash().starts_with("$argon2id$"));
    }

    #[test]
    fn a_session_token_is_stored_only_as_a_hash() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("users.sqlite");
        let mgr = UserManager::new(&path).unwrap();
        mgr.add_user("alice", "hunter2", false).unwrap();
        let token = mgr.create_session("alice", "test-agent").unwrap();
        assert_eq!(token.len(), 43, "256 bits of base64url");
        let stored: String = Connection::open(&path).unwrap().query_row("SELECT token_hash FROM sessions", [], |r| r.get(0)).unwrap();
        assert_ne!(stored, token);
        assert_eq!(stored, token_digest(&token));
        assert_eq!(mgr.session_user(&token).as_deref(), Some("alice"));
        assert_eq!(mgr.session_user("not-a-token"), None);
    }

    #[test]
    fn an_idle_session_expires_after_thirty_days() {
        let (_dir, mgr) = test_manager();
        mgr.add_user("alice", "hunter2", false).unwrap();
        let t0 = 1_700_000_000;
        let token = mgr.create_session_at("alice", "ua", t0).unwrap();
        assert_eq!(mgr.session_user_at(&token, t0 + SESSION_IDLE_SECS - 10).as_deref(), Some("alice"));
        // Use pushed last_seen forward; idle is measured from the last use.
        assert_eq!(mgr.session_user_at(&token, t0 + SESSION_IDLE_SECS + 5).as_deref(), Some("alice"));
        let stale = mgr.create_session_at("alice", "ua", t0).unwrap();
        assert_eq!(mgr.session_user_at(&stale, t0 + SESSION_IDLE_SECS + 1), None);
        // Gone for good, not just refused once.
        assert_eq!(mgr.session_user_at(&stale, t0 + 5), None);
    }

    #[test]
    fn last_seen_is_refreshed_at_most_once_a_minute() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("users.sqlite");
        let mgr = UserManager::new(&path).unwrap();
        mgr.add_user("alice", "hunter2", false).unwrap();
        let t0 = 1_700_000_000;
        let token = mgr.create_session_at("alice", "ua", t0).unwrap();
        let last_seen = || -> i64 { Connection::open(&path).unwrap().query_row("SELECT last_seen FROM sessions", [], |r| r.get(0)).unwrap() };
        mgr.session_user_at(&token, t0 + 30);
        assert_eq!(last_seen(), t0);
        mgr.session_user_at(&token, t0 + 61);
        assert_eq!(last_seen(), t0 + 61);
    }

    #[test]
    fn changing_a_password_or_removing_a_user_ends_their_sessions() {
        let (_dir, mgr) = test_manager();
        mgr.add_user("alice", "hunter2", false).unwrap();
        mgr.add_user("bob", "swordfish", false).unwrap();
        let a = mgr.create_session("alice", "ua").unwrap();
        let b = mgr.create_session("bob", "ua").unwrap();
        mgr.change_password("alice", "new-password").unwrap();
        assert_eq!(mgr.session_user(&a), None);
        assert_eq!(mgr.session_user(&b).as_deref(), Some("bob"), "another user is untouched");
        assert!(mgr.remove_user("bob"));
        assert_eq!(mgr.session_user(&b), None);
        assert_eq!(mgr.session_count("bob"), 0);
    }

    #[test]
    fn list_users_reports_the_flag_and_nothing_secret() {
        let (_dir, mgr) = test_manager();
        mgr.add_user("bob", "swordfish", true).unwrap();
        mgr.add_user("alice", "hunter2", false).unwrap();
        assert_eq!(mgr.list_users(), vec![UserInfo { name: "alice".into(), readonly: false }, UserInfo { name: "bob".into(), readonly: true }]);
    }
}
