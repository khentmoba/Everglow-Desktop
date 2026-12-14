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

/// Registrable domain (`domain` in adblock-crate terms) for `third_party`
/// classification: the labels after the public suffix, or the hostname itself
/// when it has no dot / is an IP. Resolved with the full public-suffix list
/// (`psl` crate, already in the tree via `addr`); hosts that *are* a public
/// suffix fall back to the whole host. The previous hand-rolled suffix table
/// covered only six multi-level suffixes, so hosts under unlisted ones
/// (`*.com.cn`, `*.github.io`, …) collapsed to one registrable domain and
/// `$third-party` / `$first-party` rules misclassified them.
pub(crate) fn registered_domain(host: &str) -> String {
    registered_domain_slice(host).to_owned()
}

/// Allocation-free core of [`registered_domain`]: returns the registrable
/// portion as a slice of `host` (trailing dot trimmed), so callers that
/// compute it on the per-request path can compare slices instead of building
/// a `Vec` of labels and a `format!` string for every request. Backed by the
/// full public-suffix list via the `psl` crate: `domain_str` returns exactly
/// the registrable suffix of the host (or `None` when the host *is* a public
/// suffix or has no registrable part, where the whole host is the domain).
/// Lookup is a binary search over the embedded list — the hot path stays
/// allocation-free, and only single-label/IP hosts fall back unused.
pub(crate) fn registered_domain_slice(host: &str) -> &str {
    let host = host.trim_end_matches('.');
    // IPs and dotless hosts have no registrable domain above the host itself.
    if !host.contains('.') || host.parse::<std::net::IpAddr>().is_ok() {
        return host;
    }
    psl::domain_str(host).unwrap_or(host)
}

/// Extract the host from an `http://`/`https://` URI by scanning, for the
/// UI-thread request pre-filter. Handles `:port`, `[ipv6]`, and trailing-dot
/// hosts. Returns a slice into `uri` (no allocation) or `None` on anything
/// malformed — including `userinfo@`/backslash authorities, which bail so
/// the fast path can never disagree with WHATWG parsing (the caller then
/// falls back to a full parse, preserving fail-open behavior).
pub(crate) fn extract_host(uri: &str) -> Option<&str> {
    let rest = uri
        .split_once("://")
        .map(|(_, rest)| rest)
        .filter(|rest| !rest.is_empty())?;
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    // A backslash ends the authority in WHATWG URL parsing but not here, and
    // `userinfo@` makes the host start after the last `@`; bail to the full
    // parse whenever either shows up so the fast path can never disagree
    // with the real parser.
    if authority.contains(['\\', '@']) {
        return None;
    }
    if authority.is_empty() {
        return None;
    }
    if let Some(stripped) = authority.strip_prefix('[') {
        // IPv6 literal: host is inside the brackets.
        let close = stripped.find(']')?;
        return Some(&stripped[..close]);
    }
    let host = authority
        .split_once(':')
        .map_or(authority, |(host, _)| host);
    if host.is_empty() {
        return None;
    }
    Some(host.trim_end_matches('.'))
}

fn env_port(name: &str, default: u16) -> u16 {
    std::env::var(name)
        .ok()
        .and_then(|port| port.parse().ok())
        .unwrap_or(default)
}

pub fn verification_port() -> u16 {
    env_port("EVERGLOW_VERIFY_PORT", 18765)
}

// Audit F3: verify mode (loopback remote debugging + loopback navigation
// allowance) must never ship in a production binary. These helpers are
// compiled only into debug builds; in release, `browser_args` never adds
// the remote-debugging flags and `main` forces `verify` off (see there).
// CI is unaffected: desktop-checks builds debug, and the E2E runner
// defaults to the debug exe.
#[cfg(debug_assertions)]
pub fn verification_debug_port() -> u16 {
    env_port("EVERGLOW_VERIFY_DEBUG_PORT", 18766)
}

#[cfg(debug_assertions)]
pub fn verify_browser_args() -> String {
    format!(
        "--remote-debugging-port={} --remote-debugging-address=127.0.0.1 --host-resolver-rules=\"MAP filemoon.test 127.0.0.1\"",
        verification_debug_port()
    )
}

pub fn browser_args(verify: bool, hardware_acceleration: bool) -> Option<String> {
    let mut parts = Vec::new();
    #[cfg(debug_assertions)]
    if verify {
        parts.push(verify_browser_args());
    }
    #[cfg(not(debug_assertions))]
    let _ = verify;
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
    // Single-flight guard for refresh(): concurrent callers (startup +
    // the 6h loop) must not double-download and double-parse ~136k rules.
    refreshing: AtomicBool,
    // Serializes stats writes: the 60s saver thread races the exit/update
    // saves, so `last_saved_stats` stays consistent with what landed on
    // disk. (Temp paths are unique per write since the F2 fix, so the
    // rename itself no longer needs this lock to avoid tearing.)
    stats_lock: Mutex<()>,
    // Last persisted totals; guarded by stats_lock. `save_stats_if_changed`
    // skips the serialize+fsync write when nothing moved since the last save.
    // Audit M-6: the 60s saver (and the crash handler) skip their fsync
    // write when nothing changed; forced saves (exit, update) bypass it.
    last_saved_stats: Mutex<Option<(usize, usize)>>,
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

#[derive(Debug)]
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
    match engine.deserialize(BUNDLED_SNAPSHOT) {
        Ok(()) => engine,
        Err(err) => {
            // The build-time snapshot only fails if the `adblock` pins in
            // Cargo.toml's [build-dependencies] and [dependencies] drift apart.
            // Audit F11: start from an empty engine instead of compiling the
            // raw lists (~3.7 MB) into the binary as a text fallback — the
            // release contract already pins the two versions equal, and the
            // daily refresh (or a relaunch after a fixed install) restores
            // real rules. An empty engine blocks nothing but must never crash.
            log_error!("Bundled adblock snapshot unreadable ({err:?}); starting with no rules");
            // Audit: fail-open must be visible, like every other
            // degradation — latch the session-long inspection-failure
            // flag so the titlebar shows "ads may slip through" instead
            // of "protected" while an empty engine blocks nothing. The
            // uBOL extension layer still protects, but the native layer
            // is down and the user must know.
            crate::INSPECTION_FAILED.store(true, std::sync::atomic::Ordering::Release);
            engine
        }
    }
}

fn valid_list_with_limit(text: &str, max_bytes: usize) -> bool {
    // Length first: counting lines over an oversized blob would scan the
    // whole string before ever noticing it is invalid. Audit F14: the cap
    // is exclusive on both paths — fresh fetches and cache reads agree
    // (a list exactly at the cap is valid; `read_cached_text` already
    // refuses anything *over* it).
    if text.len() > max_bytes {
        return false;
    }
    let stripped = text.strip_prefix('\u{feff}').unwrap_or(text);
    stripped.starts_with("[Adblock Plus") && stripped.lines().count() > 1000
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
    match read_capped(&stats_path(cache), MAX_JSON_STATE_BYTES) {
        Some(bytes) => match serde_json::from_slice(&bytes) {
            Ok(stats) => stats,
            Err(err) => {
                log_error!("Lifetime stats unreadable; starting from zero: {err}");
                LifetimeStats::default()
            }
        },
        None => LifetimeStats::default(),
    }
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

/// Startup file cap: a corrupt or stray huge file in the app-data dir must
/// degrade to defaults, not OOM/hang the launch while being read whole.
/// Legit snapshots are a few MB of serialized rules; JSON state is KB-scale.
/// Generous multiples of the real sizes, still far below a harmful blob.
const MAX_SNAPSHOT_BYTES: u64 = 128 * 1024 * 1024;
const MAX_JSON_STATE_BYTES: u64 = 1024 * 1024;

/// Temp suffixes handed out by `write_bytes_atomic` (audit follow-up F2:
/// unique per writer so concurrent writers never share a temp path).
/// Module scope (not function-local) so tests can load the live value
/// directly and plant temp-guard directories around the counter's next
/// suffixes. PR #56 kept the counter function-local and added the pid
/// component (`tmp<pid>-<n>`) for cross-process uniqueness — the plant
/// test must therefore plant `tmp<pid>-<n>` names (see there).
static TEMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Metadata-length-first read: refuse oversized files before allocating for
/// them (same pattern as `read_cached_text`). `None` on missing/error/
/// oversized; callers fall back to their existing defaults.
pub(crate) fn read_capped(path: &Path, cap: u64) -> Option<Vec<u8>> {
    use std::io::Read as _;
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if len > cap {
        log_error!("State file too large ({len} bytes, cap {cap}): {path:?}; ignoring it");
        return None;
    }
    // Bounded read (audit S7): the metadata length is racy — a file growing
    // between the check and the read must not exceed the cap.
    let mut bytes = Vec::new();
    file.by_ref().take(cap + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > cap {
        log_error!("State file grew past cap ({cap} bytes): {path:?}; ignoring it");
        return None;
    }
    Some(bytes)
}

fn load_snapshot(cache: &Path) -> Option<Engine> {
    let snapshot = snapshot_path(cache);
    if !snapshot_is_current(cache, &snapshot) {
        return None;
    }
    let bytes = read_capped(&snapshot, MAX_SNAPSHOT_BYTES)?;
    let mut engine = Engine::default();
    match engine.deserialize(&bytes) {
        Ok(()) => Some(engine),
        Err(err) => {
            // Audit D5: the caller decides the fallback (deferred path
            // falls back to the cache text; this log must not claim it).
            log_error!("Adblock snapshot unreadable; caller falls back: {err:?}");
            None
        }
    }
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

/// Best-effort sweep of `write_bytes_atomic` temp litter: a process
/// killed mid-write leaves `.tmp<pid>-<n>` files that are never renamed
/// away, and only `*.dat` snapshots are pruned at startup. Sweeps every
/// stem in the cache's directory (the settings and crash-record writers
/// share the data dir) whose embedded pid is not alive — this process's
/// own id counts as alive, so a concurrent verify process sharing the
/// directory never loses a live temp mid-write (review D3).
fn sweep_stale_temps(cache: &Path) {
    let Some(parent) = cache.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(pid) = temp_pid(name) else {
            continue;
        };
        if pid != std::process::id() && !crate::process_is_alive(pid) {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// Extract the pid from a `write_bytes_atomic` temp file name
/// (`<stem>.tmp<pid>-<n>`). Returns `None` for non-temp names, so the
/// sweep never touches real state files. Pure so the parse rule is
/// unit-testable.
fn temp_pid(name: &str) -> Option<u32> {
    let rest = name.split(".tmp").nth(1)?;
    let pid_str = rest.split('-').next()?;
    pid_str.parse::<u32>().ok()
}

pub(crate) fn write_bytes_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Audit follow-up F2 (relaunch loss): the temp path must be unique per
    // writer. `toggle` and `save_layout` both serialize struct writes under
    // `write_lock`, but `write_bytes_atomic` is also called unlocked (stats,
    // snapshot, cache) — and, crucially, concurrent settings writers on
    // distressed runners can interleave create/write/rename through one
    // shared `<path>.tmp`, landing a stale rename last and reverting the
    // newest value on disk. A per-call unique suffix removes the shared
    // temp entirely: each rename publishes exactly its own bytes.
    let unique = TEMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    // The pid separates writers across processes: production is
    // single-instance, but verify mode shares one settings dir across
    // concurrent `--verify` processes, each starting its counter at 0 —
    // without the pid, simultaneous writes could interleave
    // create/write/rename on the same `.tmp0`.
    let temporary = path.with_extension(format!("tmp{}-{unique}", std::process::id()));
    // Flush before the rename so a power loss cannot leave a zero-length or
    // stale cache/snapshot behind. Writes here are infrequent (settings,
    // stats, the daily list cache), so the sync cost is negligible.
    //
    // Hardened (review follow-up): `create_new(true)` + retry on
    // `AlreadyExists` instead of truncate-following `File::create`. The
    // temp name is predictable (`<path>.tmp<pid>-<n>`, counter from 0 per
    // process), so a same-user local attacker who can write the app-data
    // dir could pre-plant a symlink at the temp path and have the write
    // follow it (clobbering an arbitrary file the app can write). Refusing
    // to follow — and retrying with the next counter — closes that hole
    // without changing steady-state behavior (a genuine collision is
    // impossible in-process: the counter is monotonic).
    // Review D3: track the attempt this call actually created (if any) so
    // failure cleanup removes *that* partial file — never the originally
    // collided path (which this call never created; removing it could
    // unlink a stale/planted temp another writer owns), and never leave a
    // retry attempt's partial file behind when the write fails mid-stream.
    let mut created: Option<PathBuf> = None;
    let result = (|| {
        use std::io::Write;
        let mut attempt = temporary.clone();
        for _ in 0..16 {
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&attempt)
            {
                Ok(mut file) => {
                    created = Some(attempt.clone());
                    file.write_all(bytes)?;
                    file.sync_all()?;
                    std::fs::rename(&attempt, path)?;
                    return Ok(());
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                    let next = TEMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    attempt = path.with_extension(format!("tmp{}-{next}", std::process::id()));
                    continue;
                }
                Err(err) => return Err(err),
            }
        }
        Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists))
    })();
    if result.is_err() {
        if let Some(created_path) = created {
            // Best-effort cleanup so failed writes do not litter `.tmp` files.
            let _ = std::fs::remove_file(&created_path);
        }
    }
    result?;
    // Best-effort directory sync so the rename itself survives a crash
    // (audit C6). Harmless on Windows where directory sync is a no-op.
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        if let Ok(dir) = std::fs::File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    Ok(())
}

fn cache_is_fresh(cache: &Path, now: SystemTime) -> bool {
    match std::fs::metadata(cache).and_then(|meta| meta.modified()) {
        Ok(modified) => match now.duration_since(modified) {
            // Clock stepped back behind the mtime: a future-dated cache is
            // certainly not expired.
            Err(_) => true,
            Ok(age) => age < CACHE_TTL,
        },
        Err(_) => false,
    }
}

/// Expire the cache AND its snapshot so the next launch re-fetches /
/// re-parses instead of treating a stale snapshot as current. Called
/// from the deferred-upgrade thread when its snapshot write fails (the
/// `apply_refresh` path needs no expiry — it writes the snapshot first
/// and propagates the error before persisting anything).
///
/// Both halves matter (audit D1): backdating only the cache to
/// `now − TTL − 60s` would make any valid snapshot younger than that
/// stamp satisfy `snapshot_is_current` (`snap_time >= cache_time`),
/// loading stale rules next launch and letting a 304 `touch_cache`
/// round stamp them fresh forever. So the snapshot is backdated
/// *below* the cache stamp and then removed best-effort; either step
/// alone suffices, together they also cover a removal that fails.
/// Best-effort throughout, exactly like the `set_modified` calls in
/// [`touch_cache`].
fn expire_cache(cache: &Path) {
    // Audit L-6 / follow-up F4: plain subtraction panics if the clock sits
    // within TTL+60s of the epoch (clock set near 1970), and with the
    // release profile's `panic = "abort"` that turns this recoverable
    // background-thread expiry into a process abort. `checked_sub` + epoch
    // fallback keeps every staleness comparison intact on such a clock.
    let stale = SystemTime::now()
        .checked_sub(CACHE_TTL + Duration::from_secs(60))
        .unwrap_or(SystemTime::UNIX_EPOCH);
    if let Ok(file) = std::fs::OpenOptions::new().write(true).open(cache) {
        let _ = file.set_modified(stale);
    }
    let snapshot = snapshot_path(cache);
    if let Ok(file) = std::fs::OpenOptions::new().write(true).open(&snapshot) {
        let _ = file.set_modified(
            stale
                .checked_sub(Duration::from_secs(60))
                .unwrap_or(SystemTime::UNIX_EPOCH),
        );
    }
    let _ = std::fs::remove_file(&snapshot);
}

fn touch_cache(cache: &Path) {
    let now = SystemTime::now();
    // Touch the snapshot FIRST (only when it already matches the cache):
    // stamping the cache newer than the snapshot would make the snapshot
    // look stale, and stamping a stale snapshot "now" after a 304 round
    // would lock in cache/snapshot divergence forever. Snapshot-first with
    // an equal-or-later stamp keeps `snapshot_is_current` true after touch.
    if snapshot_is_current(cache, &snapshot_path(cache)) {
        if let Ok(file) = std::fs::OpenOptions::new()
            .write(true)
            .open(snapshot_path(cache))
        {
            let _ = file.set_modified(now);
        }
    }
    if let Ok(file) = std::fs::OpenOptions::new().write(true).open(cache) {
        let _ = file.set_modified(now);
    }
}

fn load_meta(cache: &Path) -> RefreshMeta {
    match read_capped(&meta_path(cache), MAX_JSON_STATE_BYTES) {
        Some(bytes) => match serde_json::from_slice(&bytes) {
            Ok(meta) => meta,
            Err(err) => {
                log_error!("Adblock list validators unreadable; re-downloading lists: {err}");
                RefreshMeta::default()
            }
        },
        None => RefreshMeta::default(),
    }
}

/// Read the cached rules text, refusing oversized files before allocating
/// for them: a corrupt or stray multi-hundred-MB cache must not hang or OOM
/// startup before the size cap is ever consulted.
fn read_cached_text(cache: &Path) -> Option<String> {
    // Bounded read (audit follow-up F6): the old metadata-length-then-
    // `read_to_string` pattern reintroduced the growing-file race that
    // `read_capped`'s `take(cap + 1)` was added to close — a cache that
    // grows between the length check and the read allocated unboundedly.
    // (`read_capped` already logs the oversized case, so the explicit
    // length check is gone.)
    let bytes = read_capped(cache, MAX_COMBINED_CACHE_BYTES as u64)?;
    match String::from_utf8(bytes) {
        Ok(text) if valid_cache(&text) => Some(text),
        Ok(_) => {
            log_error!("Adblock cache invalid; ignoring it");
            None
        }
        Err(_) => {
            log_error!("Adblock cache is not valid UTF-8; ignoring it");
            None
        }
    }
}

fn save_meta(cache: &Path, meta: &RefreshMeta) {
    // A failed validators write is benign (the next launch re-downloads),
    // but a permanently failing disk must leave a trace in the log.
    if let Ok(bytes) = serde_json::to_vec(meta) {
        if let Err(err) = write_bytes_atomic(&meta_path(cache), &bytes) {
            log_error!("Save adblock validators: {err}");
        }
    }
}

/// Maximum redirect hops followed for a single list fetch (audit M-1).
const MAX_LIST_REDIRECTS: usize = 3;

/// Whether `to` is an acceptable redirect target for a list fetch starting
/// at `from`: same scheme (so https can never be downgraded to plaintext)
/// and same registrable domain (so an upstream CDN move within
/// easylist.to keeps working, but a bounce to a lookalike or third-party
/// host does not). The agent itself stays at `max_redirects(0)`; redirects
/// are followed manually under this policy. Pure so the rule is
/// unit-testable without the network stack.
fn allowed_list_redirect(from: &Url, to: &Url) -> bool {
    to.scheme() == from.scheme()
        && match (from.host_str(), to.host_str()) {
            (Some(a), Some(b)) => {
                !a.is_empty() && registered_domain_slice(a) == registered_domain_slice(b)
            }
            _ => false,
        }
}

fn fetch_list(
    agent: &ureq::Agent,
    uri: &str,
    conditional: Option<&ListMeta>,
) -> Result<FetchOutcome, String> {
    let mut url = Url::parse(uri).map_err(|err| err.to_string())?;
    let mut redirects_left = MAX_LIST_REDIRECTS;
    let mut response = loop {
        let mut request = agent.get(url.as_str());
        // Conditional validators belong to the original resource; send them
        // only on the first hop. A redirect target answers 200 with its own
        // validators, which the caller stores from the final response.
        if redirects_left == MAX_LIST_REDIRECTS {
            if let Some(meta) = conditional {
                if let Some(etag) = meta.etag.as_deref() {
                    request = request.header("If-None-Match", etag);
                }
                if let Some(last_modified) = meta.last_modified.as_deref() {
                    request = request.header("If-Modified-Since", last_modified);
                }
            }
        }
        let response = request.call().map_err(|err| err.to_string())?;
        let status = response.status().as_u16();
        // Audit M-1: follow a bounded chain of same-domain, same-scheme
        // redirects instead of failing every refresh forever if the
        // upstream ever moves behind a CDN redirect. 304 is terminal
        // (it is the conditional success case below), not a redirect.
        if !(300..400).contains(&status) || status == 304 {
            break response;
        }
        if redirects_left == 0 {
            return Err("adblock list fetch exceeded redirect limit".into());
        }
        let Some(location) = response
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
        else {
            return Err(format!(
                "adblock list fetch returned HTTP {}",
                response.status()
            ));
        };
        let next = url.join(&location).map_err(|err| err.to_string())?;
        if !allowed_list_redirect(&url, &next) {
            return Err(format!("adblock list redirect refused: {url} -> {next}"));
        }
        url = next;
        redirects_left -= 1;
    };
    if response.status() == 304 {
        return Ok(FetchOutcome::NotModified);
    }
    // The agent stays at max_redirects(0) and the loop above applies
    // allowed_list_redirect, so a list URL can never be silently downgraded
    // to plaintext or a lookalike host; anything non-2xx/non-304 is refused.
    if !(200..300).contains(&response.status().as_u16()) {
        return Err(format!(
            "adblock list fetch returned HTTP {}",
            response.status()
        ));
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

/// One fetched pane of the combined rules text. `Failed` panes keep their
/// previously cached text alive in `refresh` instead of discarding every list.
enum PaneSource {
    Fresh(String),
    /// This pane's own slice of the previously cached combined text,
    /// verified current by a 304 (`NotModified`).
    Verified(String),
    /// This pane's cached slice reused because its fetch *failed*. The
    /// round still lands (the pane keeps stale rules alive), but it must
    /// not be stamped fresh — see `fetch_all_lists`'s result contract.
    ErrorCached(String),
    Failed,
}

/// Result of a successful `fetch_all_lists` round: the combined text and
/// validators to persist, plus whether the round is fully verified
/// (`Complete`, safe to stamp fresh) or landed with an error-cached pane
/// (`Partial`, keep the stale stamp so the delayed retry repolls).
#[derive(Debug)]
enum FetchRound {
    Complete(String, RefreshMeta),
    Partial(String, RefreshMeta),
}

/// Split combined cached text into per-list panes. Every list starts with an
/// `[Adblock Plus` header at a line start, so each line-start header begins a
/// new pane; a leading BOM is stripped (the list validator tolerates it, so
/// panes re-join cleanly). Panes are returned best-effort: callers match by
/// index and treat an uncovered pane as a failed round (never the whole
/// text, which would misalign the panes by index on the next round).
fn split_cached_panes(cached: &str) -> Vec<&str> {
    let body = cached.strip_prefix('\u{feff}').unwrap_or(cached);
    if body.is_empty() {
        return Vec::new();
    }
    // Anchored search: only headers at string start or after '\n' split.
    let mut starts = vec![0];
    let mut search_from = 0;
    while let Some(rel) = body[search_from..].find("\n[Adblock Plus") {
        starts.push(search_from + rel + 1);
        search_from += rel + 1 + "[Adblock Plus".len();
    }
    let mut panes = Vec::with_capacity(starts.len());
    for (i, &start) in starts.iter().enumerate() {
        let end = starts.get(i + 1).copied().unwrap_or(body.len());
        panes.push(&body[start..end]);
    }
    panes
}

/// Whether a successful `fetch_all_lists` round may stamp the cache
/// fresh (24 h TTL) and end the retry loop. Only a fully verified round
/// may: every pane either fetched fresh (200) or answered 304. A pane
/// reused from cache because its fetch *failed* keeps stale rules alive
/// for this session, but freezing the round as fresh would suppress the
/// failed list's retry for the whole 24 h TTL — so an error-cached pane
/// makes the round partial: the combined text still lands (via the
/// `Partial` marker), but `refresh` leaves the cache stamp untouched
/// and retries after the backoff.
fn refresh_is_fresh(any_error_cached: bool) -> bool {
    !any_error_cached
}

fn fetch_all_lists(
    agent: &ureq::Agent,
    urls: &[&str],
    existing_meta: Option<&RefreshMeta>,
    cached_style: Option<&str>,
) -> Result<Option<FetchRound>, String> {
    // Fetches run in parallel; join errors are per-URL so one failure never
    // discards the other list's fresh text.
    // Audit follow-up: fallible Builder spawns instead of `thread::scope` —
    // `Scope::spawn` panics on OS thread-creation refusal, and release builds
    // use `panic = "abort"`, so a transient refusal during the startup or
    // refresh fetch would crash the app instead of degrading to cached rules
    // like every sibling spawn path (F1). A refused spawn is a per-pane Err,
    // which the pane logic below already handles by keeping the cached pane.
    let mut handles: Vec<Option<std::thread::JoinHandle<Result<FetchOutcome, String>>>> =
        Vec::with_capacity(urls.len());
    let mut spawn_errors: Vec<Option<String>> = Vec::with_capacity(urls.len());
    for &uri in urls {
        let conditional = existing_meta.and_then(|map| map.get(uri)).cloned();
        let agent = agent.clone();
        let uri_owned = uri.to_owned();
        match std::thread::Builder::new()
            .name("everglow-list-fetch".into())
            .spawn(move || fetch_list(&agent, &uri_owned, conditional.as_ref()))
        {
            Ok(handle) => {
                handles.push(Some(handle));
                spawn_errors.push(None);
            }
            Err(err) => {
                log_error!("Spawn adblock list fetch thread for {uri}: {err}");
                handles.push(None);
                spawn_errors.push(Some("adblock download thread spawn failed".to_owned()));
            }
        }
    }
    let mut raw: Vec<Result<FetchOutcome, String>> = handles
        .into_iter()
        .zip(spawn_errors)
        .map(|(handle, spawn_error)| match (handle, spawn_error) {
            (Some(handle), None) => handle
                .join()
                .map_err(|_| "adblock download thread panicked".to_owned())
                .and_then(|result| result),
            (None, Some(err)) => Err(err),
            _ => Err("adblock download thread unavailable".to_owned()),
        })
        .collect();
    // Audit (bugs/perf/reliability) F6: a 304 with no cached pane covering
    // it (split mismatch) used to refetch sequentially in the pane loop
    // below — up to the 20 s agent timeout holding the single-flight
    // `refreshing` guard after the parallel phase had already finished.
    // Fetch those fallbacks here, still in parallel: one extra thread per
    // uncovered 304 pane, joined before the pane loop reads `raw`.
    // (Unchanged panes never reach this: a covered 304 keeps its cached
    // slice and makes no second request.)
    //
    // Review D1: coverage comes from the pane split itself, never from
    // `existing_meta` presence — a 304 requires conditional validators,
    // which requires meta, so gating on meta made this rescue dead in
    // every production round. A split that cannot be trusted (panes >
    // urls, dropped below in `cached_panes`) or is too short or absent
    // leaves every 304 pane uncovered. The one round that must NOT
    // refetch is the all-304 short-circuit below (`Ok(None)`): when
    // every pane answered 304 nothing changed, so refetching would turn
    // a no-change round into full downloads and rewrite the cache. Skip
    // the rescue only in exactly that round.
    let pane_count = cached_style.map(|text| split_cached_panes(text).len());
    let pane_count_trusted = pane_count.is_some_and(|count| count <= urls.len());
    let all_304 = existing_meta.is_some()
        && raw
            .iter()
            .all(|outcome| matches!(outcome, Ok(FetchOutcome::NotModified)));
    let mut fallback_handles: Vec<Option<std::thread::JoinHandle<Result<FetchOutcome, String>>>> =
        Vec::with_capacity(urls.len());
    let mut fallback_errors: Vec<Option<String>> = Vec::with_capacity(urls.len());
    for (index, (&uri, outcome)) in urls.iter().zip(raw.iter()).enumerate() {
        let covered = pane_count_trusted && index < pane_count.unwrap_or(0);
        let uncovered_304 =
            !all_304 && matches!(outcome, Ok(FetchOutcome::NotModified)) && !covered;
        if !uncovered_304 {
            fallback_handles.push(None);
            fallback_errors.push(None);
            continue;
        }
        let agent = agent.clone();
        let uri_owned = uri.to_owned();
        match std::thread::Builder::new()
            .name("everglow-list-fetch".into())
            .spawn(move || fetch_list(&agent, &uri_owned, None))
        {
            Ok(handle) => {
                fallback_handles.push(Some(handle));
                fallback_errors.push(None);
            }
            Err(err) => {
                log_error!("Spawn adblock list refetch thread for {uri}: {err}");
                fallback_handles.push(None);
                fallback_errors.push(Some("adblock download thread spawn failed".to_owned()));
            }
        }
    }
    for ((outcome, handle), spawn_error) in
        raw.iter_mut().zip(fallback_handles).zip(fallback_errors)
    {
        if handle.is_none() && spawn_error.is_none() {
            continue;
        }
        let fallback = match (handle, spawn_error) {
            (Some(handle), None) => handle
                .join()
                .map_err(|_| "adblock download thread panicked".to_owned())
                .and_then(|result| result),
            (None, Some(err)) => Err(err),
            _ => Err("adblock download thread unavailable".to_owned()),
        };
        // Audit F4 / review D1: a failed refetch used to collapse into
        // the generic "incomplete" round error with no trace of which
        // list or why. Log it like the sibling refresh failure below;
        // the pane loop still treats it as `Failed` and fails the round
        // safely. A refetch answering `NotModified` again (unconditional
        // fetch, so the server still claims unchanged but no pane text
        // exists to reuse) is logged too — it lands in the same failed
        // round either way.
        match &fallback {
            Err(err) => {
                log_error!("Adblock list 304-refetch failed; treating pane as failed: {err}");
            }
            Ok(FetchOutcome::NotModified) => {
                log_error!(
                    "Adblock list 304-refetch answered NotModified again; treating pane as failed"
                );
            }
            Ok(FetchOutcome::Updated { .. }) => {}
        }
        *outcome = fallback;
    }
    if all_304 {
        return Ok(None);
    }
    let mut combined = Vec::with_capacity(urls.len());
    let mut next_meta = RefreshMeta::new();
    let mut any_fresh = false;
    let mut any_gap = false;
    let mut any_error_cached = false;
    // Per-list cached panes: a failed pane contributes only its own cached
    // slice, never the whole combined text. Pushing the whole cache on every
    // partial round and writing it back would duplicate the other list each
    // round until the cache blew the validity cap and protection froze on
    // the bundled lists.
    //
    // A pane-count mismatch means the split cannot be trusted: a list whose
    // text contains a line-start `[Adblock Plus` inside a rule/comment
    // yields extra panes, and index-slicing them would hand each list the
    // wrong text — which, with `any_fresh` still true, would be persisted
    // as the new cache. Drop to no-cache so uncovered panes fail the round
    // safely instead. (Too few panes is already covered by the `get`
    // fallthroughs below; this rejects the too-many case explicitly.)
    let cached_panes: Vec<&str> = match cached_style.map(split_cached_panes) {
        Some(panes) if panes.len() <= urls.len() => panes,
        _ => Vec::new(),
    };
    for (index, (&uri, outcome)) in urls.iter().zip(raw).enumerate() {
        let source = match outcome {
            Ok(FetchOutcome::Updated { text, meta }) => {
                any_fresh = true;
                next_meta.insert(uri.to_owned(), meta);
                PaneSource::Fresh(text)
            }
            // 304: reuse this pane's cached slice directly. Refetching it
            // unconditionally doubled requests for unchanged lists on every
            // partial-refresh round; only fall back to a refetch when there
            // is no cached pane to reuse. Audit F6: an uncovered 304 was
            // already refetched in parallel above (`raw` holds the
            // unconditional-fetch outcome, with its failure logged there),
            // so a `NotModified` reaching this arm still has no pane and
            // fails the round like any other uncovered pane — no serial
            // fetch remains.
            Ok(FetchOutcome::NotModified) => match cached_panes.get(index) {
                Some(pane) => PaneSource::Verified((*pane).to_owned()),
                None => PaneSource::Failed,
            },
            Err(err) => {
                log_error!("Adblock list refresh for {uri} failed; keeping cached rules: {err}");
                match cached_panes.get(index) {
                    Some(pane) => PaneSource::ErrorCached((*pane).to_owned()),
                    None => PaneSource::Failed,
                }
            }
        };
        match source {
            // Fresh and cached panes both append unconditionally: panes are
            // per-index, so a pane can only equal an earlier one when two
            // lists are byte-identical — and then skipping it wrote a
            // one-pane cache tagged fresh for both URLs.
            PaneSource::Fresh(text) => combined.push(text),
            PaneSource::Verified(pane) => combined.push(pane),
            PaneSource::ErrorCached(pane) => {
                any_error_cached = true;
                combined.push(pane);
            }
            PaneSource::Failed => {
                // No per-pane cached slice covers this list (no cache, or a
                // split that cannot cover it — e.g. a single-list legacy
                // cache). Writing the fresh panes as "fresh" would cache a
                // partial list for the whole TTL and suppress the missing
                // one; falling back to the whole cached text misaligns the
                // panes by index on the next round. Treat the round as a
                // failure instead: nothing is written, and the delayed
                // retry repolls.
                any_gap = true;
            }
        }
    }
    if !any_fresh {
        // Nothing fresh landed: keep the previous engine/cache untouched and
        // let refresh()'s delayed retry (or the TTL gate) repoll later
        // instead of rewriting the cache with its own contents.
        return Err("no adblock list fetch succeeded this round".into());
    }
    if combined.is_empty() || any_gap {
        return Err("adblock list fetch incomplete and no cache is available".into());
    }
    // Untouched panes keep their previous validators so the next launch can
    // still answer 304 for them instead of re-downloading.
    if let Some(old) = existing_meta {
        for (uri, meta) in old.iter() {
            next_meta.entry(uri.clone()).or_insert_with(|| meta.clone());
        }
    }
    let text = combined.join("\n");
    if refresh_is_fresh(any_error_cached) {
        Ok(Some(FetchRound::Complete(text, next_meta)))
    } else {
        Ok(Some(FetchRound::Partial(text, next_meta)))
    }
}

impl Blocker {
    /// Audit F8 + M-2 (deferred): the ~6.5 MB on-disk snapshot deserialize
    /// used to run synchronously on the setup (UI) thread, stalling first
    /// paint on slow-disk/AV-hit machines. `Blocker::new` now starts from
    /// the bundled engine and the snapshot thread deserializes + swaps the
    /// on-disk snapshot in the background (same `snapshot_lock` +
    /// generation-guarded swap the upgrade path uses). The bundled engine
    /// deserialize itself stays inline — it is in-binary bytes with no disk
    /// or AV scan in the path. Construction is still timed into desktop.log
    /// (follow-up F7) so a regression in the inline half stays visible.
    pub fn new(cache: &Path, verify: bool, adblock_enabled: bool) -> Arc<Self> {
        let construction_started = std::time::Instant::now();
        // `deferred_cache_parse` holds the on-disk cache text when no snapshot
        // exists yet (the one-time 0.6.x -> 0.7.0 upgrade path). Parsing the
        // full ~136k-line cache inline would freeze first paint on the setup
        // thread, so start from the bundled engine and parse in the background
        // snapshot thread below. `deferred_snapshot` (audit M-2) is the same
        // idea for the common path: a current on-disk snapshot exists, but
        // deserializing ~6.5 MB on the setup thread stalls first paint on
        // slow-disk/AV-hit machines, so the thread deserializes + swaps it.
        let mut deferred_cache_parse: Option<String> = None;
        // Audit: the upgrade-path cache text used to be read + validated
        // inline here (`read_cached_text`: bounded read + UTF-8 + full
        // line-count scan), stalling first paint on the setup thread —
        // only the parse was deferred. Flag it instead and read in the
        // snapshot thread below (same pattern as the deferred-snapshot
        // fallback). `deferred_cache_parse` is then only populated there.
        let mut defer_cache_read = false;
        let mut deferred_snapshot = false;
        // Audit P2 follow-up: the bundled-snapshot deserialize (~3.7 MB
        // of in-binary bytes, 100-160 ms in debug test logs) ran inline
        // on the setup (UI) thread on every path, stalling first paint.
        // Defer it to the snapshot thread like the on-disk snapshot and
        // cache parse, starting from an empty engine. Navigation to the
        // target is gated on the extension-ready handshake, which takes
        // far longer than the swap, so there is no user-visible fail-open
        // window; requests before the swap simply match no rules (the
        // same degraded state a slow snapshot deserialize already
        // produced). Verify mode keeps the inline path: tests assert
        // real blocking immediately.
        let compiled = if verify {
            bundled_engine()
        } else if snapshot_is_current(cache, &snapshot_path(cache)) {
            deferred_snapshot = true;
            Engine::default()
        } else {
            // Upgrade path (0.6.x -> 0.7.0, or corrupt/missing snapshot):
            // defer the cache read+validate to the snapshot thread too.
            defer_cache_read = true;
            Engine::default()
        };
        let lifetime = load_stats(cache);
        let blocker = Arc::new(Self {
            engine: RwLock::new(compiled),
            snapshot_lock: Mutex::new(()),
            snapshot_generation: AtomicU64::new(0),
            refreshing: AtomicBool::new(false),
            stats_lock: Mutex::new(()),
            // `None` until the first successful write: an untouched counter
            // still persists once (harmless), then the saver goes quiet.
            last_saved_stats: Mutex::new(None),
            stats_path: stats_path(cache),
            blocked_base: lifetime.blocked,
            popups_base: lifetime.popups,
            verify,
            // Audit B-1: seed from the persisted preference so a pause
            // survives relaunch (defaults true; old settings files load
            // enabled via the serde default).
            enabled: AtomicBool::new(adblock_enabled),
            blocked: AtomicUsize::new(0),
            popups: AtomicUsize::new(0),
        });
        // Audit P2 follow-up (review D1): spawn whenever `!verify`.
        // The thread's file steps already no-op safely without a
        // parent (`prune_stale_snapshots` returns on an empty parent;
        // snapshot/cache reads miss; writes fail-and-log), so gating on
        // parent existence only risked stranding the empty starting
        // engine forever on a relative cache path with a valid
        // snapshot/cache — the pre-deferral inline deserialize ran
        // unconditionally. A refused spawn falls back to installing
        // the bundled engine inline below (the pre-deferral behavior)
        // instead of degrading the whole session to no rules.
        if !verify {
            let cache_path = cache.to_path_buf();
            let writer = Arc::clone(&blocker);
            // Fallible spawn (audit follow-up F1): bare `thread::spawn`
            // panics when the OS refuses thread creation — an abort in
            // release (`panic = "abort"`) instead of a degraded start.
            if let Err(err) = std::thread::Builder::new()
                .name("everglow-snapshot".into())
                .spawn(move || {
                    prune_stale_snapshots(&cache_path);
                    // Killed-mid-write temp litter from an earlier
                    // same-pid process (pid reuse); live temps of a
                    // concurrent process carry a different pid.
                    sweep_stale_temps(&cache_path);
                    // Audit: on the common path the on-disk snapshot is
                    // deserialized immediately below — installing the
                    // bundled engine first was pure waste (deserialize
                    // ~3.7 MB, swap, drop) on every launch. Load the
                    // snapshot first, under the same generation guards;
                    // install the bundled engine only when no usable
                    // on-disk snapshot exists. "Usable" is judged by the
                    // same gates `load_snapshot` itself applies
                    // (`snapshot_is_current` + the size cap): an
                    // oversized/stale snapshot that `snapshot_is_current`
                    // calls current (e.g. a corrupt file newer than the
                    // cache) still gets the bundled install, so the
                    // session never strands on an empty engine when the
                    // cache text is also missing. A concurrent refresh()
                    // (generation != 0) stays authoritative throughout.
                    // The fail-open window grows by one snapshot-load
                    // duration, but navigation is already gated on the
                    // multi-second extension-ready handshake, so the
                    // exposure is nil.
                    let snapshot_usable = deferred_snapshot
                        && std::fs::metadata(snapshot_path(&cache_path))
                            .map(|meta| meta.len() <= MAX_SNAPSHOT_BYTES)
                            .unwrap_or(false);
                    if writer.snapshot_generation.load(Ordering::Acquire) == 0 && !snapshot_usable {
                        let bundled = bundled_engine();
                        let _guard = writer
                            .snapshot_lock
                            .lock()
                            .unwrap_or_else(|error| error.into_inner());
                        if writer.snapshot_generation.load(Ordering::Acquire) == 0 {
                            let mut slot = writer
                                .engine
                                .write()
                                .unwrap_or_else(|error| error.into_inner());
                            if writer.snapshot_generation.load(Ordering::Acquire) == 0 {
                                let old = std::mem::replace(&mut *slot, bundled);
                                drop(slot);
                                drop(old);
                            }
                        }
                    }
                    if deferred_snapshot {
                        // Common path (audit M-2): deserialize the on-disk
                        // snapshot off the setup thread and swap it in. The
                        // generation check keeps a concurrent refresh()
                        // (which bumps snapshot_generation) authoritative;
                        // hold snapshot_lock across the swap for the same
                        // reason as the upgrade path below (audit C1).
                        //
                        // Audit D3 (review round 1): a `None` here used to
                        // strand the session on bundled rules — the old
                        // synchronous path fell back to the deferred
                        // cache-text parse, and `refresh()` cannot recover
                        // while the cache text is fresh (TTL gate). Restore
                        // the fallback: parse the cache text below exactly
                        // like the upgrade path.
                        if writer.snapshot_generation.load(Ordering::Acquire) != 0 {
                            return;
                        }
                        let loaded = load_snapshot(&cache_path);
                        let _guard = writer
                            .snapshot_lock
                            .lock()
                            .unwrap_or_else(|error| error.into_inner());
                        if writer.snapshot_generation.load(Ordering::Acquire) != 0 {
                            return;
                        }
                        if let Some(engine) = loaded {
                            let mut slot = writer
                                .engine
                                .write()
                                .unwrap_or_else(|error| error.into_inner());
                            if writer.snapshot_generation.load(Ordering::Acquire) != 0 {
                                return;
                            }
                            let old = std::mem::replace(&mut *slot, engine);
                            drop(slot);
                            drop(old);
                            return;
                        }
                        // Unreadable snapshot: fall through to the cache
                        // text parse (the upgrade path), generation-guarded
                        // like everything else in this thread.
                        drop(_guard);
                        if writer.snapshot_generation.load(Ordering::Acquire) != 0 {
                            return;
                        }
                        deferred_cache_parse = read_cached_text(&cache_path);
                        if deferred_cache_parse.is_none() {
                            // Review D7: the snapshot was metadata-usable
                            // but `load_snapshot` rejected it (corrupt
                            // bytes, size race, snapshot turned stale)
                            // and the cache text also misses — install
                            // the bundled engine (generation-guarded)
                            // instead of stranding the session on the
                            // empty starting engine until refresh. (The
                            // pre-audit path installed bundled first, so
                            // this covered the case.)
                            if writer.snapshot_generation.load(Ordering::Acquire) == 0 {
                                let bundled = bundled_engine();
                                if writer.snapshot_generation.load(Ordering::Acquire) == 0 {
                                    let mut slot = writer
                                        .engine
                                        .write()
                                        .unwrap_or_else(|error| error.into_inner());
                                    if writer.snapshot_generation.load(Ordering::Acquire) == 0 {
                                        let old = std::mem::replace(&mut *slot, bundled);
                                        drop(slot);
                                        drop(old);
                                    }
                                }
                            }
                            return;
                        }
                    }
                    // Audit: read the deferred cache text here, off the
                    // setup thread (see `defer_cache_read` above), unless
                    // the deferred-snapshot fallback already populated it.
                    if defer_cache_read && deferred_cache_parse.is_none() {
                        if writer.snapshot_generation.load(Ordering::Acquire) != 0 {
                            return;
                        }
                        deferred_cache_parse = read_cached_text(&cache_path);
                    }
                    if let Some(cached) = deferred_cache_parse {
                        // Upgrade path: parse the cached lists off the setup thread,
                        // swap them in, and persist a snapshot for the next launch.
                        // The generation check keeps a concurrent refresh() (which
                        // bumps snapshot_generation) authoritative. Parse+serialize
                        // run unlocked: snapshot_lock only serializes file writes
                        // (refresh() takes it for cache/snapshot/meta), and holding
                        // it across the multi-second parse stalled refresh writes.
                        if writer.snapshot_generation.load(Ordering::Acquire) != 0 {
                            return;
                        }
                        let engine = engine_from_lines(cached.lines());
                        let bytes = engine.serialize();
                        // Hold snapshot_lock across the swap AND the write
                        // (audit C1 companion): re-checking generation only
                        // under the engine write lock left a window where a
                        // concurrent refresh() could persist a fresh snapshot
                        // while this thread then overwrote it with the stale
                        // parsed cache.
                        let _guard = writer
                            .snapshot_lock
                            .lock()
                            .unwrap_or_else(|error| error.into_inner());
                        if writer.snapshot_generation.load(Ordering::Acquire) != 0 {
                            return;
                        }
                        {
                            let mut slot = writer
                                .engine
                                .write()
                                .unwrap_or_else(|error| error.into_inner());
                            if writer.snapshot_generation.load(Ordering::Acquire) != 0 {
                                return;
                            }
                            let old = std::mem::replace(&mut *slot, engine);
                            drop(slot);
                            drop(old);
                        }
                        if writer.snapshot_generation.load(Ordering::Acquire) != 0 {
                            return;
                        }
                        if let Err(err) = write_bytes_atomic(&snapshot_path(&cache_path), &bytes) {
                            log_error!("Adblock snapshot write: {err}");
                            // Audit F3: expire the cache so the next launch
                            // re-fetches/re-parses instead of blessing the
                            // stale snapshot via a 304 `touch_cache` round.
                            expire_cache(&cache_path);
                        }
                    }
                })
            {
                log_error!("Spawn snapshot thread: {err}");
                // Review D1 fallback: the snapshot thread never ran, so
                // install the bundled engine inline (the pre-deferral
                // behavior) rather than stranding the session on the
                // empty starting engine. Generation-guarded like the
                // thread's swaps so a concurrent refresh() stays
                // authoritative.
                if blocker.snapshot_generation.load(Ordering::Acquire) == 0 {
                    let bundled = bundled_engine();
                    let _guard = blocker
                        .snapshot_lock
                        .lock()
                        .unwrap_or_else(|error| error.into_inner());
                    if blocker.snapshot_generation.load(Ordering::Acquire) == 0 {
                        let mut slot = blocker
                            .engine
                            .write()
                            .unwrap_or_else(|error| error.into_inner());
                        if blocker.snapshot_generation.load(Ordering::Acquire) == 0 {
                            let old = std::mem::replace(&mut *slot, bundled);
                            drop(slot);
                            drop(old);
                        }
                    }
                }
            }
        }
        if !verify {
            // Audit follow-up F7: time the construction so an inline-cost
            // regression stays visible in desktop.log instead of silently
            // lengthening the loading screen. The on-disk snapshot
            // deserialize itself moved to the snapshot thread (audit M-2);
            // this now times the remaining inline half (bundled engine).
            // Info channel only — never `last_error`.
            crate::diagnostics::record_info(&format!(
                "Blocker construction took {} ms",
                construction_started.elapsed().as_millis()
            ));
        }
        blocker
    }

    /// Cheap pre-filter so WebView2's UI-thread callback skips COM header/context lookups for
    /// non-HTTP(S)/WS(S) URIs, first-party/essential hosts, or when protection is paused.
    /// Returns the parsed URL once so `blocks_inspected` never re-parses it.
    pub fn should_inspect(&self, uri: &str) -> Option<Url> {
        // Case-insensitive scheme check: a non-lowercased scheme must not
        // escape native inspection. Audit F2: ws/wss are inspected too —
        // the handler only ran for filter-matched URIs, and this gate
        // would have rejected a `ws://` URI anyway, so tracker
        // WebSocket handshakes bypassed native inspection entirely.
        let has_http_scheme = uri
            .get(..7)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
            || uri
                .get(..8)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
            || uri
                .get(..5)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("ws://"))
            || uri
                .get(..6)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("wss://"));
        if !self.enabled.load(Ordering::Relaxed) || !has_http_scheme {
            return None;
        }
        // Fast path: extract the host by scanning instead of a full parse, so
        // the common "skip this request" case costs no allocation on the UI
        // thread. Only non-essential hosts pay for the real parse below, and
        // that parse is the single one `blocks_inspected` relies on.
        if let Some(host) = extract_host(uri) {
            if crate::origins::is_essential_host_str(host) {
                return None;
            }
        }
        let url = Url::parse(uri).ok()?;
        if matches!(url.scheme(), "http" | "https" | "ws" | "wss")
            && !crate::origins::is_essential_host(&url)
        {
            Some(url)
        } else {
            None
        }
    }

    /// Test whether the (already parsed) request URL is blocked.
    ///
    /// `source_host` and `third_party` are computed by the caller from the
    /// Referer/document fallback; this avoids a second full URL parse plus the
    /// public-suffix lookup `Request::new` used to repeat per request.
    /// Passing an empty `source_host` (or `third_party = true`) matches both
    /// first- and third-party-scoped rules, mirroring `Request::new`'s
    /// unparseable-source path.
    pub fn blocks_inspected(
        &self,
        uri: &str,
        url: &Url,
        source_host: &str,
        third_party: bool,
        kind: &str,
    ) -> bool {
        // Localize the pause invariant here instead of relying on every
        // caller gating first (`should_inspect` already checks too, but a
        // future caller must not be able to block while paused by
        // forgetting). This load orders before the verify probe below so
        // a paused blocker never counts a probe hit.
        if !self.enabled.load(Ordering::Relaxed) {
            return false;
        }
        if self.verify && uri.contains("/desktop-ad-probe") {
            self.blocked.fetch_add(1, Ordering::Relaxed);
            return true;
        }
        // adblock's Request::new resolves the registrable domain itself; the
        // preparsed constructor skips that lookup, so third_party is supplied
        // by the caller using the same rule (source domain != request domain,
        // with "no known source" treated as third-party).
        // Audit follow-up F2: the `url` crate folds case but keeps a trailing
        // FQDN dot, and the engine matches rules against these raw hostnames
        // — `ad.doubleclick.net.` must trim to `ad.doubleclick.net` like
        // everywhere else (`extract_host`, `registered_domain_slice`, the
        // origin gates) or `||doubleclick.net^`-style rules can miss on the
        // dotted spelling Chromium resolves to the same host. Same for the
        // source side (review D4): a dotted Referer/document host must not
        // escape `$domain=`-scoped rules, so both sides trim here, centrally,
        // covering every caller (`blocks` and the native handler alike).
        let hostname = url.host_str().unwrap_or_default().trim_end_matches('.');
        let source_host = source_host.trim_end_matches('.');
        // Audit F1: pass the normalized serialization, not the raw URI.
        // `Request::preparsed` slices the scheme verbatim and compares it
        // case-sensitively (`== "http"`/`"https"`), so an uppercase-scheme
        // URI (`HTTPS://…`) was silently marked unsupported and escaped
        // blocking entirely. `url.as_str()` is already normalized (lowercase
        // scheme/host, default port dropped), matching `Request::new`.
        let request = Request::preparsed(url.as_str(), hostname, source_host, kind, third_party);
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

    /// Unparsed-URI convenience over `should_inspect` + `blocks_inspected`
    /// (with inline source classification, request-side cache included).
    /// Production callers that already hold a parsed URL use
    /// `blocks_inspected` directly (the external-link handoff in
    /// `popups::open_external`); this stays for tests.
    #[allow(dead_code)]
    pub fn blocks(&self, uri: &str, source: &str, kind: &str) -> bool {
        let Some(url) = self.should_inspect(uri) else {
            return false;
        };
        let parsed_source = Url::parse(source).ok();
        // Classified inline (not via classify_source) so F2's request-side
        // cache applies here too; semantics stay identical to classify_source.
        let (source_host, third_party) = match &parsed_source {
            Some(src) => {
                let source_host_str = src.host_str().unwrap_or_default();
                let host = source_host_str.to_owned();
                let third_party = crate::with_request_domain(&url, |request_domain| {
                    registered_domain_slice(source_host_str) != request_domain
                });
                (host, third_party)
            }
            None => (String::new(), true),
        };
        // Unparseable source (empty string from WebView2 when no Referer):
        // keep Request::new's semantics — third-party with no source host.
        self.blocks_inspected(uri, &url, &source_host, third_party, kind)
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

    /// Spawn a background thread that persists lifetime totals every 60s, so
    /// a kill/crash/power loss loses at most a minute of counts instead of the
    /// whole session. Audit L-12: the `Arc::strong_count` exit check below
    /// rarely fires in practice — long-lived COM handler closures hold the
    /// `Blocker` for the process lifetime, so the saver effectively runs
    /// until exit (harmless: one 60 s sleep loop, quiet disk when idle).
    /// Audit M-6: the periodic save skips the fsync write when the totals
    /// are unchanged since the last persist (idle session = quiet disk).
    pub fn spawn_stats_saver(self: &Arc<Self>) {
        if self.verify {
            return;
        }
        let saver = Arc::clone(self);
        // Fallible spawn (audit follow-up F1): a refused thread must
        // degrade to "no periodic saver" (exit-time save still persists),
        // not panic/abort.
        if let Err(err) = std::thread::Builder::new()
            .name("everglow-stats-saver".into())
            .spawn(move || loop {
                std::thread::sleep(Duration::from_secs(60));
                if Arc::strong_count(&saver) <= 1 {
                    break;
                }
                // Skip the fsync write when the totals haven't moved; exit-time
                // `save_stats` still persists unconditionally.
                saver.save_stats_if_changed();
            })
        {
            log_error!("Spawn stats saver thread: {err}");
        }
    }

    /// Persist lifetime totals. Called on app exit and before an update restart.
    pub fn save_stats(&self) {
        let _guard = self
            .stats_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if self.verify {
            return;
        }
        let stats = LifetimeStats {
            blocked: self.lifetime_blocked(),
            popups: self.lifetime_popups(),
        };
        if let Ok(bytes) = serde_json::to_vec(&stats) {
            match write_bytes_atomic(&self.stats_path, &bytes) {
                Ok(()) => {
                    let mut last = self
                        .last_saved_stats
                        .lock()
                        .unwrap_or_else(|error| error.into_inner());
                    *last = Some((stats.blocked, stats.popups));
                }
                Err(err) => {
                    log_error!("Save lifetime protection counts: {err}");
                }
            }
        }
    }

    /// Persist lifetime totals only when they moved since the last save.
    /// Used by the 60s saver and the crash handler so an unchanged stats
    /// file is not re-serialized and fsynced every tick; the unconditional
    /// `save_stats` on exit/update-restart is unchanged. No-op in verify
    /// mode (same as `save_stats`).
    pub fn save_stats_if_changed(&self) {
        if self.verify {
            return;
        }
        // Fast path: skip locking the write mutex entirely when unchanged.
        {
            let last = self
                .last_saved_stats
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if *last == Some((self.lifetime_blocked(), self.lifetime_popups())) {
                return;
            }
        }
        self.save_stats();
    }

    pub fn refresh(self: &Arc<Self>, cache: PathBuf) {
        if cache_is_fresh(&cache, SystemTime::now()) {
            return;
        }
        // Single-flight: two callers past the TTL gate must not spawn two
        // threads that both fetch (up to 16 MB) and parse ~136k rules.
        // snapshot_lock serializes file writes only; this guard covers the
        // fetch/parse/swap work and the retry loop inside the thread.
        if self.refreshing.swap(true, Ordering::AcqRel) {
            return;
        }
        struct RefreshGuard(Arc<Blocker>);
        impl Drop for RefreshGuard {
            fn drop(&mut self) {
                self.0.refreshing.store(false, Ordering::Release);
            }
        }
        let blocker = Arc::clone(self);
        let guard_blocker = Arc::clone(self);
        // Fallible spawn (audit follow-up F1): `refreshing` was already
        // swapped true above, and bare `thread::spawn` panics on OS
        // refusal — an abort in release, and in debug the panic unwinds
        // past the not-yet-constructed RefreshGuard, latching
        // `refreshing` forever (every later refresh silently no-ops).
        // On error, hand the flag back before returning.
        if let Err(err) = std::thread::Builder::new()
            .name("everglow-adblock-refresh".into())
            .spawn(move || {
                let _guard = RefreshGuard(guard_blocker);
                // One delayed retry: a startup-time network hiccup should not leave
                // stale rules until the next relaunch. The cache TTL still gates
                // every attempt, so this never turns into a polling loop.
                let mut attempts = 0;
                loop {
                    attempts += 1;
                    // `fetch_all_lists` distinguishes a fully verified round
                    // (every pane fresh or 304 — `Complete`) from one that
                    // landed with an error-cached pane (`Partial`). A
                    // partial round still persists its combined text (the
                    // fresh panes land, the failed pane keeps its cached
                    // rules), but must NOT stamp the cache fresh: leaving
                    // the old stale stamp in place lets the delayed retry
                    // below repoll the failed list instead of freezing it
                    // for the whole 24 h TTL (review F4).
                    let result = {
                        // Block-scoped (review F9 follow-up): clippy rejects
                        // the immediately-invoked closure the old loop used;
                        // the bare block keeps the same early-exit shape.
                        let agent: ureq::Agent = ureq::Agent::config_builder()
                            .timeout_global(Some(Duration::from_secs(20)))
                            .max_redirects(0)
                            .http_status_as_error(false)
                            .build()
                            .into();
                        let cached_text = read_cached_text(&cache);
                        let existing_meta = cached_text.as_ref().map(|_| load_meta(&cache));
                        fetch_all_lists(
                            &agent,
                            &LIST_URLS,
                            existing_meta.as_ref(),
                            cached_text.as_deref(),
                        )
                        .map_err(|err| -> Box<dyn std::error::Error> { err.into() })
                    };
                    let (succeeded, complete) = match &result {
                        Ok(Some(FetchRound::Complete(text, next_meta))) => {
                            let updated = engine_from_lines(text.lines());
                            match apply_refresh(&blocker, &cache, text, updated, next_meta) {
                                Ok(()) => (true, true),
                                Err(err) => {
                                    log_error!("Adblock refresh (attempt {attempts}): {err}");
                                    (false, false)
                                }
                            }
                        }
                        Ok(Some(FetchRound::Partial(text, next_meta))) => {
                            // Persist the combined text (fresh panes land,
                            // the failed pane keeps its cached rules) but
                            // keep the cache stamp stale so the retry
                            // repolls. `apply_refresh` already stamps the
                            // snapshot/cache mtimes fresh on success, so
                            // expire them back below the TTL via the same
                            // best-effort backdating the deferred-upgrade
                            // failure path uses.
                            let updated = engine_from_lines(text.lines());
                            match apply_refresh(&blocker, &cache, text, updated, next_meta) {
                                Ok(()) => {
                                    expire_cache(&cache);
                                    (true, false)
                                }
                                Err(err) => {
                                    log_error!("Adblock refresh (attempt {attempts}): {err}");
                                    (false, false)
                                }
                            }
                        }
                        Ok(None) => {
                            let _guard = blocker
                                .snapshot_lock
                                .lock()
                                .unwrap_or_else(|error| error.into_inner());
                            touch_cache(&cache);
                            (true, true)
                        }
                        Err(err) => {
                            log_error!("Adblock refresh (attempt {attempts}): {err}");
                            (false, false)
                        }
                    };
                    if (succeeded && complete)
                        || attempts >= 2
                        || cache_is_fresh(&cache, SystemTime::now())
                    {
                        break;
                    }
                    std::thread::sleep(Duration::from_secs(60 * attempts));
                }
            })
        {
            self.refreshing.store(false, Ordering::Release);
            log_error!("Spawn adblock refresh thread: {err}");
        }
    }
}

/// Replace the cached rules atomically: a crash mid-write must never leave a truncated list
/// that would silently disable the freshly downloaded rules on the next launch.
fn write_cache(cache: &Path, text: &str) -> std::io::Result<()> {
    write_bytes_atomic(cache, text.as_bytes())
}

/// Persist a refreshed rule set and swap it into the live engine.
/// Persisting BEFORE the swap (audit C1) keeps memory, disk, and the
/// freshness stamp on the old coherent set when the cache write fails;
/// holding `snapshot_lock` across persist + swap keeps the deferred
/// upgrade thread from overwriting the fresh set with the stale cached
/// parse. Build/serialize happen caller-side, outside the lock, so list
/// downloads/parsing never stall the player; the old engine is dropped
/// after releasing the write lock so UI-thread request callbacks never
/// stall on the drop of ~136k rules.
///
/// Write order (audit F3): snapshot first, then cache text, then
/// validators. A snapshot-write failure returns `Err` before anything
/// else is persisted — the old cache text and old validators stay in
/// place, so the refresh loop's retry refetches with the old validators
/// (never an all-304 round that would `touch_cache` a stale snapshot
/// fresh) and re-attempts the whole persist. A cache-write failure after
/// the snapshot landed leaves a *newer* snapshot that
/// `snapshot_is_current` accepts, while the stale cache re-triggers the
/// refresh on the next attempt/launch. After BOTH writes land, the
/// snapshot is stamped to now (the same stamp-then-compare trick
/// `touch_cache` uses): on NTFS the cache write would otherwise carry a
/// strictly later mtime than the snapshot, `snapshot_is_current` would
/// reject the fresh snapshot on the next launch, and startup would pay
/// a full ~136k-line re-parse before the background thread rewrote it.
fn apply_refresh(
    blocker: &Blocker,
    cache: &Path,
    text: &str,
    updated: Engine,
    next_meta: &RefreshMeta,
) -> std::io::Result<()> {
    let snapshot_bytes = updated.serialize();
    let _guard = blocker
        .snapshot_lock
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    write_bytes_atomic(&snapshot_path(cache), &snapshot_bytes)?;
    write_cache(cache, text)?;
    // Both persists landed: keep the snapshot mtime >= the cache mtime
    // so the next launch takes the fast snapshot path (see doc comment).
    // Best-effort like `touch_cache` — a failed stamp only costs the
    // slow fallback parse, never correctness.
    if let Ok(file) = std::fs::OpenOptions::new()
        .write(true)
        .open(snapshot_path(cache))
    {
        let _ = file.set_modified(SystemTime::now());
    }
    save_meta(cache, next_meta);
    prune_stale_snapshots(cache);
    {
        let mut slot = blocker
            .engine
            .write()
            .unwrap_or_else(|error| error.into_inner());
        // Bump inside the engine write lock, before the swap.
        blocker.snapshot_generation.fetch_add(1, Ordering::AcqRel);
        let old = std::mem::replace(&mut *slot, updated);
        drop(slot);
        drop(old);
    }
    Ok(())
}

pub fn allow_navigation(url: &Url, verify: bool) -> bool {
    url.as_str() == "about:blank"
        // Only our bundled extension, and only once its ID is known (unknown
        // ID denies: the ready-page navigation follows the ID being set).
        || crate::extension::is_own_extension(url)
        || (url.scheme() == "https" && crate::origins::allows_host(url))
        || (verify
            && url.scheme() == "http"
            && url.host_str() == Some("127.0.0.1")
            // Audit: `Url::port()` is `None` for the scheme default, so a
            // verify port of 80 (the http default) denied every loopback
            // navigation. `port_or_known_default()` resolves it.
            && url.port_or_known_default() == Some(verification_port()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    /// Wait (bounded, wall-clock) until the deferred snapshot thread has
    /// installed its engine. Audit P2 follow-up: non-verify construction
    /// now starts from an empty engine and the bundled/snapshot/cache
    /// engine lands asynchronously (faster first paint); tests that
    /// assert immediate blocking must wait for the swap instead of
    /// assuming it is inline.
    fn wait_for_engine(b: &Blocker) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !b.blocks("https://ad.doubleclick.net/ad.js", HOME, "script") {
            assert!(
                std::time::Instant::now() < deadline,
                "deferred engine never became ready"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn real_lists_block_ads_but_keep_everglow_and_login() {
        let b = Blocker::new(&PathBuf::from("missing-test-cache"), false, true);
        wait_for_engine(&b);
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
    fn cache_freshness_survives_a_backwards_clock_step() {
        let dir = std::env::temp_dir().join(format!(
            "everglow-cache-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let cache = dir.join("cache.txt");
        std::fs::write(&cache, b"x").unwrap();
        let now = SystemTime::now();
        // Future mtime (clock stepped back): treated as fresh, not stale.
        let future = now + Duration::from_secs(3600);
        {
            let file = std::fs::OpenOptions::new()
                .write(true)
                .open(&cache)
                .unwrap();
            file.set_modified(future).unwrap();
        }
        assert!(cache_is_fresh(&cache, now));
        // A genuinely old mtime is still stale.
        let past = now - Duration::from_secs(25 * 60 * 60);
        {
            let file = std::fs::OpenOptions::new()
                .write(true)
                .open(&cache)
                .unwrap();
            file.set_modified(past).unwrap();
        }
        assert!(!cache_is_fresh(&cache, now));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn extract_host_bails_on_userinfo_and_backslash_authorities() {
        // The fast path must not disagree with WHATWG parsing: authorities
        // with `@` (userinfo) or `\` bail to the full parse.
        assert_eq!(
            extract_host("https://example.com/path"),
            Some("example.com")
        );
        assert_eq!(
            extract_host("https://example.com:8443/path"),
            Some("example.com")
        );
        assert_eq!(extract_host("https://[::1]:8080/path"), Some("::1"));
        assert_eq!(extract_host("https://user@example.com/"), None);
        assert_eq!(extract_host("https://evil.test\\@example.com/"), None);
        assert_eq!(extract_host("https://example.com."), Some("example.com"));
        assert_eq!(extract_host("not-a-url"), None);
    }

    #[test]
    fn should_inspect_accepts_an_uppercase_scheme() {
        let b = Blocker::new(&PathBuf::from("missing-test-cache"), false, true);
        assert!(
            b.should_inspect("HTTPS://ad.doubleclick.net/ad.js")
                .is_some(),
            "uppercase scheme must not escape native inspection"
        );
        assert!(b.should_inspect("data:text/plain,hello").is_none());
    }

    #[test]
    fn should_inspect_admits_websocket_schemes() {
        // Audit F2: the filter patterns and this pre-filter used to
        // admit only http/https, so the `websocket` request-kind
        // mapping was unreachable and tracker sockets bypassed native
        // inspection entirely. Case-insensitivity must hold here too.
        let b = Blocker::new(&PathBuf::from("missing-test-cache"), false, true);
        assert!(b.should_inspect("ws://tracker.example/stream").is_some());
        assert!(b.should_inspect("wss://tracker.example/stream").is_some());
        assert!(b.should_inspect("WSS://tracker.example/stream").is_some());
    }

    #[test]
    fn websocket_handshakes_are_actually_blocked_not_just_inspected() {
        // Audit F2: `should_inspect` passing is not enough — the engine
        // must decide on the request. `Request::preparsed` forces
        // `RequestType::Websocket` for ws/wss schemes, so a generic
        // host rule blocks the handshake like any other request.
        let b = Blocker::new(&PathBuf::from("missing-test-cache"), false, true);
        wait_for_engine(&b);
        assert!(b.blocks("wss://ad.doubleclick.net/socket", HOME, "websocket"));
        assert!(b.blocks("ws://ad.doubleclick.net/socket", HOME, "websocket"));
        assert!(b.blocks("WSS://ad.doubleclick.net/socket", HOME, "websocket"));
    }

    #[test]
    fn uppercase_scheme_is_actually_blocked_not_just_inspected() {
        // Audit F1: `should_inspect` passing is not enough — the preparsed
        // request handed to the engine compared the scheme case-sensitively,
        // so `HTTPS://…` came back unsupported and unblocked.
        let b = Blocker::new(&PathBuf::from("missing-test-cache"), false, true);
        wait_for_engine(&b);
        assert!(b.blocks("HTTPS://ad.doubleclick.net/ad.js", HOME, "script"));
        assert!(b.blocks("HtTpS://ad.doubleclick.net/ad.js", HOME, "script"));
        assert!(b.blocks("HTTP://ad.doubleclick.net/ad.js", HOME, "script"));
    }

    #[test]
    fn trailing_dot_host_is_actually_blocked_not_just_inspected() {
        // Audit follow-up F2: the `url` crate keeps a trailing FQDN dot in
        // `host_str`, and the engine matches suffix rules against that raw
        // hostname — `ad.doubleclick.net.` must block like the undotted
        // spelling, mirroring the uppercase-scheme regression test above.
        let b = Blocker::new(&PathBuf::from("missing-test-cache"), false, true);
        wait_for_engine(&b);
        assert!(b.blocks("https://ad.doubleclick.net./ad.js", HOME, "script"));
        assert!(b.blocks("http://ad.doubleclick.net./ad.js", HOME, "script"));
    }

    #[test]
    fn size_cap_is_exclusive_on_both_paths() {
        // Audit F14: exactly-at-cap is valid; one byte over is not. The
        // fixture needs >1000 lines to pass validity at all, so pad with
        // comment lines (cheap, and they keep the byte math exact).
        let header = "[Adblock Plus 2.0]\n";
        let filler = "! filler\n".repeat(1_500);
        let body = format!("{header}{filler}");
        let cap = body.len();
        assert!(valid_list_with_limit(&body, cap), "at cap must pass");
        assert!(
            !valid_list_with_limit(&format!("{body}x"), cap),
            "over cap must fail"
        );
    }

    #[test]
    fn paused_seed_disables_blocking_from_construction() {
        // Audit B-1: a persisted pause must be honored from construction,
        // not flipped on later by the menu — the relaunch-while-paused
        // case. Seeded `false` blocks nothing even before any toggle.
        let b = Blocker::new(&PathBuf::from("missing-test-cache"), true, false);
        assert!(!b.enabled.load(Ordering::Relaxed));
        assert!(!b.blocks(
            "http://127.0.0.1:18765/desktop-ad-probe.js?top",
            "http://127.0.0.1:18765/",
            "script"
        ));
    }

    #[test]
    fn verify_mode_blocks_probe_only_when_enabled() {
        let b = Blocker::new(&PathBuf::from("missing-test-cache"), true, true);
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
    fn blocks_inspected_honors_the_pause_without_should_inspect() {
        // The pause invariant lives in `blocks_inspected` itself, not only
        // in `should_inspect`: a future caller that skips the gate must
        // still not block (or count) while paused.
        let b = Blocker::new(&PathBuf::from("missing-test-cache"), false, true);
        wait_for_engine(&b);
        let url = Url::parse("https://ad.doubleclick.net/ad.js").unwrap();
        assert!(b.blocks_inspected(
            "https://ad.doubleclick.net/ad.js",
            &url,
            "everglow-1c6db.web.app",
            true,
            "script"
        ));
        b.enabled.store(false, Ordering::Relaxed);
        assert!(!b.blocks_inspected(
            "https://ad.doubleclick.net/ad.js",
            &url,
            "everglow-1c6db.web.app",
            true,
            "script"
        ));
    }

    #[test]
    fn split_pane_count_mismatch_is_treated_as_no_cache() {
        // Regression for the pane-misalignment guard in `fetch_all_lists`:
        // a cached text that splits into more panes than lists (a stray
        // line-start `[Adblock Plus` inside a rule/comment) must not be
        // index-sliced — the mismatch drops to no-cache so uncovered
        // panes fail the round instead of persisting the wrong text.
        //
        // Review D5: drive `fetch_all_lists` itself, not just the split —
        // asserting pane counts alone stays green even if the guard in
        // `fetch_all_lists` is deleted. One list is fresh, the other
        // dead; the 3-pane cache for 2 lists must fail the round rather
        // than reuse a misaligned slice.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let fresh_body = format!(
            "[Adblock Plus 2.0]\n{}",
            (0..1005)
                .map(|i| format!("||fresh{i}.example.test^"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        // Three panes for two lists: a stray line-start header inside
        // pane 1 splits an extra pane, so index 1 would slice the wrong
        // text for pane 2 without the guard.
        let mismatched_cache = format!(
            "[Adblock Plus 2.0]\n{}\n[Adblock Plus stray]\n{}\n[Adblock Plus 2.0]\n{}",
            (0..1002)
                .map(|i| format!("||a{i}.example.test^"))
                .collect::<Vec<_>>()
                .join("\n"),
            (0..1002)
                .map(|i| format!("||b{i}.example.test^"))
                .collect::<Vec<_>>()
                .join("\n"),
            (0..1002)
                .map(|i| format!("||c{i}.example.test^"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        assert_eq!(
            split_cached_panes(&mismatched_cache).len(),
            3,
            "stray header splits an extra pane"
        );
        let body_clone = fresh_body.clone();
        // Exactly one request reaches this listener (the good URL; the
        // dead URL is 127.0.0.1:1 and never connects), so accept once —
        // a second accept() would block forever and hang server.join()
        // (review D6).
        let server = std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{}",
                body_clone.len(),
                body_clone
            );
            let _ = stream.write_all(resp.as_bytes());
        });
        let good_url = format!("http://{addr}/list.txt");
        let dead_url = "http://127.0.0.1:1/dead.txt".to_owned();
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(5)))
            .max_redirects(0)
            .http_status_as_error(false)
            .build()
            .into();
        let result = fetch_all_lists(
            &agent,
            &[good_url.as_str(), dead_url.as_str()],
            None,
            Some(&mismatched_cache),
        );
        assert!(
            result.is_err(),
            "panes.len() > urls.len() must drop the cache and fail the round, not slice misaligned text: {result:?}"
        );
        server.join().unwrap();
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
        // Audit L-16/F1 follow-up: the bundled lists are pinned to the
        // snapshot by the release contract; keep a direct validity check
        // here so a corrupt vendored list fails the unit suite too.
        assert!(valid_list(EASYLIST));
        assert!(valid_list(EASYPRIVACY));
        // A BOM-prefixed body (some mirrors/CDNs add one) is still a real list.
        assert!(valid_list(&format!("\u{feff}{EASYLIST}")));
    }

    #[test]
    fn registered_domains_classify_party_correctly() {
        assert_eq!(registered_domain("www.example.com"), "example.com");
        assert_eq!(registered_domain("example.com"), "example.com");
        assert_eq!(registered_domain("a.b.example.co.uk"), "example.co.uk");
        assert_eq!(registered_domain("127.0.0.1"), "127.0.0.1");
        assert_eq!(registered_domain("localhost"), "localhost");
        // Multi-level suffixes beyond the old hand-rolled table: these are
        // the cases that motivated switching to the full public-suffix
        // list. Under the old table every *.com.cn host collapsed to
        // "com.cn" and every *.github.io host to "github.io", so unrelated
        // registrable domains looked first-party to each other.
        assert_eq!(registered_domain("a.example.com.cn"), "example.com.cn");
        assert_eq!(registered_domain("b.other.com.cn"), "other.com.cn");
        assert_eq!(registered_domain("x.github.io"), "x.github.io");
        assert_eq!(registered_domain("deep.y.github.io"), "y.github.io");
    }

    #[test]
    fn missing_referer_source_is_third_party_by_default() {
        // Empty/unparseable source must not be treated as the Everglow origin:
        // it matches both party scopes, so third-party-only rules still fire.
        let b = Blocker::new(&PathBuf::from("missing-test-cache"), false, true);
        wait_for_engine(&b);
        assert!(b.blocks("https://ad.doubleclick.net/ad.js", "", "script"));
    }

    #[test]
    fn cache_replacement_is_atomic() {
        let dir = std::env::temp_dir().join(format!("everglow-cache-test-{}", std::process::id()));
        let cache = dir.join("adblock-lists.txt");
        write_cache(&cache, "first").unwrap();
        write_cache(&cache, "second").unwrap();
        assert_eq!(std::fs::read_to_string(&cache).unwrap(), "second");
        // No temp residue: unique-per-call names are renamed away, so the
        // legacy shared `.tmp` and every `tmp<N>` sibling are gone.
        assert!(!cache.with_extension("tmp").exists());
        let residue: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
            .filter(|name| name.contains(".tmp"))
            .collect();
        assert!(residue.is_empty(), "temp residue left behind: {residue:?}");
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
    fn stale_temps_are_swept_for_dead_pids_across_all_stems() {
        // Review D3: the common killed-mid-write case is a *previous*
        // process (different, now-dead pid), and the settings /
        // crash-record writers share the data dir under their own stems.
        // The sweep must reclaim dead-pid temps for every stem, keep live
        // pids' temps (a concurrent verify process), and never touch
        // real state files.
        let dir =
            std::env::temp_dir().join(format!("everglow-tempsweep-test-{}", std::process::id()));
        let cache = dir.join("adblock-lists.txt");
        write_cache(&cache, "rules").unwrap();
        let dead_cache_temp = dir.join("adblock-lists.txt.tmp999999-3");
        let dead_settings_temp = dir.join("desktop-settings.json.tmp999999-1");
        let live_temp = dir.join(format!("adblock-lists.txt.tmp{}-3", std::process::id()));
        std::fs::write(&dead_cache_temp, b"stale").unwrap();
        std::fs::write(&dead_settings_temp, b"stale").unwrap();
        std::fs::write(&live_temp, b"live").unwrap();
        sweep_stale_temps(&cache);
        assert!(!dead_cache_temp.exists(), "dead-pid cache temp swept");
        assert!(
            !dead_settings_temp.exists(),
            "dead-pid temp for another writer's stem swept"
        );
        assert!(live_temp.exists(), "live pid's temp untouched");
        assert!(cache.exists(), "real cache untouched");
        // The pid parse rule itself: temp-shaped names only.
        assert_eq!(temp_pid("adblock-lists.txt.tmp1234-7"), Some(1234));
        assert_eq!(temp_pid("desktop-settings.json.tmp42-1"), Some(42));
        assert_eq!(temp_pid("adblock-lists.txt"), None);
        assert_eq!(temp_pid("adblock-lists.0.7.0.dat"), None);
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
        let first = fetch_all_lists(&agent, &[url.as_str()], None, None)
            .unwrap()
            .expect("first fetch downloads");
        let FetchRound::Complete(first_text, first_meta) = &first else {
            panic!("a single-fresh-pane round must be Complete: {first:?}");
        };
        assert_eq!(first_text, &valid_body);
        assert_eq!(
            first_meta.get(&url).unwrap().etag.as_deref(),
            Some("\"v1\"")
        );

        let second = fetch_all_lists(&agent, &[url.as_str()], Some(first_meta), None).unwrap();
        assert!(second.is_none(), "matching ETag should return 304");
        server.join().unwrap();
    }

    #[test]
    fn list_fetch_follows_same_domain_redirect() {
        // Audit M-1: an upstream move behind a redirect (301/307) must not
        // fail every refresh forever. The agent stays at max_redirects(0);
        // fetch_list follows the hop itself under allowed_list_redirect.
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
            for i in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                if i == 0 {
                    let resp = "HTTP/1.1 307 Temporary Redirect\r\nLocation: /moved.txt\r\nContent-Length: 0\r\n\r\n";
                    let _ = stream.write_all(resp.as_bytes());
                } else {
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{}",
                        body_clone.len(),
                        body_clone
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
            }
        });
        let url = format!("http://{addr}/list.txt");
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(5)))
            .max_redirects(0)
            .http_status_as_error(false)
            .build()
            .into();
        match fetch_list(&agent, &url, None).expect("same-domain redirect must be followed") {
            FetchOutcome::Updated { text, .. } => assert_eq!(text, valid_body),
            FetchOutcome::NotModified => panic!("redirect round must not read as 304"),
        }
        server.join().unwrap();
    }

    #[test]
    fn list_fetch_refuses_cross_domain_redirect() {
        // Audit M-1: the bounded redirect policy must not become a
        // downgrade/lookalike vector — a hop to a different registrable
        // domain is refused even though the body would be valid.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let resp = "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://127.0.0.2:1/evil.txt\r\nContent-Length: 0\r\n\r\n";
            let _ = stream.write_all(resp.as_bytes());
        });
        let url = format!("http://{addr}/list.txt");
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(5)))
            .max_redirects(0)
            .http_status_as_error(false)
            .build()
            .into();
        let err =
            fetch_list(&agent, &url, None).expect_err("cross-domain redirect must be refused");
        assert!(err.contains("refused"), "unexpected error: {err}");
        server.join().unwrap();
    }

    #[test]
    fn list_redirect_policy_allows_same_domain_rejects_downgrade_and_lookalike() {
        let from = Url::parse("https://easylist.to/easylist/easylist.txt").unwrap();
        for ok in [
            "https://easylist.to/easylist/easylist.txt", // same host, same path
            "https://easylist.to/easylist2/easylist.txt", // same host, new path
            "https://cdn.easylist.to/easylist.txt",      // subdomain, same domain
        ] {
            assert!(
                allowed_list_redirect(&from, &Url::parse(ok).unwrap()),
                "must allow {ok}"
            );
        }
        for refused in [
            "http://easylist.to/easylist/easylist.txt", // downgrade to plaintext
            "https://easylist-to.evil.test/easylist.txt", // lookalike host
            "https://fakelist.example/easylist.txt",    // third-party host
        ] {
            assert!(
                !allowed_list_redirect(&from, &Url::parse(refused).unwrap()),
                "must refuse {refused}"
            );
        }
    }

    #[test]
    fn failed_list_fetch_falls_back_to_cached_text() {
        // One pane fails (connection refused); the other succeeds. The fresh
        // pane must still land, with the cached text covering the failed one,
        // instead of the whole refresh being discarded.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let fresh_body = format!(
            "[Adblock Plus 2.0]\n{}",
            (0..1005)
                .map(|i| format!("||fresh{i}.example.test^"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let cached_text = format!(
            "[Adblock Plus 2.0]\n{}",
            (0..1005)
                .map(|i| format!("||cached{i}.example.test^"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let body_clone = fresh_body.clone();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{}",
                body_clone.len(),
                body_clone
            );
            let _ = stream.write_all(resp.as_bytes());
        });
        let good_url = format!("http://{addr}/list.txt");
        let dead_url = "http://127.0.0.1:1/dead.txt".to_owned();
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(5)))
            .max_redirects(0)
            .http_status_as_error(false)
            .build()
            .into();
        let result = fetch_all_lists(
            &agent,
            &[dead_url.as_str(), good_url.as_str()],
            None,
            Some(&cached_text),
        )
        .unwrap()
        .expect("partial success still returns fresh + cached text");
        assert!(
            matches!(result, FetchRound::Partial(_, _)),
            "a round with an error-cached pane must be Partial so refresh cannot stamp it fresh: {result:?}"
        );
        let FetchRound::Partial(text, _) = &result else {
            unreachable!("matched Partial above")
        };
        assert!(text.contains("fresh0.example.test"), "fresh pane kept");
        assert!(text.contains("||cached0.example.test^"), "cached pane kept");
        assert!(text.lines().count() > 1000);
        server.join().unwrap();
    }

    #[test]
    fn partial_success_without_cache_fails_so_retry_repolls() {
        // One pane succeeds, the other fails, and there is no cache to cover
        // the gap: the round must fail (so refresh retries) instead of
        // writing a single-list cache that suppresses the missing list for
        // the whole TTL.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let fresh_body = format!(
            "[Adblock Plus 2.0]\n{}",
            (0..1005)
                .map(|i| format!("||fresh{i}.example.test^"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let body_clone = fresh_body.clone();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{}",
                body_clone.len(),
                body_clone
            );
            let _ = stream.write_all(resp.as_bytes());
        });
        let good_url = format!("http://{addr}/list.txt");
        let dead_url = "http://127.0.0.1:1/dead.txt".to_owned();
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(5)))
            .max_redirects(0)
            .http_status_as_error(false)
            .build()
            .into();
        let result = fetch_all_lists(&agent, &[dead_url.as_str(), good_url.as_str()], None, None);
        let err =
            result.expect_err("no-cache partial success must fail so the delayed retry repolls");
        assert!(err.contains("incomplete"), "unexpected error: {err}");
        server.join().unwrap();
    }

    #[test]
    fn mixed_304_and_network_error_without_fresh_keeps_old_engine() {
        // One list answers 304 (its pane is reused from cache directly, no
        // unconditional refetch) while the other list is unreachable. Nothing
        // fresh landed, so the round must FAIL: refresh keeps the old
        // engine/cache untouched and the delayed retry repolls, rather than
        // rewriting the cache with its own contents or losing rules.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let cached_text = format!(
            "[Adblock Plus 2.0]\n{}",
            (0..1005)
                .map(|i| format!("||cached{i}.example.test^"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let server = std::thread::spawn(move || {
            // Exactly one request expected: the conditional fetch. A 304 pane
            // reuses its cached slice instead of refetching unconditionally.
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let resp = "HTTP/1.1 304 Not Modified\r\nContent-Length: 0\r\n\r\n";
            let _ = stream.write_all(resp.as_bytes());
        });
        let conditional_url = format!("http://{addr}/list.txt");
        let dead_url = "http://127.0.0.1:1/dead.txt".to_owned();
        let mut meta = RefreshMeta::new();
        meta.insert(
            conditional_url.clone(),
            ListMeta {
                etag: Some("\"v1\"".to_owned()),
                last_modified: None,
            },
        );
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(5)))
            .max_redirects(0)
            .http_status_as_error(false)
            .build()
            .into();
        let err = fetch_all_lists(
            &agent,
            &[conditional_url.as_str(), dead_url.as_str()],
            Some(&meta),
            Some(&cached_text),
        )
        .expect_err("no-fresh mixed 304/error round must fail so the old engine is kept");
        assert!(
            err.contains("no adblock list fetch succeeded"),
            "unexpected error: {err}"
        );
        server.join().unwrap();
    }

    #[test]
    fn mixed_304_reuses_cached_pane_while_fresh_pane_lands() {
        // One list answers 304: its cached pane is reused directly, with NO
        // unconditional refetch (the 304 server must see exactly one
        // request). The other list serves a fresh 200: that pane lands, the
        // cached 304 pane appears exactly once, and the 304 pane keeps its
        // previous validators in next_meta.
        let listener304 = Arc::new(TcpListener::bind("127.0.0.1:0").unwrap());
        let addr304 = listener304.local_addr().unwrap();
        let listener200 = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr200 = listener200.local_addr().unwrap();
        let server_listener304 = Arc::clone(&listener304);
        let server304 = std::thread::spawn(move || {
            // Exactly one request expected (the conditional fetch): answer
            // 304 and exit. Whether a refetch happened is probed on the main
            // thread after fetch_all_lists returns, when any refetch
            // connection is deterministically queued in the backlog.
            let Ok((mut stream, _)) = server_listener304.accept() else {
                return;
            };
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let _ = stream.write_all(b"HTTP/1.1 304 Not Modified\r\nContent-Length: 0\r\n\r\n");
        });
        let fresh_body = format!(
            "[Adblock Plus 2.0]\n{}",
            (0..1005)
                .map(|i| format!("||fresh{i}.example.test^"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let cached_text = format!(
            "[Adblock Plus 2.0]\n{}",
            (0..1005)
                .map(|i| format!("||cached{i}.example.test^"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let body_clone = fresh_body.clone();
        let server200 = std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener200.accept() else {
                return;
            };
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let resp = format!(
                "HTTP/1.1 200 OK\r\nETag: \"v2\"\r\nContent-Length: {}\r\n\r\n{}",
                body_clone.len(),
                body_clone
            );
            let _ = stream.write_all(resp.as_bytes());
        });
        let conditional_url = format!("http://{addr304}/list.txt");
        let fresh_url = format!("http://{addr200}/list.txt");
        let mut meta = RefreshMeta::new();
        meta.insert(
            conditional_url.clone(),
            ListMeta {
                etag: Some("\"v1\"".to_owned()),
                last_modified: None,
            },
        );
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(5)))
            .max_redirects(0)
            .http_status_as_error(false)
            .build()
            .into();
        let round = fetch_all_lists(
            &agent,
            &[conditional_url.as_str(), fresh_url.as_str()],
            Some(&meta),
            Some(&cached_text),
        )
        .expect("304 + fresh with a cache must succeed")
        .expect("combined text returned");
        assert!(
            matches!(round, FetchRound::Complete(_, _)),
            "a 304 + fresh round is fully verified and must be Complete: {round:?}"
        );
        let FetchRound::Complete(text, next_meta) = round else {
            unreachable!("matched Complete above")
        };
        assert!(text.contains("||fresh0.example.test^"), "fresh pane kept");
        assert!(
            text.contains("||cached0.example.test^"),
            "304 pane reused from cache"
        );
        assert_eq!(
            text.matches("||cached0.example.test^").count(),
            1,
            "cached pane included exactly once"
        );
        assert_eq!(
            next_meta
                .get(&conditional_url)
                .and_then(|m| m.etag.as_deref()),
            Some("\"v1\""),
            "304 pane keeps its previous validators"
        );
        assert_eq!(
            next_meta.get(&fresh_url).and_then(|m| m.etag.as_deref()),
            Some("\"v2\"")
        );
        server304.join().unwrap();
        server200.join().unwrap();
        // Any unconditional refetch connection would already be queued in
        // the backlog by now (fetch_all_lists has returned); a pending
        // connection proves the 304 pane was refetched instead of reused.
        listener304.set_nonblocking(true).unwrap();
        assert!(
            listener304.accept().is_err(),
            "304 pane must not be refetched unconditionally"
        );
    }

    #[test]
    fn uncovered_304_with_meta_and_mismatched_cache_is_rescued_by_refetch() {
        // Review D1 regression: production always passes `Some(meta)` when
        // cache text exists (conditional validators are what make a 304
        // possible at all), so the uncovered-304 rescue must key on pane
        // coverage — not meta presence. Setup: two lists; the conditional
        // list answers 304, the other serves fresh 200, and the cached
        // text splits into MORE panes than lists (stray header), so no
        // pane index can be trusted. The round must rescue the 304 pane
        // via an unconditional refetch (parallel phase) and land both
        // texts exactly once — pre-fix (meta-gated) it failed the round
        // as "incomplete".
        let listener304 = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr304 = listener304.local_addr().unwrap();
        let listener200 = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr200 = listener200.local_addr().unwrap();
        let rescued_body = format!(
            "[Adblock Plus 2.0]\n{}",
            (0..1005)
                .map(|i| format!("||rescued{i}.example.test^"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let fresh_body = format!(
            "[Adblock Plus 2.0]\n{}",
            (0..1005)
                .map(|i| format!("||fresh{i}.example.test^"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        // Two requests hit the conditional server: the conditional fetch
        // (If-None-Match present -> 304) and the unconditional rescue
        // refetch (no validator -> 200 with the rescued body).
        let rescued_clone = rescued_body.clone();
        let server304 = std::thread::spawn(move || {
            for _ in 0..2 {
                let Ok((mut stream, _)) = listener304.accept() else {
                    return;
                };
                let mut buf = [0u8; 8192];
                let _ = stream.read(&mut buf);
                let req = String::from_utf8_lossy(&buf);
                if req.to_ascii_lowercase().contains("if-none-match: \"v1\"") {
                    let _ =
                        stream.write_all(b"HTTP/1.1 304 Not Modified\r\nContent-Length: 0\r\n\r\n");
                } else {
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nETag: \"v1-rescued\"\r\nContent-Length: {}\r\n\r\n{}",
                        rescued_clone.len(),
                        rescued_clone
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
            }
        });
        let fresh_clone = fresh_body.clone();
        let server200 = std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener200.accept() else {
                return;
            };
            let mut buf = [0u8; 8192];
            let _ = stream.read(&mut buf);
            let resp = format!(
                "HTTP/1.1 200 OK\r\nETag: \"v2\"\r\nContent-Length: {}\r\n\r\n{}",
                fresh_clone.len(),
                fresh_clone
            );
            let _ = stream.write_all(resp.as_bytes());
        });
        // Three panes for two lists: index-slicing is untrustworthy, so
        // the 304 pane has no usable cached slice.
        let mismatched_cache = format!(
            "[Adblock Plus 2.0]\n{}\n[Adblock Plus stray]\n{}\n[Adblock Plus 2.0]\n{}",
            (0..1002)
                .map(|i| format!("||a{i}.example.test^"))
                .collect::<Vec<_>>()
                .join("\n"),
            (0..1002)
                .map(|i| format!("||b{i}.example.test^"))
                .collect::<Vec<_>>()
                .join("\n"),
            (0..1002)
                .map(|i| format!("||c{i}.example.test^"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        assert_eq!(split_cached_panes(&mismatched_cache).len(), 3);
        let conditional_url = format!("http://{addr304}/list.txt");
        let fresh_url = format!("http://{addr200}/list.txt");
        let mut meta = RefreshMeta::new();
        meta.insert(
            conditional_url.clone(),
            ListMeta {
                etag: Some("\"v1\"".to_owned()),
                last_modified: None,
            },
        );
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(5)))
            .max_redirects(0)
            .http_status_as_error(false)
            .build()
            .into();
        let round = fetch_all_lists(
            &agent,
            &[conditional_url.as_str(), fresh_url.as_str()],
            Some(&meta),
            Some(&mismatched_cache),
        )
        .expect("uncovered 304 with meta must be rescued by refetch")
        .expect("combined text returned");
        assert!(
            matches!(round, FetchRound::Complete(_, _)),
            "rescued 304 + fresh is fully verified and must be Complete: {round:?}"
        );
        let FetchRound::Complete(text, next_meta) = round else {
            unreachable!("matched Complete above")
        };
        assert!(
            text.contains("||rescued0.example.test^"),
            "rescued pane kept"
        );
        assert!(text.contains("||fresh0.example.test^"), "fresh pane kept");
        assert_eq!(
            text.matches("||rescued0.example.test^").count(),
            1,
            "rescued pane included exactly once"
        );
        assert_eq!(
            next_meta
                .get(&conditional_url)
                .and_then(|m| m.etag.as_deref()),
            Some("\"v1-rescued\""),
            "rescued pane stores its new validators"
        );
        server304.join().unwrap();
        server200.join().unwrap();
    }

    #[test]
    fn extract_host_scans_authority_without_parsing() {
        assert_eq!(
            extract_host("https://example.com/path?q=1"),
            Some("example.com")
        );
        // Userinfo authorities bail to the full parse (S1): the fast path must
        // never disagree with WHATWG parsing about where the host starts.
        assert_eq!(extract_host("http://user:pass@example.com:8080/p"), None);
        assert_eq!(extract_host("https://EXAMPLE.com./"), Some("EXAMPLE.com"));
        assert_eq!(
            extract_host("http://[2001:db8::1]:8080/x"),
            Some("2001:db8::1")
        );
        assert_eq!(extract_host("https:///nohost"), None);
        assert_eq!(extract_host("https://"), None);
        // Slice equivalence: the host must borrow from the input URI.
        let uri = "https://sub.example.co.uk:443/a?b#c";
        let host = extract_host(uri).unwrap();
        assert_eq!(host, "sub.example.co.uk");
        assert!(std::ptr::addr_eq(
            host.as_ptr(),
            uri.as_ptr().wrapping_add(uri.find(host).unwrap())
        ));
    }

    #[test]
    fn registered_domain_slice_matches_string_form() {
        for host in [
            "www.example.com",
            "example.com",
            "a.b.example.co.uk",
            "127.0.0.1",
            "localhost",
            "sub.deep.example.org.uk.",
            "x.com.br",
            "a.b.com.au",
            "example.com.cn",
            "other.com.cn",
            "x.github.io",
            "deep.y.github.io",
            "alone",
            "2001:db8::1",
        ] {
            assert_eq!(
                registered_domain_slice(host),
                registered_domain(host),
                "host {host}"
            );
        }
    }

    #[test]
    fn split_cached_panes_splits_on_list_headers() {
        let first = "[Adblock Plus 2.0]\n||a.example^\n";
        let second = "[Adblock Plus 2.0]\n||b.example^\n";
        let combined = format!("{first}{second}");
        assert_eq!(split_cached_panes(&combined), vec![first, second]);
        // A leading BOM is stripped from the first pane (validator tolerates both).
        let bom = format!("\u{feff}{combined}");
        assert_eq!(split_cached_panes(&bom).len(), 2);
        assert!(
            split_cached_panes(&bom)[0].starts_with("[Adblock Plus"),
            "BOM stripped from first pane: {:?}",
            split_cached_panes(&bom)[0]
        );
        assert_eq!(split_cached_panes(""), Vec::<&str>::new());
        assert_eq!(split_cached_panes("no headers"), vec!["no headers"]);
    }

    #[test]
    fn single_pane_cache_round_fails_instead_of_poisoning_the_cache() {
        // A legacy single-list cache cannot cover pane 2 by index. The
        // whole-cache fallback used to push the entire cached text as pane
        // 2's slice and write it back with a fresh TTL: the poisoned cache
        // then misaligned every later round (pane 2 reused pane 1's stale
        // text) and silently suppressed the missing list until a fetch
        // succeeded once. The round must fail instead, so nothing is
        // written and the retry repolls.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let fresh_body = "[Adblock Plus 2.0]\n||fresh.example.test^\n".to_owned();
        let legacy_cache = "[Adblock Plus 2.0]\n||legacy.example.test^\n".to_owned();
        let body_clone = fresh_body.clone();
        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{}",
                    body_clone.len(),
                    body_clone
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        let good_url = format!("http://{addr}/list.txt");
        let dead_url = "http://127.0.0.1:1/dead.txt".to_owned();
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(5)))
            .max_redirects(0)
            .http_status_as_error(false)
            .build()
            .into();
        // Round 1 against the legacy cache: pane 1 fresh, pane 2 dead and
        // uncovered -> the round fails (Err), so refresh() writes nothing.
        let round1 = fetch_all_lists(
            &agent,
            &[good_url.as_str(), dead_url.as_str()],
            None,
            Some(&legacy_cache),
        );
        assert!(
            round1.is_err(),
            "uncovered pane must fail the round, not fall back to the whole cache: {round1:?}"
        );
        // Round 2 re-runs the identical input: it proves the failure is
        // deterministic (no partial state creeps in on retry), not a
        // cache-file assertion — `fetch_all_lists` touches no file. The
        // no-write guarantee itself is refresh()'s unchanged `?`.
        let round2 = fetch_all_lists(
            &agent,
            &[good_url.as_str(), dead_url.as_str()],
            None,
            Some(&legacy_cache),
        );
        assert!(
            round2.is_err(),
            "round 2 must fail the same way: {round2:?}"
        );
        server.join().unwrap();
    }

    #[test]
    fn partial_failure_rounds_do_not_duplicate_cached_rules() {
        // Two consecutive refresh rounds where pane 2 is always dead and
        // pane 1 keeps returning fresh text: round 1's output fed back as
        // round 2's cache must not duplicate pane 2's rules or grow.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let fresh_body = format!(
            "[Adblock Plus 2.0]\n{}",
            (0..1005)
                .map(|i| format!("||fresh{i}.example.test^"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        // Two-pane cache (one pane per list, as written by a successful
        // round): pane 2's slice covers the dead list by index.
        let cached_pane = format!(
            "[Adblock Plus 2.0]\n{}\n[Adblock Plus 2.0]\n{}",
            // Pane 1's stale slice (replaced by fresh text this round).
            (0..1005)
                .map(|i| format!("||stale{i}.example.test^"))
                .collect::<Vec<_>>()
                .join("\n"),
            (0..1005)
                .map(|i| format!("||cached{i}.example.test^"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let body_clone = fresh_body.clone();
        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{}",
                    body_clone.len(),
                    body_clone
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        let good_url = format!("http://{addr}/list.txt");
        let dead_url = "http://127.0.0.1:1/dead.txt".to_owned();
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(5)))
            .max_redirects(0)
            .http_status_as_error(false)
            .build()
            .into();
        let round1 = fetch_all_lists(
            &agent,
            &[good_url.as_str(), dead_url.as_str()],
            None,
            Some(&cached_pane),
        )
        .unwrap()
        .expect("round 1 partial success");
        let FetchRound::Partial(round1_text, _) = &round1 else {
            panic!("round 1 has an error-cached pane and must be Partial: {round1:?}")
        };
        let round2 = fetch_all_lists(
            &agent,
            &[good_url.as_str(), dead_url.as_str()],
            None,
            Some(round1_text),
        )
        .unwrap()
        .expect("round 2 partial success");
        assert!(
            matches!(round2, FetchRound::Partial(_, _)),
            "round 2 has an error-cached pane and must be Partial: {round2:?}"
        );
        let FetchRound::Partial(round2_text, _) = &round2 else {
            unreachable!("matched Partial above")
        };
        assert_eq!(
            round2_text.matches("||cached").count(),
            1005,
            "cached pane rules appear exactly once after two rounds"
        );
        assert_eq!(
            round2_text.matches("||fresh").count(),
            1005,
            "fresh pane rules appear exactly once after two rounds"
        );
        assert!(valid_cache(round2_text));
        server.join().unwrap();
    }

    #[test]
    fn valid_cache_still_loads_through_bounded_read() {
        // Audit follow-up F6: `read_cached_text` now reads through
        // `read_capped`'s bounded `take(cap + 1)` instead of
        // metadata-then-`read_to_string`; the oversized-refusal half is
        // covered by `oversized_cache_is_ignored_without_reading_it_to_string`
        // below. This half pins that a valid cache still loads through
        // the bounded path (`[Adblock Plus` header + >1000 lines).
        let dir =
            std::env::temp_dir().join(format!("everglow-growcache-test-{}", std::process::id()));
        let cache = dir.join("adblock-lists.txt");
        std::fs::create_dir_all(&dir).unwrap();
        let mut valid = String::from("[Adblock Plus 2.0]\n");
        for i in 0..1001 {
            valid.push_str(&format!("||ads{i}.example.com^\n"));
        }
        std::fs::write(&cache, &valid).unwrap();
        assert!(read_cached_text(&cache).is_some());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn oversized_cache_is_ignored_without_reading_it_to_string() {
        let dir =
            std::env::temp_dir().join(format!("everglow-bigcache-test-{}", std::process::id()));
        let cache = dir.join("adblock-lists.txt");
        std::fs::create_dir_all(&dir).unwrap();
        // One byte past the combined cap: must be treated as missing.
        // Audit: sparse fixture via `set_len` — `read_capped` refuses on
        // metadata length before reading, so the identical refusal path is
        // exercised at ~zero IO instead of writing 16 MB of real bytes.
        {
            let file = std::fs::File::create(&cache).unwrap();
            file.set_len(MAX_COMBINED_CACHE_BYTES as u64 + 1).unwrap();
        }
        assert!(read_cached_text(&cache).is_none());
        let blocker = Blocker::new(&cache, false, true);
        wait_for_engine(&blocker);
        assert!(blocker.blocks("https://ad.doubleclick.net/ad.js", HOME, "script"));
        std::fs::remove_dir_all(dir).unwrap();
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
        // Backdate both files a full minute so `set_modified(now)` in
        // touch_cache is unambiguously newer than either on any filesystem
        // timestamp resolution, with the snapshot strictly newer than cache.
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
            .set_modified(past + Duration::from_secs(30))
            .unwrap();
        touch_cache(&cache);
        assert!(snapshot_is_current(&cache, &snapshot));
        assert!(cache_is_fresh(&cache, SystemTime::now()));
        // Divergent case: the cache is strictly newer than the snapshot
        // (snapshot write failed after the cache landed). A 304 touch must
        // NOT stamp the stale snapshot current, or it stays stale forever.
        std::fs::OpenOptions::new()
            .write(true)
            .open(&snapshot)
            .unwrap()
            .set_modified(past)
            .unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&cache)
            .unwrap()
            .set_modified(past + Duration::from_secs(3600))
            .unwrap();
        touch_cache(&cache);
        assert!(
            !snapshot_is_current(&cache, &snapshot),
            "divergent stale snapshot must not be touched current by a 304 round"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn oversized_snapshot_is_ignored_without_oom() {
        // A stray/corrupt multi-hundred-MB snapshot must degrade to the
        // bundled/cache engine instead of being read whole at startup.
        let dir =
            std::env::temp_dir().join(format!("everglow-bigsnap-test-{}", std::process::id()));
        let cache = dir.join("adblock-lists.txt");
        std::fs::create_dir_all(&dir).unwrap();
        let snapshot = snapshot_path(&cache);
        // One byte past the snapshot cap. Audit: sparse fixture via
        // `set_len` — `read_capped` refuses on metadata length before
        // reading, so the identical refusal path is exercised at ~zero IO
        // instead of writing 128 MB of real bytes (which flaked under disk
        // pressure: the write itself or the poll below expiring).
        {
            let file = std::fs::File::create(&snapshot).unwrap();
            file.set_len(MAX_SNAPSHOT_BYTES + 1).unwrap();
        }
        assert!(load_snapshot(&cache).is_none());
        let blocker = Blocker::new(&cache, false, true);
        wait_for_engine(&blocker);
        assert!(blocker.blocks("https://ad.doubleclick.net/ad.js", HOME, "script"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn corrupt_usable_snapshot_falls_back_to_bundled() {
        // Review D7: a corrupt-but-current snapshot (metadata-usable, so
        // the bundled install is skipped) that `load_snapshot` rejects,
        // with no cache text either, must still degrade to the bundled
        // engine instead of stranding the session on the empty starting
        // engine.
        let dir =
            std::env::temp_dir().join(format!("everglow-corruptsnap-test-{}", std::process::id()));
        let cache = dir.join("adblock-lists.txt");
        std::fs::create_dir_all(&dir).unwrap();
        let snapshot = snapshot_path(&cache);
        // Under the size cap but not a valid serialized engine.
        std::fs::write(&snapshot, b"definitely not a serialized adblock engine").unwrap();
        assert!(load_snapshot(&cache).is_none());
        let blocker = Blocker::new(&cache, false, true);
        wait_for_engine(&blocker);
        assert!(blocker.blocks("https://ad.doubleclick.net/ad.js", HOME, "script"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn oversized_json_state_falls_back_to_defaults() {
        // (kept adjacent to the snapshot test: same capped-read policy)
        // Stats/meta/settings JSON use the same capped read: an oversized
        // blob is treated as missing rather than parsed.
        let dir =
            std::env::temp_dir().join(format!("everglow-bigjson-test-{}", std::process::id()));
        let cache = dir.join("adblock-lists.txt");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            stats_path(&cache),
            vec![b'x'; MAX_JSON_STATE_BYTES as usize + 1],
        )
        .unwrap();
        assert_eq!(load_stats(&cache), LifetimeStats::default());
        std::fs::write(
            meta_path(&cache),
            vec![b'x'; MAX_JSON_STATE_BYTES as usize + 1],
        )
        .unwrap();
        assert!(load_meta(&cache).is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn refresh_single_flight_guard_rejects_concurrent_calls() {
        // PERF-2 single-flight: while a refresh is in flight the guard is
        // set and a second refresh() must be a no-op (no double download /
        // double parse). Exercised directly on the guard — the real
        // refresh() fetches live LIST_URLS and holds the guard through a
        // 60s retry sleep on failure, which would make this test
        // network-dependent and flaky offline.
        let blocker = Blocker::new(&PathBuf::from("missing-refresh-test-cache"), false, true);
        assert!(!blocker.refreshing.swap(true, Ordering::AcqRel));
        assert!(
            blocker.refreshing.swap(true, Ordering::AcqRel),
            "second concurrent refresh must see the guard set"
        );
        blocker.refreshing.store(false, Ordering::Release);
    }

    #[test]
    fn failed_cache_write_leaves_engine_untouched_and_cache_stale() {
        // Audit C1: refresh persisted BEFORE swapping the engine, so a
        // failed cache write must leave the in-memory engine, the
        // generation, and the on-disk cache mtime (freshness) untouched —
        // otherwise the retry round's 304 stamps the stale cache fresh
        // for 24 h while the session runs rules that were never saved.
        // The file-as-parent trick makes every write under `dir` fail.
        let dir = std::env::temp_dir().join(format!("everglow-c1-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cache = dir.join("adblock-lists.txt");
        // Audit D7: the 2-line fixture fails the production validity gate
        // (header + >1000 lines), so Blocker::new fell back to the bundled
        // engine and the old.example assert could never pass. Seed a valid
        // snapshot instead: Blocker::new loads it via the deferred snapshot
        // thread (poll below), and the snapshot mtime stays >= the cache
        // mtime through the backdate below.
        let old_rules = format!(
            "[Adblock Plus 2.0]\n||old.example^\n{}",
            "! filler\n".repeat(1_100)
        );
        write_cache(&cache, &old_rules).unwrap();
        write_bytes_atomic(
            &snapshot_path(&cache),
            &engine_from_lines(old_rules.lines()).serialize(),
        )
        .unwrap();
        let blocker = Blocker::new(&cache, false, true);
        // Audit M-2: the seeded snapshot now deserializes on the snapshot
        // thread (bundled engine first), so the old rules land
        // asynchronously — poll until the swap completes.
        let swapped = {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            loop {
                if blocker.blocks("https://cdn.old.example/ad.js", HOME, "script") {
                    break true;
                }
                if std::time::Instant::now() >= deadline {
                    break false;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        assert!(
            swapped,
            "seeded snapshot must load the old rules before apply_refresh runs"
        );
        let generation_before = blocker.snapshot_generation.load(Ordering::Acquire);
        // Backdate the cache past the TTL so freshness is observable.
        // (Audit D1: the assert must run AFTER the backdate — the
        // just-written cache is fresh.)
        let stale = SystemTime::now() - CACHE_TTL - Duration::from_secs(60);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&cache)
            .unwrap()
            .set_modified(stale)
            .unwrap();
        assert!(!cache_is_fresh(&cache, SystemTime::now()));
        // A file where the cache directory should be: writes fail.
        let blocker_file = dir.join("blocker-file");
        std::fs::write(&blocker_file, b"x").unwrap();
        let bad_cache = blocker_file.join("adblock-lists.txt");
        let updated = engine_from_lines("[Adblock Plus 2.0]\n||new.example^\n".lines());
        let result = apply_refresh(
            &blocker,
            &bad_cache,
            "rules",
            updated,
            &RefreshMeta::default(),
        );
        assert!(result.is_err(), "write to a file-as-parent path must fail");
        assert_eq!(
            blocker.snapshot_generation.load(Ordering::Acquire),
            generation_before,
            "failed persist must not bump the generation (engine untouched)"
        );
        assert!(!cache_is_fresh(&cache, SystemTime::now()));
        // The live engine must still enforce the OLD rules, not the
        // never-persisted new ones (audit D1: the freshness check above
        // targets the untouched good cache; this proves the swap was
        // actually rolled back).
        assert!(blocker.blocks("https://cdn.old.example/ad.js", HOME, "script"));
        assert!(!blocker.blocks("https://cdn.new.example/ad.js", HOME, "script"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn successful_apply_refresh_keeps_snapshot_current() {
        // Write order is snapshot-first (audit F3), so on NTFS the cache
        // write carries a strictly later mtime and `snapshot_is_current`
        // would reject the fresh snapshot on the next launch — forcing a
        // full ~136k-line re-parse before the background thread rewrites
        // it. apply_refresh stamps the snapshot to now after both writes
        // land; this pins that a successful persist leaves the snapshot
        // loadable by the fast path.
        let dir =
            std::env::temp_dir().join(format!("everglow-refresh-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cache = dir.join("adblock-lists.txt");
        let blocker = Blocker::new(&cache, false, true);
        let updated = engine_from_lines("[Adblock Plus 2.0]\n||new.example^\n".lines());
        let result = apply_refresh(
            &blocker,
            &cache,
            "brand new rules",
            updated,
            &RefreshMeta::default(),
        );
        assert!(result.is_ok(), "persist to a real directory must succeed");
        assert!(
            snapshot_is_current(&cache, &snapshot_path(&cache)),
            "snapshot must stay current after a successful refresh, or the next launch re-parses the full cache text"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn snapshot_failure_in_apply_refresh_persists_nothing() {
        // Audit F3/D1: `apply_refresh` writes the snapshot FIRST and
        // propagates its failure before touching cache text, validators,
        // or the engine — so the refresh loop's retry refetches with the
        // OLD validators instead of an all-304 round that would
        // `touch_cache` a stale snapshot fresh (locking in divergence).
        // A directory at the snapshot path makes the atomic rename fail.
        let dir =
            std::env::temp_dir().join(format!("everglow-snapfail-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cache = dir.join("adblock-lists.txt");
        let old_rules = format!("[Adblock Plus 2.0]\n{}", "! filler\n".repeat(1_100));
        write_cache(&cache, &old_rules).unwrap();
        write_bytes_atomic(
            &snapshot_path(&cache),
            &engine_from_lines(old_rules.lines()).serialize(),
        )
        .unwrap();
        save_meta(&cache, &RefreshMeta::default());
        let blocker = Blocker::new(&cache, false, true);
        let generation_before = blocker.snapshot_generation.load(Ordering::Acquire);
        // Force every snapshot write to fail: `write_bytes_atomic` renames
        // a unique `<snapshot>.tmp<pid>-<N>` temp over the snapshot, so a
        // read-only directory at the temp path makes the create fail —
        // while the snapshot itself stays a regular file whose mtime this
        // test controls (a directory's creation mtime cannot model the
        // stale-snapshot invariant). Unique suffixes mean the guard must
        // cover the counter's next values: plant directories for a
        // generous range (the failure path removes its temp on error, so
        // leftover guards are cleaned with the tree below).
        let snap_tmp = snapshot_path(&cache).with_extension("tmp");
        // Audit: plant only the next ~512 suffixes around the live temp
        // counter (`TEMP_COUNTER`, loaded directly — monotonically
        // increasing, no mirror lag) instead of 0..4096 directories. 512
        // covers parallel tests' atomic writes landing between this load
        // and `apply_refresh`'s temp allocation, with wide margin;
        // leftover guards are cleaned with the tree below. `let _ =`
        // tolerates suffixes already planted/used by a parallel test.
        // The pid component matches `write_bytes_atomic`'s temp naming.
        let counter_start = TEMP_COUNTER.load(std::sync::atomic::Ordering::Relaxed);
        for offset in 0..512u64 {
            let _ = std::fs::create_dir(snap_tmp.with_extension(format!(
                "tmp{}-{}",
                std::process::id(),
                counter_start + offset
            )));
        }
        // Backdate the cache past the TTL and the snapshot below it, so
        // both invariants are observable: `cache_is_fresh` false (TTL
        // expiry) and `snapshot_is_current` false (stale snapshot).
        let stale = SystemTime::now() - CACHE_TTL - Duration::from_secs(60);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&cache)
            .unwrap()
            .set_modified(stale)
            .unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(snapshot_path(&cache))
            .unwrap()
            .set_modified(stale - Duration::from_secs(60))
            .unwrap();
        assert!(!cache_is_fresh(&cache, SystemTime::now()));
        let updated = engine_from_lines("[Adblock Plus 2.0]\n||new.example^\n".lines());
        let result = apply_refresh(
            &blocker,
            &cache,
            "brand new rules",
            updated,
            &RefreshMeta::default(),
        );
        assert!(result.is_err(), "snapshot write failure must propagate");
        assert_eq!(
            blocker.snapshot_generation.load(Ordering::Acquire),
            generation_before,
            "failed snapshot persist must not bump the generation"
        );
        assert!(
            !cache_is_fresh(&cache, SystemTime::now()),
            "cache must stay stale so the retry loop refetches"
        );
        // Cache text, meta, and engine all still describe the OLD set —
        // nothing was partially persisted (and no expiry wrote a trap).
        assert_eq!(
            read_cached_text(&cache).as_deref(),
            Some(old_rules.as_str())
        );
        assert!(
            !snapshot_is_current(&cache, &snapshot_path(&cache)),
            "stale snapshot must stay non-current after a failed persist"
        );
        assert!(
            !blocker.blocks("https://cdn.new.example/ad.js", HOME, "script"),
            "new rules must not be live"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn lifetime_counts_persist_across_blockers() {
        let dir = std::env::temp_dir().join(format!("everglow-stats-test-{}", std::process::id()));
        let cache = dir.join("adblock-lists.txt");
        write_cache(&cache, "rules").unwrap();
        let first = Blocker::new(&cache, false, true);
        first.blocked.store(3, Ordering::Relaxed);
        first.popups.store(2, Ordering::Relaxed);
        first.save_stats();
        let second = Blocker::new(&cache, false, true);
        assert_eq!(second.lifetime_blocked(), 3);
        assert_eq!(second.lifetime_popups(), 2);
        second.blocked.fetch_add(1, Ordering::Relaxed);
        assert_eq!(second.lifetime_blocked(), 4);
        // Verification blockers never write stats.
        let verify_blocker = Blocker::new(&cache, true, true);
        verify_blocker.blocked.store(9, Ordering::Relaxed);
        verify_blocker.save_stats();
        assert_eq!(Blocker::new(&cache, false, true).lifetime_blocked(), 3);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
