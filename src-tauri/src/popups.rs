//! New windows are always denied. A real click on a link to another site is handed off by the page
//! script (ui/chrome.js) and opened here in the default browser. WebView2's IsUserInitiated cannot tell
//! a script popup inside a click's activation window from a click, so it is not used.
use crate::blocker::Blocker;
use std::{
    fs::OpenOptions,
    io::Write,
    path::PathBuf,
    sync::{
        atomic::Ordering,
        mpsc::{sync_channel, Receiver, SyncSender, TrySendError},
        Arc, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};
use url::Url;
use webview2_com::NewWindowRequestedEventHandler;
use windows::{
    core::{w, HSTRING, PCWSTR},
    Win32::{
        System::Com::{
            CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
        },
        UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL},
    },
};

fn web_url(uri: &str) -> Option<Url> {
    let url = Url::parse(uri).ok()?;
    matches!(url.scheme(), "http" | "https").then_some(url)
}

/// Any script on the trusted page can send the external-link message (see below), so the
/// native side rate-limits real handoffs: a misbehaving page cannot spam browser launches,
/// while deliberate clicks (human-paced) are unaffected.
const EXTERNAL_COOLDOWN: Duration = Duration::from_millis(750);
static LAST_EXTERNAL: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();

fn claim_external_slot(now: Instant) -> bool {
    claim_external_slot_at(LAST_EXTERNAL.get_or_init(|| Mutex::new(None)), now)
}

fn claim_external_slot_at(last: &Mutex<Option<Instant>>, now: Instant) -> bool {
    let mut last = last.lock().unwrap_or_else(|error| error.into_inner());
    if last.is_some_and(|t| now.duration_since(t) < EXTERNAL_COOLDOWN) {
        return false;
    }
    *last = Some(now);
    true
}

/// `ShellExecuteW` can block on a browser/DDE prompt. The handoff runs on
/// one long-lived worker thread fed by a bounded channel (capacity 1):
/// while the worker is busy on a hung prompt, further handoffs are dropped
/// instead of accumulating unbounded detached threads (the 750 ms cooldown
/// caps the rate, not the count). The sender is kept in a static so the
/// worker lives for the process; it has no way back to the UI thread, so a
/// hung worker fails safe (dropped handoffs) rather than stalling the app.
static EXTERNAL_WORKER: Mutex<Option<SyncSender<String>>> = Mutex::new(None);

fn external_worker() -> Option<SyncSender<String>> {
    // Audit S4: only cache the sender when the worker thread actually
    // spawned. Caching a dead channel made every later handoff fail
    // `try_send` forever, silently killing external links for the
    // session; an uncached failure retries on the next call instead.
    // Audit P2 follow-up: the slot is a `Mutex<Option<_>>` (not a
    // `OnceLock`) and the spawn runs under it, so two concurrent first
    // callers cannot each spawn a worker and leak one parked on `recv`
    // forever — the loser of the race simply reuses the winner's sender.
    let mut slot = EXTERNAL_WORKER
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if let Some(sender) = slot.as_ref() {
        return Some(sender.clone());
    }
    let (tx, rx) = sync_channel::<String>(1);
    match std::thread::Builder::new()
        .name("everglow-external-handoff".into())
        .spawn(move || external_worker_loop(rx))
    {
        Ok(_) => {
            *slot = Some(tx.clone());
            Some(tx)
        }
        Err(err) => {
            log_error!("Open external link: handoff worker spawn failed: {err}");
            None
        }
    }
}

fn external_worker_loop(rx: Receiver<String>) {
    while let Ok(uri) = rx.recv() {
        let file = HSTRING::from(uri.as_str());
        let launched = unsafe {
            let com_initialized =
                CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE).is_ok();
            let result = ShellExecuteW(
                None,
                w!("open"),
                &file,
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            );
            if com_initialized {
                CoUninitialize();
            }
            result
        };
        if launched.0 as isize <= 32 {
            log_error!(
                "Open external link: ShellExecute returned {}",
                launched.0 as isize
            );
        }
    }
}

/// Clear the cached sender when the worker has exited (the receiver is
/// gone) so the next handoff respawns it instead of failing every later
/// handoff for the session. A `Full` channel still means the worker is
/// alive and busy, so the slot stays.
fn clear_dead_external_worker() {
    let mut slot = EXTERNAL_WORKER
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    *slot = None;
}

/// Queue one handoff without block: `try_send` drops the URL when the
/// worker is busy instead of spawning a thread per blocked prompt.
fn queue_external(uri: String) -> bool {
    let Some(tx) = external_worker() else {
        return false;
    };
    match tx.try_send(uri) {
        Ok(()) => true,
        Err(TrySendError::Disconnected(_)) => {
            // The worker thread is gone (release uses `panic = "abort"`,
            // so in practice this is a debug-build unwind or a future
            // non-panicking exit). Without clearing the slot, every
            // later handoff would fail here forever, mislogged as
            // "busy" by the caller.
            clear_dead_external_worker();
            false
        }
        Err(TrySendError::Full(_)) => false,
    }
}

pub fn install(
    view: &tauri::webview::PlatformWebview,
    blocker: Arc<Blocker>,
) -> windows::core::Result<()> {
    unsafe {
        let core = view.controller().CoreWebView2()?;
        let mut token = 0;
        core.add_NewWindowRequested(
            &NewWindowRequestedEventHandler::create(Box::new(move |_, args| {
                if let Some(args) = args {
                    // Audit C2: denial is the only barrier keeping popups
                    // out of an unmanaged WebView2 window. A failed
                    // SetHandled lets the popup open while the counter
                    // claims it was stopped — log throttled instead of
                    // discarding the COM result, and only count denials
                    // that actually landed.
                    if let Err(err) = args.SetHandled(true) {
                        static DENIAL_FAILURES: OnceLock<std::sync::atomic::AtomicU64> =
                            OnceLock::new();
                        let count = DENIAL_FAILURES
                            .get_or_init(|| std::sync::atomic::AtomicU64::new(0))
                            .fetch_add(1, Ordering::Relaxed)
                            + 1;
                        if count == 1 || count.is_multiple_of(100) {
                            log_error!(
                                "Popup denial SetHandled failed (#{count}); popup may open unmanaged: {err}"
                            );
                        }
                    } else {
                        blocker.popups.fetch_add(1, Ordering::Relaxed);
                    }
                }
                Ok(())
            })),
            &mut token,
        )?;
    }
    Ok(())
}

/// Sent by the page script for each trusted link click. Any script on the trusted page can send this
/// message, as it can send the window-control messages; the click check lives in the page script, and
/// the native side enforces only the URL scheme and adblock rules. `source` is the trusted page.
///
/// adblock 0.12 has no popup request type ("popup" maps to Other), so
/// `$popup`-scoped rules are checked with the types the crate does know:
/// Document (the navigation itself) first, then the generic Other bucket the
/// old "popup" check landed in. Either match suppresses the handoff.
pub fn open_external(uri: &str, source: &str, blocker: &Blocker, verify: bool) {
    let Some(url) = web_url(uri) else { return };
    // Review F6: parse/inspect once instead of twice — each `blocks()` call
    // re-ran `should_inspect` (full parse for non-essential hosts) plus the
    // PSL classification. The preparsed `Url` is already in hand; classify
    // the source once and run the engine check for both request types
    // against the same parse. Semantics identical to two `blocks()` calls:
    // `blocks_inspected` carries the pause invariant itself, and an
    // unparseable source takes the same third-party path `blocks` used.
    let Some(inspected) = blocker.should_inspect(url.as_str()) else {
        // `web_url` already proved http/https, so a `None` here means the
        // blocker is paused or the host is essential — either way the
        // native check would not block. Fall through to the handoff below
        // exactly like the pre-F6 double-`blocks()` path did.
        return open_external_handoff(url, verify);
    };
    if blocker_handoff_blocked(blocker, url.as_str(), &inspected, source) {
        return;
    }
    open_external_handoff(url, verify);
}

/// Source classification + double engine check for the external-link
/// handoff (`open_external`), split out so the parse happens exactly once
/// per click (review F6). Mirrors `Blocker::blocks`'s inline classification
/// (house rule: keep the request-side domain cache on this path too).
fn blocker_handoff_blocked(blocker: &Blocker, uri: &str, url: &Url, source: &str) -> bool {
    let parsed_source = Url::parse(source).ok();
    let (source_host, third_party) = match &parsed_source {
        Some(src) => {
            let source_host_str = src.host_str().unwrap_or_default();
            let host = source_host_str.to_owned();
            let third_party = crate::with_request_domain(url, |request_domain| {
                crate::blocker::registered_domain_slice(source_host_str) != request_domain
            });
            (host, third_party)
        }
        None => (String::new(), true),
    };
    blocker.blocks_inspected(uri, url, &source_host, third_party, "document")
        || blocker.blocks_inspected(uri, url, &source_host, third_party, "other")
}

fn open_external_handoff(url: Url, verify: bool) {
    if !claim_external_slot(Instant::now()) {
        return;
    }
    if verify {
        // Verification records the handoff instead of launching a browser.
        // Audit: log a failed marker write like the sibling in
        // `desktop::open_log_folder` — a discarded result here surfaced
        // only as a misleading E2E assertion timeout with no log trace.
        if let Some(dir) = std::env::var_os("EVERGLOW_VERIFY_DATA_DIR") {
            if let Err(err) = OpenOptions::new()
                .create(true)
                .append(true)
                .open(PathBuf::from(dir).join("external-links.txt"))
                .and_then(|mut file| writeln!(file, "{url}"))
            {
                log_error!("Record external link (verify): {err}");
            }
        }
        return;
    }
    let uri = url.to_string();
    // ShellExecute can wait on a browser prompt, so the UI thread does not
    // run it; the single background worker absorbs the wait (see above).
    if !queue_external(uri) {
        log_error!("Open external link: handoff worker busy, dropped");
    }
}

#[cfg(test)]
mod tests {
    use super::{claim_external_slot_at, web_url};
    use std::{
        sync::Mutex,
        time::{Duration, Instant},
    };

    #[test]
    fn only_web_links_leave_the_app() {
        assert!(web_url("https://example.com/a?b=c").is_some());
        assert!(web_url("http://example.com/").is_some());
        for uri in [
            "file:///C:/Windows/win.ini",
            "javascript:alert(1)",
            "mailto:someone@example.com",
            "ms-settings:",
            "not a url",
        ] {
            assert!(web_url(uri).is_none(), "{uri}");
        }
    }

    #[test]
    fn external_handoffs_are_rate_limited() {
        let last = Mutex::new(None);
        let now = Instant::now();
        assert!(claim_external_slot_at(&last, now));
        assert!(!claim_external_slot_at(&last, now));
        assert!(!claim_external_slot_at(
            &last,
            now + Duration::from_millis(700)
        ));
        assert!(claim_external_slot_at(
            &last,
            now + Duration::from_millis(800)
        ));
    }

    #[test]
    fn queue_external_recovers_after_a_dead_cached_worker() {
        // Review D5: drive `queue_external` itself, not the clear helper.
        // A cached sender whose receiver is gone (worker exited) must
        // not fail every later handoff forever: the first call clears
        // the dead slot (and loses that one handoff — the accepted D4
        // design), the next call respawns a live worker and succeeds.
        use super::EXTERNAL_WORKER;
        use std::sync::mpsc::sync_channel;
        let (tx, rx) = sync_channel::<String>(1);
        drop(rx);
        {
            let mut slot = EXTERNAL_WORKER
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            *slot = Some(tx);
        }
        // The respawned worker runs ShellExecuteW on whatever queues, so
        // the payloads must be inert: an empty target is rejected
        // immediately instead of launching the developer's/CI's default
        // browser (review D7 — AGENTS.md's headless-only rule).
        assert!(
            !super::queue_external(String::new()),
            "the handoff onto the dead worker is lost (D4 design)"
        );
        assert!(
            super::queue_external(String::new()),
            "the next handoff respawns a live worker and queues"
        );
        // Drain the respawned worker's queue so the parked thread exits
        // cleanly after the test instead of holding the channel.
        super::clear_dead_external_worker();
    }
}
