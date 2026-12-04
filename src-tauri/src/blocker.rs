use adblock::{lists::ParseOptions, request::Request, Engine};
use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex, RwLock,
    },
    time::Duration,
};
use url::Url;

pub use crate::origins::HOME;

fn env_port(name: &str, default: u16) -> u16 {
    std::env::var(name)
        .ok()
        .and_then(|port| port.parse().ok())
        .unwrap_or(default)
}

pub fn verification_port() -> u16 {
    env_port("EVERGLOW_VERIFY_PORT", 18765)
}

pub fn verification_debug_port() -> u16 {
    env_port("EVERGLOW_VERIFY_DEBUG_PORT", 18766)
}

pub fn verify_browser_args() -> String {
    format!(
        "--remote-debugging-port={} --remote-debugging-address=127.0.0.1 --host-resolver-rules=\"MAP filemoon.test 127.0.0.1\"",
        verification_debug_port()
    )
}
const EASYLIST: &str = include_str!("../lists/easylist.txt");
const EASYPRIVACY: &str = include_str!("../lists/easyprivacy.txt");
const LIST_URLS: [&str; 2] = [
    "https://easylist.to/easylist/easylist.txt",
    "https://easylist.to/easylist/easyprivacy.txt",
];

pub struct Blocker {
    engine: RwLock<Engine>,
    snapshot_lock: Mutex<()>,
    snapshot_generation: AtomicU64,
    pub enabled: AtomicBool,
    pub blocked: AtomicUsize,
    pub popups: AtomicUsize,
}

const CACHE_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_SINGLE_LIST_BYTES: usize = 8_000_000;
const MAX_COMBINED_CACHE_BYTES: usize = MAX_SINGLE_LIST_BYTES * LIST_URLS.len();

fn engine_from_lines<'a>(lines: impl IntoIterator<Item = &'a str>) -> Engine {
    Engine::from_rules(lines, ParseOptions::default())
}

fn valid_list_with_limit(text: &str, max_bytes: usize) -> bool {
    text.starts_with("[Adblock Plus") && text.lines().count() > 1000 && text.len() < max_bytes
}

fn valid_list(text: &str) -> bool {
    valid_list_with_limit(text, MAX_SINGLE_LIST_BYTES)
}

fn valid_cache(text: &str) -> bool {
    valid_list_with_limit(text, MAX_COMBINED_CACHE_BYTES)
}

fn snapshot_path(cache: &Path) -> PathBuf {
    cache.with_extension(format!("{}.dat", env!("CARGO_PKG_VERSION")))
}

fn snapshot_is_current(cache: &Path, snapshot: &Path) -> bool {
    let Ok(snap_time) = std::fs::metadata(snapshot).and_then(|meta| meta.modified()) else {
        return false;
    };
    match std::fs::metadata(cache).and_then(|meta| meta.modified()) {
        Ok(cache_time) => snap_time >= cache_time,
        Err(_) => true,
    }
}

fn load_snapshot(cache: &Path) -> Option<Engine> {
    let snapshot = snapshot_path(cache);
    if !snapshot_is_current(cache, &snapshot) {
        return None;
    }
    let bytes = std::fs::read(&snapshot).ok()?;
    let mut engine = Engine::default();
    engine.deserialize(&bytes).ok()?;
    Some(engine)
}

fn write_bytes_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temporary = path.with_extension("tmp");
    std::fs::write(&temporary, bytes)?;
    std::fs::rename(&temporary, path)
}

fn cache_is_fresh(cache: &Path, now: std::time::SystemTime) -> bool {
    std::fs::metadata(cache)
        .and_then(|meta| meta.modified())
        .and_then(|modified| now.duration_since(modified).map_err(std::io::Error::other))
        .is_ok_and(|age| age < CACHE_TTL)
}

impl Blocker {
    pub fn new(cache: &Path, verify: bool) -> Arc<Self> {
        let built = if !verify { load_snapshot(cache) } else { None };
        let mut initial_snapshot = None;
        let compiled = match built {
            Some(engine) => engine,
            None => {
                let engine = match std::fs::read_to_string(cache)
                    .ok()
                    .filter(|cached| valid_cache(cached))
                {
                    Some(cached) => {
                        if verify {
                            engine_from_lines(
                                cached.lines().chain(std::iter::once("/desktop-ad-probe")),
                            )
                        } else {
                            engine_from_lines(cached.lines())
                        }
                    }
                    None => {
                        let base = EASYLIST.lines().chain(EASYPRIVACY.lines());
                        if verify {
                            engine_from_lines(base.chain(std::iter::once("/desktop-ad-probe")))
                        } else {
                            engine_from_lines(base)
                        }
                    }
                };
                if !verify
                    && cache
                        .parent()
                        .is_some_and(|p| !p.as_os_str().is_empty() && p.exists())
                {
                    initial_snapshot = Some((snapshot_path(cache), engine.serialize()));
                }
                engine
            }
        };
        let blocker = Arc::new(Self {
            engine: RwLock::new(compiled),
            snapshot_lock: Mutex::new(()),
            snapshot_generation: AtomicU64::new(0),
            enabled: AtomicBool::new(true),
            blocked: AtomicUsize::new(0),
            popups: AtomicUsize::new(0),
        });
        if let Some((snapshot, bytes)) = initial_snapshot {
            let writer = Arc::clone(&blocker);
            std::thread::spawn(move || {
                let _guard = writer
                    .snapshot_lock
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                if writer.snapshot_generation.load(Ordering::Acquire) != 0 {
                    return;
                }
                if let Err(err) = write_bytes_atomic(&snapshot, &bytes) {
                    log_error!("Adblock snapshot write: {err}");
                }
            });
        }
        blocker
    }

    /// Cheap pre-filter so WebView2's UI-thread callback skips COM header/context lookups for
    /// non-HTTP(S) URIs, first-party/essential hosts, or when protection is paused.
    pub fn should_inspect(&self, uri: &str) -> bool {
        if !self.enabled.load(Ordering::Relaxed) {
            return false;
        }
        let Ok(url) = Url::parse(uri) else {
            return false;
        };
        matches!(url.scheme(), "http" | "https") && !crate::origins::is_essential_host(&url)
    }

    pub fn blocks_inspected(&self, uri: &str, source: &str, kind: &str) -> bool {
        let Ok(request) = Request::new(uri, source, kind) else {
            return false;
        };
        let blocked = self
            .engine
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .check_network_request(&request)
            .matched;
        if blocked {
            self.blocked.fetch_add(1, Ordering::Relaxed);
        }
        blocked
    }

    pub fn blocks(&self, uri: &str, source: &str, kind: &str) -> bool {
        if !self.should_inspect(uri) {
            return false;
        }
        self.blocks_inspected(uri, source, kind)
    }

    pub fn refresh(self: &Arc<Self>, cache: PathBuf) {
        if cache_is_fresh(&cache, std::time::SystemTime::now()) {
            return;
        }
        let blocker = Arc::clone(self);
        std::thread::spawn(move || {
            let result = (|| -> Result<(), Box<dyn std::error::Error>> {
                let agent: ureq::Agent = ureq::Agent::config_builder()
                    .timeout_global(Some(Duration::from_secs(20)))
                    .build()
                    .into();
                let lists: Result<Vec<String>, String> = std::thread::scope(|scope| {
                    let handles: Vec<_> = LIST_URLS
                        .into_iter()
                        .map(|uri| {
                            let agent = &agent;
                            scope.spawn(move || -> Result<String, String> {
                                let text = agent
                                    .get(uri)
                                    .call()
                                    .map_err(|err| err.to_string())?
                                    .body_mut()
                                    .with_config()
                                    .limit(MAX_SINGLE_LIST_BYTES as u64)
                                    .read_to_string()
                                    .map_err(|err| err.to_string())?;
                                if !valid_list(&text) {
                                    return Err(
                                        "invalid adblock list; keeping previous rules".into()
                                    );
                                }
                                Ok(text)
                            })
                        })
                        .collect();
                    handles
                        .into_iter()
                        .map(|handle| {
                            handle
                                .join()
                                .map_err(|_| "adblock download thread panicked".to_owned())?
                        })
                        .collect()
                });
                let lists = lists?;
                let text = lists.join("\n");
                let updated = engine_from_lines(text.lines());
                let snapshot_bytes = updated.serialize();
                // Build outside the lock so list downloads/parsing never stall the player.
                *blocker
                    .engine
                    .write()
                    .unwrap_or_else(|error| error.into_inner()) = updated;
                blocker.snapshot_generation.fetch_add(1, Ordering::AcqRel);
                let _guard = blocker
                    .snapshot_lock
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                write_cache(&cache, &text)?;
                let _ = write_bytes_atomic(&snapshot_path(&cache), &snapshot_bytes);
                Ok(())
            })();
            if let Err(err) = result {
                log_error!("Adblock refresh: {err}");
            }
        });
    }
}

/// Replace the cached rules atomically: a crash mid-write must never leave a truncated list
/// that would silently disable the freshly downloaded rules on the next launch.
fn write_cache(cache: &Path, text: &str) -> std::io::Result<()> {
    write_bytes_atomic(cache, text.as_bytes())
}

pub fn allow_navigation(url: &Url, verify: bool) -> bool {
    url.as_str() == "about:blank"
        || url.scheme() == "chrome-extension"
        || (url.scheme() == "https" && crate::origins::allows_host(url))
        || (verify
            && url.scheme() == "http"
            && url.host_str() == Some("127.0.0.1")
            && url.port() == Some(verification_port()))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn real_lists_block_ads_but_keep_everglow_and_login() {
        let b = Blocker::new(&PathBuf::from("missing-test-cache"), false);
        assert!(b.blocks("https://ad.doubleclick.net/ad.js", HOME, "script"));
        assert!(!b.blocks(HOME, HOME, "document"));
        assert!(!b.blocks(
            "https://firestore.googleapis.com/google.firestore.v1.Firestore/Listen/channel",
            HOME,
            "xmlhttprequest"
        ));
        assert!(!b.blocks(
            "https://identitytoolkit.googleapis.com/v1/accounts:signInWithCustomToken",
            HOME,
            "xmlhttprequest"
        ));
        assert!(!b.blocks(
            "https://securetoken.googleapis.com/v1/token",
            HOME,
            "xmlhttprequest"
        ));
        assert!(!b.blocks("https://player.videasy.net/movie/123", HOME, "subdocument"));
        b.enabled.store(false, Ordering::Relaxed);
        assert!(!b.blocks("https://ad.doubleclick.net/ad.js", HOME, "script"));
    }
    #[test]
    fn navigation_is_exact_origin_not_lookalike() {
        for uri in [
            HOME,
            "https://everglow-1c6db.web.app/#/cinema",
            "about:blank",
        ] {
            assert!(allow_navigation(&Url::parse(uri).unwrap(), false));
        }
        for uri in [
            "https://everglow-1c6db.web.app.evil.invalid/",
            "http://everglow-1c6db.web.app/",
            "file:///C:/",
            "https://evil.invalid/",
            "http://127.0.0.1:18765/",
        ] {
            assert!(!allow_navigation(&Url::parse(uri).unwrap(), false));
        }
    }
    #[test]
    fn rejects_error_pages_as_rule_updates() {
        assert!(!valid_list("<html>blocked</html>"));
        assert!(valid_list(EASYLIST));
        assert!(valid_list(EASYPRIVACY));
    }

    #[test]
    fn cache_replacement_is_atomic() {
        let dir = std::env::temp_dir().join(format!("everglow-cache-test-{}", std::process::id()));
        let cache = dir.join("adblock-lists.txt");
        write_cache(&cache, "first").unwrap();
        write_cache(&cache, "second").unwrap();
        assert_eq!(std::fs::read_to_string(&cache).unwrap(), "second");
        assert!(!cache.with_extension("tmp").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn engine_snapshot_round_trips_and_blocks_ads() {
        let dir =
            std::env::temp_dir().join(format!("everglow-snapshot-test-{}", std::process::id()));
        let cache = dir.join("adblock-lists.txt");
        write_cache(&cache, &format!("{EASYLIST}\n{EASYPRIVACY}")).unwrap();
        let initial = engine_from_lines(EASYLIST.lines().chain(EASYPRIVACY.lines()));
        write_bytes_atomic(&snapshot_path(&cache), &initial.serialize()).unwrap();
        let loaded = load_snapshot(&cache).expect("snapshot must deserialize");
        let request = Request::new("https://ad.doubleclick.net/ad.js", HOME, "script").unwrap();
        assert!(loaded.check_network_request(&request).matched);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cache_freshness_respects_ttl() {
        let dir = std::env::temp_dir().join(format!("everglow-ttl-test-{}", std::process::id()));
        let cache = dir.join("adblock-lists.txt");
        assert!(!cache_is_fresh(&cache, std::time::SystemTime::now()));
        write_cache(&cache, "rules").unwrap();
        let now = std::time::SystemTime::now();
        assert!(cache_is_fresh(&cache, now));
        assert!(!cache_is_fresh(
            &cache,
            now + CACHE_TTL + Duration::from_secs(1)
        ));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
