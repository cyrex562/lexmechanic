//! A minimal standalone entry point for this increment's content
//! server. Port of neither `standalone.py` nor `embedded.py` exactly --
//! upstream's process-management machinery there (multi-worker process
//! pools, GUI-embedded server lifecycle) is out of scope for now; this
//! is just enough to run [`lexmechanic_srv::router`] over TCP.
//!
//! `lexmechanic_srv users add|remove|passwd|list|readonly` manages logins (see
//! `lexmechanic_srv::users_cli`): a narrow subset of `manage_users_cli.py`'s real
//! subcommands, with the password read from stdin or a prompt, never from argv.
//! Not ported: `change_set_password` (`is_allowed_to_change_password_via_http`
//! needs the `misc_data` column `users.rs` doesn't expose yet) and `libraries`
//! (per-library restriction, which this crate does not enforce).
//!
//! Remote access -- `--trusted-host`, `--trusted-proxy`, `--listen-on` beyond
//! loopback -- is configured by flags alone; see `docs/REMOTE_ACCESS.md`. The
//! server refuses to start in those modes when there is no user to log in as.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use clap::Parser;

use lexmechanic_db::cache::Cache;
use lexmechanic_srv::{opts::ServerOptions, router, AppState};

#[derive(Parser)]
#[command(about = "Lexmechanic content server")]
struct Cli {
    /// Path to the calibre library to serve. This one is the *default*
    /// library: it also holds the server's own state (the user
    /// database, reader profiles, news schedules), so it is a
    /// positional rather than one of `--library`'s equals.
    library_path: PathBuf,
    /// Serve an additional library, addressed by `library_id` in every
    /// URL that takes one. Repeatable.
    ///
    /// Separate from the positional so that the default library --
    /// the one that owns server-side state and answers a request naming
    /// no library -- stays unambiguous. `library_id` comes from the
    /// folder's own name (`library_broker::library_id_from_path`).
    #[arg(long = "library")]
    extra_libraries: Vec<PathBuf>,
    /// Path to a real Piper .onnx voice model (its sibling .json config is used automatically) -- enables the reader's "Read aloud" TTS feature (issue #756) when set
    #[arg(long)]
    tts_voice: Option<PathBuf>,
    /// Directory of installed third-party WASM plugins (issue #800). Unset means no plugins are loaded, which is the default.
    #[arg(long)]
    plugin_dir: Option<PathBuf>,

    /// A directory of installable plugin packages -- a repo folder or
    /// git submodule, not a hosted index (#816 item 1.14).
    #[arg(long)]
    plugin_catalog_dir: Option<PathBuf>,
    #[command(flatten)]
    opts: ServerOptions,
}

fn userdb_path(cli: &Cli) -> PathBuf {
    match &cli.opts.userdb {
        Some(p) => PathBuf::from(p),
        None => cli.library_path.join("server-users.sqlite"),
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // `users` is a subcommand of its own, parsed before the server's positional
    // library argument can swallow it.
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("users") {
        return lexmechanic_srv::users_cli::run(args.into_iter().skip(2), &mut lexmechanic_srv::users_cli::StdPasswords, &mut std::io::stdout());
    }
    let mut cli = Cli::parse();

    let cache = Arc::new(Cache::new(&cli.library_path)?);
    // Load the field snapshot now, in the background, rather than on the first
    // request (a large library takes a good half second to read in). A request
    // that arrives meanwhile waits for it instead of starting a second load.
    {
        let cache = cache.clone();
        std::thread::spawn(move || {
            let _ = cache.fields();
        });
    }
    // calibre expires its trash on open. Off the main path: a library with a
    // lot in its trash must not delay the server, and on a share every
    // removal is a round trip.
    // This is the only automatic expiry: `GET /trash` is read-only.
    let expire_on_start = |cache: Arc<Cache>| {
        std::thread::spawn(move || {
            // A bulk delete that was cut short leaves trash entries half made; settle them
            // before anything expires.
            match cache.recover_pending_trash() {
                Ok(0) => {}
                Ok(n) => println!("settled {n} unfinished trash entr{}", if n == 1 { "y" } else { "ies" }),
                Err(e) => eprintln!("could not settle unfinished trash entries: {e:#}"),
            }
            if let Some(report) = cache.expire_trash_if_due() {
                if !report.removed.is_empty() {
                    println!("expired {} old item(s) from the library trash", report.removed.len());
                }
            }
        });
    };
    expire_on_start(cache.clone());
    // Login is required for `--auth`, a trusted host, or a listen address beyond
    // loopback -- and the server refuses to start in those modes with nobody to
    // log in as, rather than coming up locked or, worse, open.
    // The desktop app's owner secret comes in the environment (an argument is
    // visible to every process on the machine) and is removed from it so a child
    // process (a converter, a plugin) does not inherit it.
    if let Ok(secret) = std::env::var("LEXMECHANIC_OWNER_SECRET") {
        std::env::remove_var("LEXMECHANIC_OWNER_SECRET");
        match lexmechanic_srv::opts::OwnerSecret::new(secret) {
            Some(s) => cli.opts.owner_secret = Some(s),
            None => eprintln!("warning: LEXMECHANIC_OWNER_SECRET is too short and was ignored"),
        }
    }
    if cli.opts.local_owner && cli.opts.owner_secret.is_none() {
        eprintln!("warning: --local-owner needs LEXMECHANIC_OWNER_SECRET; without it nobody is treated as the local owner");
    }
    let auth = lexmechanic_srv::auth::build_gate(&cli.opts, &userdb_path(&cli))?;
    let port = cli.opts.port;
    // Loopback unless the user asked otherwise (`--listen-on`) or turned on
    // `--auth`, which is the sign they mean to expose it.
    let listen_on = lexmechanic_srv::guard::effective_listen_on(&cli.opts);
    let reader_profiles = lexmechanic_srv::reader_profiles::ProfileStore::new(&cli.library_path.join("reader-profiles.sqlite"))?;
    let book_cache = Arc::new(lexmechanic_srv::books_cache::BookCache::open_default()?);
    let max_jobs = if cli.opts.max_jobs < 1 { std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1) } else { cli.opts.max_jobs as usize };
    let max_job_time = if cli.opts.max_job_time <= 0 { std::time::Duration::ZERO } else { std::time::Duration::from_secs(cli.opts.max_job_time as u64 * 60) };
    let jobs = Arc::new(lexmechanic_srv::jobs::JobsManager::new(max_jobs, max_job_time));
    let render_jobs = Arc::new(lexmechanic_srv::render_endpoints::RenderJobRegistry::new());
    let conversion_jobs = Arc::new(lexmechanic_srv::convert::ConversionJobRegistry::new());
    let news_jobs = Arc::new(lexmechanic_srv::news::NewsJobRegistry::new());
    let tweak_sessions = Arc::new(lexmechanic_srv::tweak::TweakSessionRegistry::new());
    let news_schedules = Arc::new(lexmechanic_srv::news_scheduler::NewsScheduleStore::new(&cli.library_path.join("news-schedules.sqlite"))?);
    let tts_voice = cli.tts_voice.clone().map(|p| Arc::new(lexmechanic_srv::tts::TtsVoiceConfig::from_model_path(p)));
    // A plugin directory that cannot be opened is fatal rather than
    // silently ignored: the user explicitly asked for plugins, and
    // starting without them would look like the plugins simply did
    // nothing.
    let plugin_store = match cli.plugin_dir.clone() {
        Some(dir) => Some(Arc::new(
            lexmechanic_plugins_wasm::PluginStore::open(dir)
                .unwrap_or_else(|e| {
                    eprintln!("error: could not open --plugin-dir: {e}");
                    std::process::exit(1);
                })
                .with_catalog(cli.plugin_catalog_dir.clone()),
        )),
        None => None,
    };
    // Only built when there is actually more than one library. With a
    // single library `cache_for` short-circuits to `cache` and never
    // consults a broker.
    let libraries = if cli.extra_libraries.is_empty() {
        None
    } else {
        let mut paths = vec![cli.library_path.clone()];
        paths.extend(cli.extra_libraries.iter().cloned());
        // Seeded with the cache opened above, so `state.cache` and the
        // broker's default entry are the same `Cache`, not two over one library.
        let broker = Arc::new(lexmechanic_srv::library_broker::LibraryBroker::new_seeded(&paths, Some((cli.library_path.as_path(), cache.clone())))?);
        for (id, name) in broker.library_map() {
            println!("serving library {id:?} ({name})");
        }
        // The other libraries' trash used to be expired by whichever GET
        // first listed it; now it happens here, once, for each.
        for id in broker.library_ids() {
            if let Some(other) = broker.get(Some(id)) {
                if !Arc::ptr_eq(&other, &cache) {
                    expire_on_start(other);
                }
            }
        }
        Some(broker)
    };

    let state = AppState {
        libraries,
        cache,
        opts: Arc::new(cli.opts),
        auth,
        changes: lexmechanic_srv::web_socket::new_change_broadcaster(),
        reader_profiles: Arc::new(reader_profiles),
        book_cache,
        jobs,
        render_jobs,
        conversion_jobs,
        news_jobs,
        tweak_sessions,
        news_schedules,
        tts_voice,
        plugin_store,
        plugin_registry: Arc::new(std::sync::Mutex::new(lexmechanic_customize::registry::PluginRegistry::new())),
    };

    // Real background scheduler for #764's own recurring news
    // fetches -- see lexmechanic_srv::news_scheduler's own doc. A 30s tick
    // is frequent enough for a real short interval_secs to actually
    // demonstrate scheduling during manual verification, without
    // polling the schedule store aggressively in normal operation.
    tokio::spawn(lexmechanic_srv::news_scheduler::run_scheduler_loop(state.clone(), std::time::Duration::from_secs(30)));

    // mDNS opens UDP 5353 on every interface (and a Windows Firewall prompt),
    // so it runs only when asked for and the server is reachable from the
    // network at all; advertising a loopback-only server is pointless.
    let use_bonjour = state.opts.use_bonjour && !lexmechanic_srv::guard::is_loopback_listen(&listen_on);
    if state.opts.use_bonjour && !use_bonjour {
        eprintln!("Note: --use-bonjour ignored: the server listens on loopback only ({listen_on})");
    }
    let library_name = cli.library_path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "Lexmechanic Library".to_string());
    let state_opts = state.opts.clone();
    let app = router(state);
    let addr: SocketAddr = format!("{listen_on}:{port}").parse()?;
    println!("Lexmechanic content server listening on http://{addr}");
    for host in lexmechanic_srv::trust::trusted_hosts(&state_opts) {
        println!("trusted host: {host} (login required)");
    }

    // Kept alive for the life of the process (see lexmechanic_srv::bonjour's
    // own doc) -- unregisters on Drop, i.e. when main() returns.
    let _bonjour = if use_bonjour {
        match lexmechanic_srv::bonjour::Bonjour::start(&library_name, port, "/opds") {
            Ok(b) => Some(b),
            Err(e) => {
                eprintln!("Warning: could not advertise via mDNS/Bonjour: {e}");
                None
            }
        }
    } else {
        None
    };

    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await?;
    Ok(())
}
