//! Looking a book up by ISBN in the online catalogs (tranche 36), politely.
//!
//! Open Library first (it answers an exact ISBN), Google Books only when Open
//! Library has nothing. Both are free public APIs with limits, and a library of
//! 50,000 books must not hammer them, so:
//!
//! - **Open Library**: at most one request a second, with a User-Agent that
//!   says what this is ([`USER_AGENT`]) and nothing about the person running it.
//! - **Google Books**: its anonymous daily quota is small. The first 429 (or
//!   403, which is how it reports an exhausted quota too) **stops Google for
//!   the rest of the run** and is recorded as `quota exceeded`, instead of
//!   failing every remaining book. Books not looked up are not marked as
//!   examined, so the next run tries them again.
//! - **Cache**: every answer, including "not found", is kept in the proposals
//!   sidecar keyed by `(source, isbn)` with its time
//!   ([`ProposalStore::catalog_get`]), so a rerun asks nothing it already knows
//!   for [`CACHE_TTL_SECS`] (30 days).
//! - A source that fails over and over (no network) is given up on after
//!   [`MAX_CONSECUTIVE_ERRORS`] errors in a row, so a run offline ends quickly.

use std::time::{Duration, Instant};

use anyhow::Result;
use lexmechanic_ebooks::metadata::sources::{google_books, open_library, MetadataCandidate};
use lexmechanic_ebooks::scraper::Browser;

use crate::proposals::ProposalStore;
use crate::scan_pipeline::JobControl;

/// What requests identify themselves as. No names, no paths, no library details.
pub const USER_AGENT: &str = "Lexmechanic (personal library manager)";
/// The cache key and proposal-source suffix of Open Library.
pub const OPEN_LIBRARY: &str = "openlibrary";
/// The cache key and proposal-source suffix of Google Books.
pub const GOOGLE: &str = "google";
/// How long an answer stays good.
pub const CACHE_TTL_SECS: i64 = 30 * 24 * 3600;
/// Errors in a row before a source is given up on for the run.
pub const MAX_CONSECUTIVE_ERRORS: usize = 5;

/// Where to ask, and how fast. The default is the real services; tests aim it
/// at a local server.
#[derive(Debug, Clone)]
pub struct CatalogConfig {
    /// The full URL of a `search.json`-shaped endpoint; `None` is the real Open Library.
    pub open_library_url: Option<String>,
    /// The full URL of a `volumes`-shaped endpoint; `None` is the real Google Books.
    pub google_url: Option<String>,
    /// The least time between two Open Library requests.
    pub open_library_interval: Duration,
}

impl Default for CatalogConfig {
    fn default() -> Self {
        CatalogConfig { open_library_url: None, google_url: None, open_library_interval: Duration::from_secs(1) }
    }
}

/// What the lookups of a run did.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct CatalogStats {
    /// Requests sent.
    pub requests: usize,
    /// Answers taken from the cache.
    pub cache_hits: usize,
    /// ISBNs no source knew.
    pub not_found: usize,
    /// Requests that failed (not counting quota).
    pub failed: usize,
    /// Google Books said its quota is used up; it was not asked again.
    pub google_quota_exceeded: bool,
    /// Open Library asked to slow down (429); it was not asked again.
    pub open_library_stopped: bool,
    /// A source was given up on after repeated errors.
    pub unreachable: bool,
    /// Books that could not be looked up because a source had stopped.
    pub skipped_stopped: usize,
}

/// A catalog's answer for one ISBN.
#[derive(Debug, Clone, PartialEq)]
pub enum Answer {
    /// A candidate with at least a title, from `source` (`openlibrary` or `google`).
    Found { source: &'static str, candidate: Box<MetadataCandidate>, cached: bool },
    /// The catalogs were asked (or remembered) and do not know it.
    NotFound,
    /// Not looked up: a source had stopped (quota, rate limit, unreachable) or the run was cancelled.
    Skipped,
}

/// One run's connection to the catalogs.
pub struct CatalogClient<'a> {
    store: &'a ProposalStore,
    config: CatalogConfig,
    browser: Browser,
    last_open_library: Option<Instant>,
    open_library_errors: usize,
    google_errors: usize,
    open_library_off: bool,
    google_off: bool,
    pub stats: CatalogStats,
}

enum Asked {
    Candidates(Vec<MetadataCandidate>, bool),
    Failed,
    Off,
}

impl<'a> CatalogClient<'a> {
    pub fn new(store: &'a ProposalStore, config: CatalogConfig) -> CatalogClient<'a> {
        CatalogClient { store, config, browser: Browser::new(USER_AGENT, &[], true), last_open_library: None, open_library_errors: 0, google_errors: 0, open_library_off: false, google_off: false, stats: CatalogStats::default() }
    }

    /// Looks `isbn` up: Open Library, then Google Books when Open Library has
    /// nothing. See the module doc.
    pub fn lookup(&mut self, isbn: &str, control: &JobControl) -> Result<Answer> {
        let mut asked_any = false;
        let mut stopped = false;
        for source in [OPEN_LIBRARY, GOOGLE] {
            match self.ask(source, isbn, control)? {
                Asked::Candidates(candidates, cached) => {
                    asked_any = true;
                    if let Some(candidate) = candidates.into_iter().find(|c| c.title.as_deref().is_some_and(|t| !t.trim().is_empty())) {
                        return Ok(Answer::Found { source, candidate: Box::new(candidate), cached });
                    }
                }
                Asked::Failed => stopped = true,
                Asked::Off => stopped = true,
            }
            if control.is_cancelled() {
                return Ok(Answer::Skipped);
            }
        }
        if asked_any && !stopped {
            self.stats.not_found += 1;
            Ok(Answer::NotFound)
        } else if asked_any {
            // One source said no, the other could not be asked: not a sure "not found".
            Ok(Answer::Skipped)
        } else {
            self.stats.skipped_stopped += 1;
            Ok(Answer::Skipped)
        }
    }

    fn ask(&mut self, source: &'static str, isbn: &str, control: &JobControl) -> Result<Asked> {
        if let Some((fetched, body)) = self.store.catalog_get(source, isbn)? {
            if crate::trash::now_secs() - fetched < CACHE_TTL_SECS {
                if let Ok(candidates) = serde_json::from_str::<Vec<MetadataCandidate>>(&body) {
                    self.stats.cache_hits += 1;
                    return Ok(Asked::Candidates(candidates, true));
                }
            }
        }
        let off = if source == OPEN_LIBRARY { self.open_library_off } else { self.google_off };
        if off || control.is_cancelled() {
            return Ok(Asked::Off);
        }
        if source == OPEN_LIBRARY {
            self.wait_turn(control);
            if control.is_cancelled() {
                return Ok(Asked::Off);
            }
            self.last_open_library = Some(Instant::now());
        }
        self.stats.requests += 1;
        let outcome = if source == OPEN_LIBRARY {
            let url = self.config.open_library_url.clone();
            match url {
                Some(url) => open_library::by_isbn_at(&self.browser, &url, isbn).map_err(|e| match e {
                    open_library::OpenLibraryError::Http(code) => Failure::Http(code),
                    other => Failure::Other(other.to_string()),
                }),
                None => open_library::by_isbn(&self.browser, isbn).map_err(|e| match e {
                    open_library::OpenLibraryError::Http(code) => Failure::Http(code),
                    other => Failure::Other(other.to_string()),
                }),
            }
        } else {
            let url = self.config.google_url.clone();
            match url {
                Some(url) => google_books::by_isbn_at(&self.browser, &url, isbn).map_err(|e| match e {
                    google_books::GoogleBooksError::Http(code) => Failure::Http(code),
                    other => Failure::Other(other.to_string()),
                }),
                None => google_books::by_isbn(&self.browser, isbn).map_err(|e| match e {
                    google_books::GoogleBooksError::Http(code) => Failure::Http(code),
                    other => Failure::Other(other.to_string()),
                }),
            }
        };
        match outcome {
            Ok(candidates) => {
                if source == OPEN_LIBRARY {
                    self.open_library_errors = 0;
                } else {
                    self.google_errors = 0;
                }
                self.store.catalog_put(source, isbn, &serde_json::to_string(&candidates)?)?;
                Ok(Asked::Candidates(candidates, false))
            }
            Err(Failure::Http(code)) if code == 429 || (source == GOOGLE && code == 403) => {
                if source == OPEN_LIBRARY {
                    self.open_library_off = true;
                    self.stats.open_library_stopped = true;
                } else {
                    self.google_off = true;
                    self.stats.google_quota_exceeded = true;
                }
                Ok(Asked::Failed)
            }
            Err(failure) => {
                let _ = failure;
                self.stats.failed += 1;
                let errors = if source == OPEN_LIBRARY { &mut self.open_library_errors } else { &mut self.google_errors };
                *errors += 1;
                if *errors >= MAX_CONSECUTIVE_ERRORS {
                    if source == OPEN_LIBRARY {
                        self.open_library_off = true;
                    } else {
                        self.google_off = true;
                    }
                    self.stats.unreachable = true;
                }
                Ok(Asked::Failed)
            }
        }
    }

    /// Sleeps until Open Library may be asked again, in slices so a cancel is prompt.
    fn wait_turn(&self, control: &JobControl) {
        let Some(last) = self.last_open_library else { return };
        loop {
            let elapsed = last.elapsed();
            if elapsed >= self.config.open_library_interval || control.is_cancelled() {
                return;
            }
            std::thread::sleep((self.config.open_library_interval - elapsed).min(Duration::from_millis(50)));
        }
    }
}

enum Failure {
    Http(u16),
    Other(String),
}

#[cfg(test)]
pub(crate) mod tests_support {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    /// A local stand-in for a catalog: answers each request by looking the ISBN
    /// up in `answers` (`isbn=<n>` or `isbn:<n>`), counts requests and records
    /// the User-Agent and the time of each.
    pub(crate) struct FakeCatalog {
        pub url: String,
        pub requests: Arc<AtomicUsize>,
        pub agents: Arc<Mutex<Vec<String>>>,
        pub times: Arc<Mutex<Vec<Instant>>>,
    }

    /// `status` for every request when `Some`; otherwise 200 with `body_for(isbn)`.
    pub(crate) fn fake_catalog(status: Option<u16>, body_for: impl Fn(&str) -> String + Send + 'static) -> FakeCatalog {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(AtomicUsize::new(0));
        let agents = Arc::new(Mutex::new(Vec::new()));
        let times = Arc::new(Mutex::new(Vec::new()));
        let (r, a, t) = (requests.clone(), agents.clone(), times.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                if reader.read_line(&mut first).is_err() {
                    continue;
                }
                let mut agent = String::new();
                loop {
                    let mut l = String::new();
                    if reader.read_line(&mut l).is_err() || l.trim().is_empty() {
                        break;
                    }
                    if l.to_lowercase().starts_with("user-agent:") {
                        agent = l.split_once(':').map(|(_, v)| v.trim().to_string()).unwrap_or_default();
                    }
                }
                r.fetch_add(1, Ordering::SeqCst);
                a.lock().unwrap().push(agent);
                t.lock().unwrap().push(Instant::now());
                let isbn: String = first.split("isbn").nth(1).unwrap_or("").split(|c: char| !c.is_ascii_digit()).find(|run| run.len() >= 10).unwrap_or("").to_string();
                let (code, body) = match status {
                    Some(code) => (code, String::new()),
                    None => (200, body_for(&isbn)),
                };
                let reason = if code == 200 { "OK" } else { "Error" };
                let _ = stream.write_all(format!("HTTP/1.1 {code} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes());
            }
        });
        FakeCatalog { url: format!("http://{addr}/search"), requests, agents, times }
    }

    pub(crate) fn open_library_doc(title: &str, author: &str, publisher: &str, year: i64) -> String {
        format!(r#"{{"numFound":1,"docs":[{{"title":"{title}","author_name":["{author}"],"publisher":["{publisher}"],"first_publish_year":{year},"language":["eng"],"isbn":["9780306406157"]}}]}}"#)
    }

    pub(crate) fn google_item(title: &str, author: &str) -> String {
        format!(r#"{{"items":[{{"volumeInfo":{{"title":"{title}","authors":["{author}"],"publisher":"Ace","publishedDate":"1990-09-01","language":"en"}}}}]}}"#)
    }

}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use super::tests_support::*;
    use super::*;

    fn store() -> (tempfile::TempDir, ProposalStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = ProposalStore::open(dir.path()).unwrap();
        (dir, store)
    }

    fn config(open_library: &FakeCatalog, google: &FakeCatalog) -> CatalogConfig {
        CatalogConfig { open_library_url: Some(open_library.url.clone()), google_url: Some(google.url.clone()), open_library_interval: Duration::ZERO }
    }

    #[test]
    fn open_library_answers_first_with_an_honest_user_agent_and_google_is_not_asked() {
        let (_dir, store) = store();
        let ol = fake_catalog(None, |_| open_library_doc("Red Tide", "Kevin Crawford", "Sine Nomine", 2012));
        let g = fake_catalog(None, |_| google_item("Never Used", "Nobody"));
        let mut client = CatalogClient::new(&store, config(&ol, &g));
        let control = JobControl::new();
        match client.lookup("9780306406157", &control).unwrap() {
            Answer::Found { source, candidate, cached } => {
                assert_eq!((source, cached), (OPEN_LIBRARY, false));
                assert_eq!(candidate.title.as_deref(), Some("Red Tide"));
                assert_eq!(candidate.authors, vec!["Kevin Crawford"]);
            }
            other => panic!("{other:?}"),
        }
        assert_eq!((ol.requests.load(Ordering::SeqCst), g.requests.load(Ordering::SeqCst)), (1, 0));
        assert_eq!(ol.agents.lock().unwrap()[0], USER_AGENT);
        assert!(!USER_AGENT.contains('@'), "no contact details in the User-Agent");
    }

    #[test]
    fn google_is_the_fallback_when_open_library_has_nothing() {
        let (_dir, store) = store();
        let ol = fake_catalog(None, |_| r#"{"numFound":0,"docs":[]}"#.to_string());
        let g = fake_catalog(None, |_| google_item("Dune", "Frank Herbert"));
        let mut client = CatalogClient::new(&store, config(&ol, &g));
        let Answer::Found { source, candidate, .. } = client.lookup("9780441013593", &JobControl::new()).unwrap() else { panic!("not found") };
        assert_eq!((source, candidate.title.as_deref()), (GOOGLE, Some("Dune")));
        assert_eq!((ol.requests.load(Ordering::SeqCst), g.requests.load(Ordering::SeqCst)), (1, 1));
    }

    #[test]
    fn answers_are_cached_including_not_found_and_a_rerun_asks_nothing() {
        let (_dir, store) = store();
        let ol = fake_catalog(None, |isbn| if isbn == "9780306406157" { open_library_doc("Red Tide", "Kevin Crawford", "Sine Nomine", 2012) } else { r#"{"docs":[]}"#.to_string() });
        let g = fake_catalog(None, |_| r#"{"totalItems":0}"#.to_string());
        let control = JobControl::new();
        {
            let mut client = CatalogClient::new(&store, config(&ol, &g));
            assert!(matches!(client.lookup("9780306406157", &control).unwrap(), Answer::Found { cached: false, .. }));
            assert_eq!(client.lookup("9780804429573", &control).unwrap(), Answer::NotFound);
            assert_eq!((client.stats.requests, client.stats.not_found), (3, 1));
        }
        let before = (ol.requests.load(Ordering::SeqCst), g.requests.load(Ordering::SeqCst));
        let mut again = CatalogClient::new(&store, config(&ol, &g));
        assert!(matches!(again.lookup("9780306406157", &control).unwrap(), Answer::Found { cached: true, .. }));
        assert_eq!(again.lookup("9780804429573", &control).unwrap(), Answer::NotFound);
        assert_eq!((again.stats.requests, again.stats.cache_hits), (0, 3));
        assert_eq!((ol.requests.load(Ordering::SeqCst), g.requests.load(Ordering::SeqCst)), before, "nothing was fetched again");
    }

    #[test]
    fn a_stale_cache_entry_is_asked_again() {
        let (_dir, store) = store();
        store.catalog_put(OPEN_LIBRARY, "9780306406157", "[]").unwrap();
        // Age it past the TTL.
        store.conn_for_tests().execute("UPDATE catalog_cache SET fetched = fetched - ?1", [CACHE_TTL_SECS + 10]).unwrap();
        let ol = fake_catalog(None, |_| open_library_doc("Red Tide", "Kevin Crawford", "Sine Nomine", 2012));
        let g = fake_catalog(None, |_| "{}".to_string());
        let mut client = CatalogClient::new(&store, config(&ol, &g));
        assert!(matches!(client.lookup("9780306406157", &JobControl::new()).unwrap(), Answer::Found { cached: false, .. }));
    }

    #[test]
    fn a_429_from_google_stops_google_for_the_run_and_is_recorded_not_failed() {
        let (_dir, store) = store();
        let ol = fake_catalog(None, |_| r#"{"docs":[]}"#.to_string());
        let g = fake_catalog(Some(429), |_| String::new());
        let mut client = CatalogClient::new(&store, config(&ol, &g));
        let control = JobControl::new();
        assert_eq!(client.lookup("9780306406157", &control).unwrap(), Answer::Skipped, "not a sure \"not found\"");
        assert!(client.stats.google_quota_exceeded);
        assert_eq!(client.lookup("9780804429573", &control).unwrap(), Answer::Skipped);
        assert_eq!(g.requests.load(Ordering::SeqCst), 1, "Google was asked once, then left alone");
        assert_eq!(client.stats.failed, 0, "quota is not a failure");
        // Open Library kept working: the 429 did not stop it.
        assert_eq!(ol.requests.load(Ordering::SeqCst), 2);
        assert!(!client.stats.open_library_stopped);
        // Nothing was cached for the quota answers.
        assert!(store.catalog_get(GOOGLE, "9780306406157").unwrap().is_none());
    }

    #[test]
    fn a_source_that_keeps_failing_is_given_up_on() {
        let (_dir, store) = store();
        let ol = fake_catalog(Some(500), |_| String::new());
        let g = fake_catalog(Some(500), |_| String::new());
        let mut client = CatalogClient::new(&store, config(&ol, &g));
        let control = JobControl::new();
        for i in 0..8 {
            let _ = client.lookup(&format!("97803064061{i:02}"), &control).unwrap();
        }
        assert!(client.stats.unreachable);
        assert_eq!(ol.requests.load(Ordering::SeqCst), MAX_CONSECUTIVE_ERRORS, "no more requests after the limit");
    }

    #[test]
    fn open_library_is_asked_at_most_once_per_interval() {
        let (_dir, store) = store();
        let ol = fake_catalog(None, |_| open_library_doc("Red Tide", "Kevin Crawford", "Sine Nomine", 2012));
        let g = fake_catalog(None, |_| "{}".to_string());
        let mut cfg = config(&ol, &g);
        cfg.open_library_interval = Duration::from_millis(250);
        let mut client = CatalogClient::new(&store, cfg);
        let control = JobControl::new();
        for isbn in ["9780306406157", "9780804429573", "9781234567897"] {
            client.lookup(isbn, &control).unwrap();
        }
        let times = ol.times.lock().unwrap();
        assert_eq!(times.len(), 3);
        for pair in times.windows(2) {
            assert!(pair[1] - pair[0] >= Duration::from_millis(240), "{:?}", pair[1] - pair[0]);
        }
    }
}
