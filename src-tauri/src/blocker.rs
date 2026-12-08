use adblock::{lists::ParseOptions, request::Request, Engine};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex, RwLock,
    },
    time::{Duration, SystemTime},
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

pub fn browser_args(verify: bool, hardware_acceleration: bool) -> Option<String> {
    let mut parts = Vec::new();
    if verify {
        parts.push(verify_browser_args());
    }
    if !hardware_acceleration {
        parts.push("--disable-gpu".to_owned());
    }
    (!parts.is_empty()).then(|| parts.join(" "))
}

const BUNDLED_SNAPSHOT: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/bundled-adblock.dat"));
#[cfg(test)]
const EASYLIST: &str = include_str!("../lists/easylist.txt");
#[cfg(test)]
const EASYPRIVACY: &str = include_str!("../lists/easyprivacy.txt");
const LIST_URLS: [&str; 2] = [
    "https://easylist.to/easylist/easylist.txt",
    "https://easylist.to/easylist/easyprivacy.txt",
];

pub struct Blocker {
    engine: RwLock<Engine>,
    snapshot_lock: Mutex<()>,
    snapshot_generation: AtomicU64,
    stats_path: PathBuf,
    blocked_base: usize,
    popups_base: usize,
    verify: bool,
    pub enabled: AtomicBool,
    pub blocked: AtomicUsize,
    pub popups: AtomicUsize,
}

#[derive(Clone, Default, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct ListMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    etag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_modified: Option<String>,
}

type RefreshMeta = HashMap<String, ListMeta>;

enum FetchOutcome {
    NotModified,
    Updated { text: String, meta: ListMeta },
}

const CACHE_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_SINGLE_LIST_BYTES: usize = 8_000_000;
const MAX_COMBINED_CACHE_BYTES: usize = MAX_SINGLE_LIST_BYTES * LIST_URLS.len();

fn engine_from_lines<'a>(lines: impl IntoIterator<Item = &'a str>) -> Engine {
    Engine::from_rules(lines, ParseOptions::default())
}

fn bundled_engine() -> Engine {
    let mut engine = Engine::default();
    engine
        .deserialize(BUNDLED_SNAPSHOT)
        .expect("build.rs produces a valid adblock snapshot");
    engine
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

fn meta_path(cache: &Path) -> PathBuf {
    cache.with_extension("meta.json")
}

/// Lifetime protection totals, persisted so settings counts survive relaunches.
#[derive(Clone, Default, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct LifetimeStats {
    #[serde(default)]
    blocked: usize,
    #[serde(default)]
    popups: usize,
}

fn stats_path(cache: &Path) -> PathBuf {
    cache.with_extension("stats.json")
}

fn load_stats(cache: &Path) -> LifetimeStats {
    std::fs::read(stats_path(cache))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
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

fn prune_stale_snapshots(cache: &Path) {
    let Some(parent) = cache.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return;
    };
    let Some(stem) = cache.file_stem().and_then(|s| s.to_str()) else {
        return;
    };
    let prefix = format!("{stem}.");
    let current = snapshot_path(cache);
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path == current {
            continue;
        }
        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            if name.starts_with(&prefix) && name.ends_with(".dat") {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

fn write_bytes_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temporary = path.with_extension("tmp");
    std::fs::write(&temporary, bytes)?;
    std::fs::rename(&temporary, path)
}

fn cache_is_fresh(cache: &Path, now: SystemTime) -> bool {
    std::fs::metadata(cache)
        .and_then(|meta| meta.modified())
        .and_then(|modified| now.duration_since(modified).map_err(std::io::Error::other))
        .is_ok_and(|age| age < CACHE_TTL)
}

fn touch_cache(cache: &Path) {
    let now = SystemTime::now();
    if let Ok(file) = std::fs::OpenOptions::new().write(true).open(cache) {
        let _ = file.set_modified(now);
    }
    if let Ok(file) = std::fs::OpenOptions::new()
        .write(true)
        .open(snapshot_path(cache))
    {
        let _ = file.set_modified(now);
    }
}

fn load_meta(cache: &Path) -> RefreshMeta {
    std::fs::read(meta_path(cache))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn save_meta(cache: &Path, meta: &RefreshMeta) {
    if let Ok(bytes) = serde_json::to_vec(meta) {
        let _ = write_bytes_atomic(&meta_path(cache), &bytes);
    }
}

fn fetch_list(
    agent: &ureq::Agent,
    uri: &str,
    conditional: Option<&ListMeta>,
) -> Result<FetchOutcome, String> {
    let mut request = agent.get(uri);
    if let Some(meta) = conditional {
        if let Some(etag) = meta.etag.as_deref() {
            request = request.header("If-None-Match", etag);
        }
        if let Some(last_modified) = meta.last_modified.as_deref() {
            request = request.header("If-Modified-Since", last_modified);
        }
    }
    let mut response = request.call().map_err(|err| err.to_string())?;
    if response.status() == 304 {
        return Ok(FetchOutcome::NotModified);
    }
    let etag = response
        .headers()
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let last_modified = response
        .headers()
        .get("last-modified")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let text = response
        .body_mut()
        .with_config()
        .limit(MAX_SINGLE_LIST_BYTES as u64)
        .read_to_string()
        .map_err(|err| err.to_string())?;
    if !valid_list(&text) {
        return Err("invalid adblock list; keeping previous rules".into());
    }
    Ok(FetchOutcome::Updated {
        text,
        meta: ListMeta {
            etag,
            last_modified,
        },
    })
}

fn fetch_all_lists(
    agent: &ureq::Agent,
    urls: &[&str],
    existing_meta: Option<&RefreshMeta>,
) -> Result<Option<(String, RefreshMeta)>, String> {
    let outcomes: Result<Vec<FetchOutcome>, String> = std::thread::scope(|scope| {
        let handles: Vec<_> = urls
            .iter()
            .map(|&uri| {
                let conditional = existing_meta.and_then(|map| map.get(uri));
                scope.spawn(move || fetch_list(agent, uri, conditional))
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
    let outcomes = outcomes?;
    if existing_meta.is_some()
        && outcomes
            .iter()
            .all(|outcome| matches!(outcome, FetchOutcome::NotModified))
    {
        return Ok(None);
    }
    let mut combined = Vec::with_capacity(urls.len());
    let mut next_meta = RefreshMeta::new();
    for (&uri, outcome) in urls.iter().zip(outcomes) {
        match outcome {
            FetchOutcome::Updated { text, meta } => {
                combined.push(text);
                next_meta.insert(uri.to_owned(), meta);
            }
            FetchOutcome::NotModified => match fetch_list(agent, uri, None)? {
                FetchOutcome::Updated { text, meta } => {
                    combined.push(text);
                    next_meta.insert(uri.to_owned(), meta);
                }
                FetchOutcome::NotModified => {
                    return Err("unexpected 304 on unconditional adblock list fetch".into());
                }
            },
        }
    }
    Ok(Some((combined.join("\n"), next_meta)))
}

impl Blocker {
    pub fn new(cache: &Path, verify: bool) -> Arc<Self> {
        let mut initial_snapshot = None;
        let compiled = if verify {
            bundled_engine()
        } else if let Some(engine) = load_snapshot(cache) {
            engine
        } else {
            match std::fs::read_to_string(cache)
                .ok()
                .filter(|cached| valid_cache(cached))
            {
                Some(cached) => {
                    let engine = engine_from_lines(cached.lines());
                    if cache
                        .parent()
                        .is_some_and(|p| !p.as_os_str().is_empty() && p.exists())
                    {
                        initial_snapshot = Some((snapshot_path(cache), engine.serialize()));
                    }
                    engine
                }
                None => bundled_engine(),
            }
        };
        let lifetime = load_stats(cache);
        let blocker = Arc::new(Self {
            engine: RwLock::new(compiled),
            snapshot_lock: Mutex::new(()),
            snapshot_generation: AtomicU64::new(0),
            stats_path: stats_path(cache),
            blocked_base: lifetime.blocked,
            popups_base: lifetime.popups,
            verify,
            enabled: AtomicBool::new(true),
            blocked: AtomicUsize::new(0),
            popups: AtomicUsize::new(0),
        });
        if !verify
            && cache
                .parent()
                .is_some_and(|p| !p.as_os_str().is_empty() && p.exists())
        {
            let cache_path = cache.to_path_buf();
            let writer = Arc::clone(&blocker);
            std::thread::spawn(move || {
                let _guard = writer
                    .snapshot_lock
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                prune_stale_snapshots(&cache_path);
                if let Some((snapshot, bytes)) = initial_snapshot {
                    if writer.snapshot_generation.load(Ordering::Acquire) != 0 {
                        return;
                    }
                    if let Err(err) = write_bytes_atomic(&snapshot, &bytes) {
                        log_error!("Adblock snapshot write: {err}");
                    }
                }
            });
        }
        blocker
    }

    /// Cheap pre-filter so WebView2's UI-thread callback skips COM header/context lookups for
    /// non-HTTP(S) URIs, first-party/essential hosts, or when protection is paused.
    pub fn should_inspect(&self, uri: &str) -> bool {
        if !self.enabled.load(Ordering::Relaxed)
            || !(uri.starts_with("http://") || uri.starts_with("https://"))
        {
            return false;
        }
        let Ok(url) = Url::parse(uri) else {
            return false;
        };
        matches!(url.scheme(), "http" | "https") && !crate::origins::is_essential_host(&url)
    }

    pub fn blocks_inspected(&self, uri: &str, source: &str, kind: &str) -> bool {
        if self.verify && uri.contains("/desktop-ad-probe") {
            self.blocked.fetch_add(1, Ordering::Relaxed);
            return true;
        }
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

    /// Session count plus the persisted total from previous launches.
    pub fn lifetime_blocked(&self) -> usize {
        self.blocked_base
            .saturating_add(self.blocked.load(Ordering::Relaxed))
    }

    pub fn lifetime_popups(&self) -> usize {
        self.popups_base
            .saturating_add(self.popups.load(Ordering::Relaxed))
    }

    /// Persist lifetime totals. Called on app exit and before an update restart.
    pub fn save_stats(&self) {
        if self.verify {
            return;
        }
        let stats = LifetimeStats {
            blocked: self.lifetime_blocked(),
            popups: self.lifetime_popups(),
        };
        if let Ok(bytes) = serde_json::to_vec(&stats) {
            if let Err(err) = write_bytes_atomic(&self.stats_path, &bytes) {
                log_error!("Save lifetime protection counts: {err}");
            }
        }
    }

    pub fn refresh(self: &Arc<Self>, cache: PathBuf) {
        if cache_is_fresh(&cache, SystemTime::now()) {
            return;
        }
        let blocker = Arc::clone(self);
        std::thread::spawn(move || {
            let result = (|| -> Result<(), Box<dyn std::error::Error>> {
                let agent: ureq::Agent = ureq::Agent::config_builder()
                    .timeout_global(Some(Duration::from_secs(20)))
                    .build()
                    .into();
                let has_valid_cache = std::fs::read_to_string(&cache)
                    .ok()
                    .is_some_and(|cached| valid_cache(&cached));
                let existing_meta = has_valid_cache.then(|| load_meta(&cache));
                let Some((text, next_meta)) =
                    fetch_all_lists(&agent, &LIST_URLS, existing_meta.as_ref())?
                else {
                    let _guard = blocker
                        .snapshot_lock
                        .lock()
                        .unwrap_or_else(|error| error.into_inner());
                    touch_cache(&cache);
                    return Ok(());
                };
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
                save_meta(&cache, &next_meta);
                prune_stale_snapshots(&cache);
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
    use std::io::{Read, Write};
    use std::net::TcpListener;

    #[test]
    fn real_lists_block_ads_but_keep_everglow_and_login() {
        let b = Blocker::new(&PathBuf::from("missing-test-cache"), false);
        assert!(b.blocks("https://ad.doubleclick.net/ad.js", HOME, "script"));
        assert!(!b.blocks(HOME, HOME, "document"));
        assert!(!b.blocks("data:text/plain;base64,SGVsbG8=", HOME, "other"));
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
        // The first-party stream proxy (Cinema/Anime/Watch Party playback) is essential.
        assert!(!b.blocks(
            "https://everglow-stream.khentplaysmoba.workers.dev/proxyMegavidHls?t=1",
            HOME,
            "xmlhttprequest"
        ));
        b.enabled.store(false, Ordering::Relaxed);
        assert!(!b.blocks("https://ad.doubleclick.net/ad.js", HOME, "script"));
    }

    #[test]
    fn verify_mode_blocks_probe_only_when_enabled() {
        let b = Blocker::new(&PathBuf::from("missing-test-cache"), true);
        assert!(b.blocks(
            "http://127.0.0.1:18765/desktop-ad-probe.js?top",
            "http://127.0.0.1:18765/",
            "script"
        ));
        b.enabled.store(false, Ordering::Relaxed);
        assert!(!b.blocks(
            "http://127.0.0.1:18765/desktop-ad-probe.js?top",
            "http://127.0.0.1:18765/",
            "script"
        ));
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
    fn stale_snapshots_are_pruned_without_touching_current_or_cache() {
        let dir = std::env::temp_dir().join(format!("everglow-prune-test-{}", std::process::id()));
        let cache = dir.join("adblock-lists.txt");
        write_cache(&cache, "rules").unwrap();
        let current = snapshot_path(&cache);
        let stale = dir.join("adblock-lists.0.0.1.dat");
        write_bytes_atomic(&current, b"current").unwrap();
        write_bytes_atomic(&stale, b"stale").unwrap();
        prune_stale_snapshots(&cache);
        assert!(cache.exists());
        assert!(current.exists());
        assert!(!stale.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn conditional_fetch_honors_etag_304_and_updates_on_200() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let valid_body = format!(
            "[Adblock Plus 2.0]\n{}",
            (0..1005)
                .map(|i| format!("||ad{i}.example.test^"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let body_clone = valid_body.clone();
        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                if req.to_ascii_lowercase().contains("if-none-match: \"v1\"") {
                    let resp = "HTTP/1.1 304 Not Modified\r\nContent-Length: 0\r\n\r\n";
                    stream.write_all(resp.as_bytes()).unwrap();
                } else {
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nETag: \"v1\"\r\nContent-Length: {}\r\n\r\n{}",
                        body_clone.len(),
                        body_clone
                    );
                    stream.write_all(resp.as_bytes()).unwrap();
                }
            }
        });

        let url = format!("http://{addr}/list.txt");
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(5)))
            .build()
            .into();
        let first = fetch_all_lists(&agent, &[url.as_str()], None)
            .unwrap()
            .expect("first fetch downloads");
        assert_eq!(first.0, valid_body);
        assert_eq!(first.1.get(&url).unwrap().etag.as_deref(), Some("\"v1\""));

        let second = fetch_all_lists(&agent, &[url.as_str()], Some(&first.1)).unwrap();
        assert!(second.is_none(), "matching ETag should return 304");
        server.join().unwrap();
    }

    #[test]
    fn browser_args_combines_verify_and_gpu_flags() {
        assert_eq!(browser_args(false, true), None);
        assert_eq!(browser_args(false, false).as_deref(), Some("--disable-gpu"));
        assert!(browser_args(true, true)
            .unwrap()
            .contains("--remote-debugging-port="));
        let both = browser_args(true, false).unwrap();
        assert!(both.contains("--remote-debugging-port="));
        assert!(both.contains("--disable-gpu"));
    }

    #[test]
    fn cache_freshness_respects_ttl() {
        let dir = std::env::temp_dir().join(format!("everglow-ttl-test-{}", std::process::id()));
        let cache = dir.join("adblock-lists.txt");
        assert!(!cache_is_fresh(&cache, SystemTime::now()));
        write_cache(&cache, "rules").unwrap();
        let now = SystemTime::now();
        assert!(cache_is_fresh(&cache, now));
        assert!(!cache_is_fresh(
            &cache,
            now + CACHE_TTL + Duration::from_secs(1)
        ));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn touch_cache_keeps_snapshot_current() {
        let dir = std::env::temp_dir().join(format!("everglow-touch-test-{}", std::process::id()));
        let cache = dir.join("adblock-lists.txt");
        let snapshot = snapshot_path(&cache);
        write_cache(&cache, "rules").unwrap();
        write_bytes_atomic(&snapshot, b"snapshot").unwrap();
        let past = SystemTime::now() - Duration::from_secs(60);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&cache)
            .unwrap()
            .set_modified(past)
            .unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&snapshot)
            .unwrap()
            .set_modified(past)
            .unwrap();
        touch_cache(&cache);
        assert!(snapshot_is_current(&cache, &snapshot));
        assert!(cache_is_fresh(&cache, SystemTime::now()));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn lifetime_counts_persist_across_blockers() {
        let dir = std::env::temp_dir().join(format!("everglow-stats-test-{}", std::process::id()));
        let cache = dir.join("adblock-lists.txt");
        write_cache(&cache, "rules").unwrap();
        let first = Blocker::new(&cache, false);
        first.blocked.store(3, Ordering::Relaxed);
        first.popups.store(2, Ordering::Relaxed);
        first.save_stats();
        let second = Blocker::new(&cache, false);
        assert_eq!(second.lifetime_blocked(), 3);
        assert_eq!(second.lifetime_popups(), 2);
        second.blocked.fetch_add(1, Ordering::Relaxed);
        assert_eq!(second.lifetime_blocked(), 4);
        // Verification blockers never write stats.
        let verify_blocker = Blocker::new(&cache, true);
        verify_blocker.blocked.store(9, Ordering::Relaxed);
        verify_blocker.save_stats();
        assert_eq!(Blocker::new(&cache, false).lifetime_blocked(), 3);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
