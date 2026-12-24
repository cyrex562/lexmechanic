//! `lexmechanic_srv users add|remove|passwd|list|readonly`: managing logins from
//! the command line, for a headless server and for the desktop app (which runs
//! this very command with the password on stdin).
//!
//! A password is read from **stdin or a prompt, never from the command line**:
//! an argument is visible to every user of the machine in the process list, and
//! stays in shell history. On a terminal the prompt does not echo and asks
//! twice; piped, one line is read (`printf '%s\n' "$PW" | lexmechanic_srv users
//! add alice --library /srv/books`).
//!
//! Replaces the older `--add-user NAME:PASSWORD` / `--change-password
//! NAME:PASSWORD` flags, which took the password as an argument.

use std::io::{BufRead, IsTerminal, Write};
use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};

use crate::users::UserManager;

#[derive(Parser)]
#[command(name = "lexmechanic_srv users", about = "Manage the logins of a Lexmechanic server")]
struct UsersCli {
    /// The user database file. Defaults to `server-users.sqlite` inside --library
    #[arg(long, global = true)]
    userdb: Option<PathBuf>,
    /// The library folder whose `server-users.sqlite` to use (what the server uses when started on that library)
    #[arg(long, global = true)]
    library: Option<PathBuf>,
    #[command(subcommand)]
    command: UsersCommand,
}

#[derive(Subcommand)]
enum UsersCommand {
    /// Add a user; the password is read from stdin or a prompt
    Add {
        name: String,
        /// The user may look but not change anything
        #[arg(long)]
        readonly: bool,
    },
    /// Remove a user and sign them out everywhere
    Remove { name: String },
    /// Change a user's password (read from stdin or a prompt); signs them out everywhere
    Passwd { name: String },
    /// List users
    List {
        /// Print a JSON array instead of one line per user
        #[arg(long)]
        json: bool,
    },
    /// Show, set or clear a user's read-only flag
    Readonly {
        name: String,
        /// `set`, `reset` or `show`
        action: String,
    },
}

/// Where passwords come from. A trait so the tests do not need a terminal.
pub trait PasswordSource {
    /// One password. `confirm` asks for it twice when interactive.
    fn read_password(&mut self, prompt: &str, confirm: bool) -> Result<String>;
}

/// stdin, or a no-echo prompt when stdin is a terminal.
pub struct StdPasswords;

impl PasswordSource for StdPasswords {
    fn read_password(&mut self, prompt: &str, confirm: bool) -> Result<String> {
        if std::io::stdin().is_terminal() {
            let term = console::Term::stderr();
            term.write_str(prompt)?;
            let first = term.read_secure_line()?;
            if confirm {
                term.write_str("Again: ")?;
                if term.read_secure_line()? != first {
                    bail!("the two passwords differ");
                }
            }
            return Ok(first);
        }
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line)?;
        Ok(line.trim_end_matches(['\r', '\n']).to_string())
    }
}

fn userdb_path(cli: &UsersCli) -> Result<PathBuf> {
    match (&cli.userdb, &cli.library) {
        (Some(p), _) => Ok(p.clone()),
        (None, Some(lib)) => Ok(lib.join("server-users.sqlite")),
        (None, None) => bail!("say which user database: --library <library folder> or --userdb <file>"),
    }
}

/// Runs one `users` command. `args` are what follows `users`.
pub fn run(args: impl IntoIterator<Item = String>, passwords: &mut dyn PasswordSource, out: &mut dyn Write) -> Result<()> {
    let cli = UsersCli::try_parse_from(std::iter::once("lexmechanic_srv users".to_string()).chain(args))?;
    let path = userdb_path(&cli)?;
    // `list` and `readonly show` on a database that is not there should not create one.
    let reads_only = matches!(&cli.command, UsersCommand::List { .. }) || matches!(&cli.command, UsersCommand::Readonly { action, .. } if action == "show");
    if reads_only && !path.exists() {
        bail!("no user database at {}", path.display());
    }
    let users = UserManager::new(&path).with_context(|| format!("opening {}", path.display()))?;
    match cli.command {
        UsersCommand::Add { name, readonly } => {
            let pw = passwords.read_password(&format!("Password for {name}: "), true)?;
            users.add_user(&name, &pw, readonly).map_err(anyhow::Error::msg)?;
            writeln!(out, "Added user {name:?}{}", if readonly { " (read-only)" } else { "" })?;
        }
        UsersCommand::Remove { name } => {
            if !users.remove_user(&name) {
                bail!("No such user: {name:?}");
            }
            writeln!(out, "Removed user {name:?}")?;
        }
        UsersCommand::Passwd { name } => {
            if !users.has_user(&name) {
                bail!("No such user: {name:?}");
            }
            let pw = passwords.read_password(&format!("New password for {name}: "), true)?;
            users.change_password(&name, &pw).map_err(anyhow::Error::msg)?;
            writeln!(out, "Changed password for {name:?}; it is signed out everywhere")?;
        }
        UsersCommand::List { json } => {
            let list = users.list_users();
            if json {
                writeln!(out, "{}", serde_json::to_string(&list)?)?;
            } else {
                for u in list {
                    writeln!(out, "{}\t{}", u.name, if u.readonly { "read-only" } else { "read-write" })?;
                }
            }
        }
        UsersCommand::Readonly { name, action } => {
            if !users.has_user(&name) {
                bail!("No such user: {name:?}");
            }
            match action.as_str() {
                "set" => users.set_readonly(&name, true),
                "reset" => users.set_readonly(&name, false),
                "show" => {}
                other => bail!("{other:?} is not an action (expected set, reset or show)"),
            }
            writeln!(out, "{}", if users.is_readonly(&name) { "read-only" } else { "read-write" })?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixed(Vec<&'static str>);
    impl PasswordSource for Fixed {
        fn read_password(&mut self, _: &str, _: bool) -> Result<String> {
            Ok(self.0.remove(0).to_string())
        }
    }

    fn run_args(args: &[&str], pw: Vec<&'static str>) -> Result<String> {
        let mut out = Vec::new();
        run(args.iter().map(|s| s.to_string()), &mut Fixed(pw), &mut out)?;
        Ok(String::from_utf8(out).unwrap())
    }

    #[test]
    fn add_list_passwd_readonly_remove() {
        let dir = tempfile::tempdir().unwrap();
        let lib = dir.path().to_str().unwrap();
        run_args(&["add", "alice", "--library", lib], vec!["hunter2"]).unwrap();
        run_args(&["add", "bob", "--readonly", "--library", lib], vec!["swordfish"]).unwrap();
        let listed = run_args(&["list", "--library", lib], vec![]).unwrap();
        assert_eq!(listed, "alice\tread-write\nbob\tread-only\n");
        assert_eq!(run_args(&["list", "--json", "--library", lib], vec![]).unwrap().trim(), r#"[{"name":"alice","readonly":false},{"name":"bob","readonly":true}]"#);

        run_args(&["passwd", "alice", "--library", lib], vec!["new-password"]).unwrap();
        let users = UserManager::new(&dir.path().join("server-users.sqlite")).unwrap();
        assert!(users.verify("alice", "new-password") && !users.verify("alice", "hunter2"));
        assert_eq!(run_args(&["readonly", "alice", "set", "--library", lib], vec![]).unwrap().trim(), "read-only");
        assert_eq!(run_args(&["readonly", "alice", "reset", "--library", lib], vec![]).unwrap().trim(), "read-write");
        run_args(&["remove", "bob", "--library", lib], vec![]).unwrap();
        assert!(run_args(&["remove", "bob", "--library", lib], vec![]).is_err());
        assert_eq!(run_args(&["list", "--library", lib], vec![]).unwrap(), "alice\tread-write\n");
    }

    #[test]
    fn a_name_after_double_dash_is_a_name_and_one_with_a_leading_hyphen_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let lib = dir.path().to_str().unwrap();
        // The form the desktop app uses: options, then `--`, then the names.
        run_args(&["add", "--library", lib, "--", "carol"], vec!["hunter2"]).unwrap();
        assert_eq!(run_args(&["readonly", "--library", lib, "--", "carol", "set"], vec![]).unwrap().trim(), "read-only");
        // A hyphen-led name is rejected as a name, never taken as an option.
        let err = run_args(&["add", "--library", lib, "--", "--readonly"], vec!["hunter2"]).unwrap_err().to_string();
        assert!(err.contains("hyphen"), "{err}");
        assert_eq!(run_args(&["list", "--library", lib], vec![]).unwrap(), "carol\tread-only\n");
    }

    #[test]
    fn the_password_is_never_an_argument() {
        let dir = tempfile::tempdir().unwrap();
        let lib = dir.path().to_str().unwrap();
        // A second positional would be the old `NAME:PASSWORD` habit; it is refused, not accepted.
        assert!(run_args(&["add", "alice", "hunter2", "--library", lib], vec!["x"]).is_err());
        assert!(run_args(&["add", "alice:hunter2"], vec!["x"]).is_err(), "and with no database named, nothing is created");
    }

    #[test]
    fn list_does_not_create_a_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("none.sqlite");
        assert!(run_args(&["list", "--userdb", path.to_str().unwrap()], vec![]).is_err());
        assert!(!path.exists());
    }

    #[test]
    fn an_empty_password_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        assert!(run_args(&["add", "alice", "--library", dir.path().to_str().unwrap()], vec![""]).is_err());
    }
}
