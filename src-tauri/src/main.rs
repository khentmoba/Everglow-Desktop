#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#[macro_use]
mod diagnostics;
mod actions;
mod blocker;
mod chrome;
mod desktop;
mod downloads;
mod extension;
mod origins;
mod popups;
mod startup;
mod updater;
mod website_bridge;
use blocker::{allow_navigation, Blocker, HOME};
use std::sync::{atomic::Ordering, Arc, OnceLock};

/// Throttle for request-inspection failure logs: first failure and every
/// 10,000th thereafter. Pure so the policy is unit-testable (the COM
/// failure itself is not).
fn should_log_request_failure(count: u64) -> bool {
    count == 1 || count.is_multiple_of(10_000)
}

/// Set on the first request-inspection failure (fail-open). `sync_window`
/// carries it in every payload so a routine title sync (maximize toggle,
/// settings change, `set_title`) cannot silently clear the permanent
/// "ads may slip through" warning back to "protected" (audit M-1).
pub(crate) static INSPECTION_FAILED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Session bound on consecutive failed debounced layout-save retries
/// (review D5; merged with upstream's `layout_retry_delay` backoff on
/// rebase): the debouncer's operative give-up is the backoff policy's
/// 6-retry budget (`layout_retry_delay` returns `None`), and this cap
/// documents the outer bound — a permanently unwritable prefs file can
/// never spin I/O + error logging for the whole session. Close/exit
/// still save synchronously.
const LAYOUT_SAVE_RETRY_CAP: u32 = 8;

// 4-entry MRU cache for the per-request Referer classification (audit
// M-2, widened in L-4). The Referer is the page URL — identical for the
// dozens-to-hundreds of subresources on one page — but was re-parsed and
// re-resolved against the public-suffix list on every request, on the UI
// thread. The handler is UI-thread-only, so a `thread_local!` needs no
// synchronization.
thread_local! {
    static REFERER_CACHE: std::cell::RefCell<Vec<(String, String, String)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Run `f(source_host, source_domain)` for `referer`, parsing and doing the
/// PSL lookup only on a cache miss. Audit L-1: the callback borrows the
/// cached strings (the handler only compares/classifies, never retains), so
/// a cache hit allocates nothing instead of cloning both strings per request.
fn with_referer_classification<R>(referer: &str, f: impl FnOnce(&str, &str) -> R) -> Option<R> {
    REFERER_CACHE.with(|cache| {
        let mut entries = cache.borrow_mut();
        // Audit L-4: a 4-entry MRU instead of a single entry, so pages with
        // alternating referers (top frame vs. embedded player) stop
        // thrashing the PSL lookup; hits still borrow, still allocate
        // nothing, and are still UI-thread-only.
        // Lookup key: strip query/fragment so rotating query strings
        // still hit (see the push below). Allocation-free on the hit
        // path — the compare borrows the stored key.
        let lookup_key = &referer[..referer.find(['?', '#']).unwrap_or(referer.len())];
        if let Some(pos) = entries.iter().position(|(key, _, _)| key == lookup_key) {
            let entry = entries.remove(pos);
            let result = f(&entry.1, &entry.2);
            entries.push(entry);
            return Some(result);
        }
        // Cache miss: take the host via the allocation-free scan used for
        // request URIs (Referers are always absolute URLs); only the
        // malformed authorities `extract_host` bails on pay a full parse.
        let host = match blocker::extract_host(referer) {
            // Url::parse lowercases hosts; match it so the PSL/domain
            // compare stays case-insensitive on the fast path too.
            Some(host) => host.to_ascii_lowercase(),
            None => url::Url::parse(referer)
                .ok()?
                .host_str()
                .unwrap_or_default()
                .to_owned(),
        };
        let domain = blocker::registered_domain_slice(&host).to_owned();
        // Key on the query/fragment-stripped prefix (see `lookup_key`
        // above): classification only depends on (host, domain), so a
        // Referer with a rotating query string (signed player URLs,
        // cache-busters) otherwise misses on every subresource and
        // re-parses + re-resolves against the PSL on the UI thread, the
        // exact cost this cache exists to avoid.
        entries.push((lookup_key.to_owned(), host.clone(), domain.clone()));
        if entries.len() > 4 {
            entries.remove(0);
        }
        Some(f(&host, &domain))
    })
}

// 4-entry MRU cache for the request-host side of the same per-request
// classification (finding F2, widened in L-4): `should_inspect` already
// parsed the URL, but the PSL binary search for the request host still ran
// on every inspected request, while a page typically hits a handful of
// distinct hosts. The handler is UI-thread-only, so a `thread_local!`
// needs no synchronization; the MRU is capped at 4 entries, so there is
// no growth and no retained state across pages beyond the last few hosts.
thread_local! {
    static REQUEST_HOST_CACHE: std::cell::RefCell<Vec<(String, String)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Run `f(request_domain)` for `url`'s host, resolving the registrable
/// domain only on a cache miss. Callback form mirrors
/// `with_referer_classification` (borrows the cached string, no clones).
pub(crate) fn with_request_domain<R>(url: &url::Url, f: impl FnOnce(&str) -> R) -> R {
    let host = url.host_str().unwrap_or_default();
    REQUEST_HOST_CACHE.with(|cache| {
        let mut entries = cache.borrow_mut();
        // Audit L-4: 4-entry MRU (see above) — iframe-heavy pages cycle a
        // handful of hosts, and the single entry thrashed on every one.
        if let Some(pos) = entries.iter().position(|(key, _)| key == host) {
            let entry = entries.remove(pos);
            let result = f(&entry.1);
            entries.push(entry);
            return result;
        }
        let domain = blocker::registered_domain_slice(host).to_owned();
        entries.push((host.to_owned(), domain.clone()));
        if entries.len() > 4 {
            entries.remove(0);
        }
        f(&domain)
    })
}
use tauri::{
    menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem, Submenu},
    Manager, WebviewUrl, WebviewWindowBuilder,
};
use webview2_com::{
    take_pwstr, ContainsFullScreenElementChangedEventHandler, Microsoft::Web::WebView2::Win32::*,
    ProcessFailedEventHandler, WebResourceRequestedEventHandler,
};
use windows::{
    core::{w, Interface, BOOL, HSTRING, PWSTR},
    Win32::{
        Foundation::{CloseHandle, HWND, LPARAM, LRESULT, WPARAM},
        Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_TRANSITIONS_FORCEDISABLED},
        System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
        UI::{
            Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
            WindowsAndMessaging::{
                IsZoomed, SWP_ASYNCWINDOWPOS, SWP_FRAMECHANGED, SWP_NOMOVE, SWP_NOSIZE, WINDOWPOS,
                WM_NCCALCSIZE, WM_NCDESTROY, WM_WINDOWPOSCHANGING,
            },
        },
    },
};

/// Debounced-save retry policy (audit R-2): on a failed `save_layout`
/// the debouncer keeps the generation unsaved and re-arms after growing
/// quiet-period backoff, but only a bounded number of times — a
/// permanently broken settings file must not spin fsync attempts every
/// 500 ms for the whole session (close/exit still save synchronously).
/// Returns the next retry's sleep duration, or `None` once the attempt
/// budget for this generation is spent. Pure so the policy is
/// unit-testable without the inline debouncer task.
fn layout_retry_delay(failed_attempts_in_generation: u32) -> Option<std::time::Duration> {
    // 500 ms base doubling per failure, capped at 30 s, budget of 6
    // retries (500ms, 1s, 2s, 4s, 8s, 16s ≈ 31.5 s of coverage).
    // Review D5 (merged on rebase): the operative give-up defers to
    // the named session cap `LAYOUT_SAVE_RETRY_CAP` (8) — this policy
    // stops at 6, the cap const documents the outer bound, and the
    // test pins the relationship.
    let max_attempts = LAYOUT_SAVE_RETRY_CAP.min(6);
    if failed_attempts_in_generation >= max_attempts {
        return None;
    }
    let shift = failed_attempts_in_generation.min(5);
    let millis = 500u64.checked_shl(shift).unwrap_or(30_000).min(30_000);
    Some(std::time::Duration::from_millis(millis))
}

/// Sweep one stale `verification-profile-<pid>` tree (audit R-1 helper,
/// shared by the in-dir and sibling verify-* sweeps in setup): skip
/// symlinks/junctions (audit L-8 — `remove_dir_all` on a reparse point
/// deletes the target's contents), the current profile, anything whose
/// PID is live, and anything modified within the last hour.
fn sweep_stale_verification_profile(path: &std::path::Path, current_profile: &std::path::Path) {
    if std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return;
    }
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return;
    };
    let Some(pid_str) = name.strip_prefix("verification-profile-") else {
        return;
    };
    if path == current_profile {
        return;
    }
    let live_pid = pid_str.parse::<u32>().is_ok_and(process_is_alive);
    let recent = std::fs::metadata(path).is_ok_and(|meta| {
        meta.modified().is_ok_and(|modified| {
            modified
                .elapsed()
                .is_ok_and(|age| age < std::time::Duration::from_secs(3600))
        })
    });
    if !live_pid && !recent {
        let _ = std::fs::remove_dir_all(path);
    }
}

/// Whether `pid` names a running process (audit L-7). `OpenProcess` +
/// `GetExitCodeProcess == 259` (STILL_ACTIVE, kept inline so the crate
/// doesn't need the Threading feature's constant); any failure reads as
/// not-alive so the sweep still reclaims genuinely stale profiles.
/// `pub(crate)` so the atomic-write temp sweep in `blocker` shares the
/// same liveness probe instead of re-implementing it (review D3).
pub(crate) fn process_is_alive(pid: u32) -> bool {
    // SAFETY: pid comes from a directory name we just swept; the calls are
    // the standard liveness probe and the handle is closed on every path.
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return false;
        };
        let mut code = 0u32;
        let alive = GetExitCodeProcess(handle, &mut code).is_ok() && code == 259;
        let _ = CloseHandle(handle);
        alive
    }
}
/// Owned `DesktopState` for the fullscreen subclass. Stored here instead of
/// round-tripping an `Arc` through `SetWindowSubclass`'s ref data (audit
/// L-6): the subclass reads a plain reference, so nothing is `from_raw`'d and
/// there is no second owner to double-free if teardown edits change.
static SUBCLASS_STATE: OnceLock<Arc<desktop::DesktopState>> = OnceLock::new();

unsafe extern "system" fn fullscreen_subclass(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    let Some(state) = SUBCLASS_STATE.get() else {
        return DefSubclassProc(hwnd, msg, wparam, lparam);
    };
    if msg == WM_NCDESTROY {
        let _ = RemoveWindowSubclass(hwnd, Some(fullscreen_subclass), _id);
        state.notify_edge_watcher();
        return DefSubclassProc(hwnd, msg, wparam, lparam);
    }
    let state: &desktop::DesktopState = state;
    if msg == WM_WINDOWPOSCHANGING && state.fullscreen_transition.load(Ordering::Acquire) {
        // Win32 guarantees a valid WINDOWPOS* for this message today; the
        // null guard costs one branch and removes a UB footgun if the
        // message set ever changes (audit L-10).
        if lparam.0 == 0 {
            return DefSubclassProc(hwnd, msg, wparam, lparam);
        }
        let pos = &mut *(lparam.0 as *mut WINDOWPOS);
        let frame_only = (pos.flags & (SWP_NOMOVE | SWP_NOSIZE)) == (SWP_NOMOVE | SWP_NOSIZE);
        if frame_only && (state.fullscreen.load(Ordering::Acquire) || !IsZoomed(hwnd).as_bool()) {
            pos.flags &= !SWP_FRAMECHANGED;
        } else {
            pos.flags = (pos.flags & !SWP_ASYNCWINDOWPOS) | SWP_FRAMECHANGED;
        }
    } else if msg == WM_NCCALCSIZE
        && wparam != WPARAM(0)
        && state.fullscreen.load(Ordering::Acquire)
    {
        return LRESULT(0);
    }
    DefSubclassProc(hwnd, msg, wparam, lparam)
}

pub(crate) fn set_fullscreen(window: &tauri::WebviewWindow, fullscreen: bool) -> tauri::Result<()> {
    if window.is_fullscreen()? == fullscreen {
        return chrome::sync_window(window);
    }
    if fullscreen {
        desktop::save_layout(window);
    }
    let hwnd = window.hwnd()?;
    let state = window.state::<Arc<desktop::DesktopState>>();
    let previous = state.fullscreen.swap(fullscreen, Ordering::AcqRel);
    state.fullscreen_transition.store(true, Ordering::Release);
    unsafe {
        let disable = BOOL::from(true);
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_TRANSITIONS_FORCEDISABLED,
            &disable as *const _ as *const _,
            std::mem::size_of::<BOOL>() as u32,
        );
    }
    let result = window.set_fullscreen(fullscreen);
    // The native menu stays attached outside fullscreen (the frameless
    // title bar hides it visually); detach it only in fullscreen so it
    // cannot appear above the video, and restore it on exit.
    if result.is_ok() {
        // Audit L-2: a failed menu detach/restore otherwise fails silently
        // (menu above the video, or never restored); log it like every
        // other failure instead of `let _ =`.
        if fullscreen {
            if let Err(error) = window.hide_menu() {
                log_error!("Hide native menu on fullscreen: {error}");
            }
        } else if let Err(error) = window.show_menu() {
            log_error!("Restore native menu on fullscreen exit: {error}");
        }
    }
    if result.is_err() {
        // The subclass uses this flag to hide the window border; keep it in sync with the
        // actual window state when the native call fails.
        state.fullscreen.store(previous, Ordering::Release);
    }
    state.fullscreen_transition.store(false, Ordering::Release);
    state.notify_edge_watcher();
    unsafe {
        let disable = BOOL::from(false);
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_TRANSITIONS_FORCEDISABLED,
            &disable as *const _ as *const _,
            std::mem::size_of::<BOOL>() as u32,
        );
    }
    result?;
    if !fullscreen {
        // Review D4: route this swallowed eval through the throttled logger
        // like every other converted site (page usually gone, so low
        // impact, but it still left no trace).
        if let Err(error) =
            window.eval("if (document.fullscreenElement) document.exitFullscreen().catch(() => {})")
        {
            crate::diagnostics::log_eval_failure("exit-fullscreen eval", &error);
        }
        if state.preferences().always_on_top {
            if let Err(error) = window.set_always_on_top(true) {
                log_error!("Reapply always on top: {error}");
            }
        }
    }
    chrome::sync_window(window)
}

/// Map a WebView2 resource context onto the adblock crate's request-type
/// strings (see `cpt_match_type` in adblock-0.12: `"document"` →
/// Document, `"csp_report"` → Csp, `"media"` → Media, unknown → Other).
///
/// Audit M-1: `DOCUMENT` is the main-frame document context (there is no
/// Which window a second-instance launch should raise. `"main"` is
/// built hidden during setup, long before first ready, so it is only
/// the right target once it has been shown at least once (`ready` — the
/// startup state has recorded the handoff) or when no `"startup"`
/// window remains — `connect()` resets the phase to `"loading"` on
/// every (re)connect after the startup window was already closed at
/// first ready, so during a reconnect `"main"` is the only window,
/// ready or not. Before either exists there is nothing to raise. Pure
/// so the decision is unit-testable without windows.
fn second_instance_label(
    main_exists: bool,
    main_ready: bool,
    startup_exists: bool,
) -> Option<&'static str> {
    if main_exists && (main_ready || !startup_exists) {
        Some("main")
    } else if startup_exists {
        Some("startup")
    } else {
        None
    }
}

/// subdocument constant in WebView2), so it must be `"document"` — the old
/// `"subdocument"` mapping meant `$document`-scoped rules never fired on
/// real documents while `$subdocument` rules could fire on the top page.
/// Text tracks are media, CSP reports are `csp_report`; the remaining
/// contexts (event-source, manifest, signed-exchange, other) have no
/// adblock-crate type and stay `"other"` (crate limitation, not a mapping
/// gap). No WebView2 context maps to subdocument: embedded frames surface
/// as DOCUMENT too, so first-party iframes are classified as documents —
/// matching the native layer's real behavior for the blocker.
fn request_kind(context: COREWEBVIEW2_WEB_RESOURCE_CONTEXT) -> &'static str {
    match context {
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT => "document",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_SCRIPT => "script",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_STYLESHEET => "stylesheet",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_IMAGE => "image",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_MEDIA | COREWEBVIEW2_WEB_RESOURCE_CONTEXT_TEXT_TRACK => {
            "media"
        }
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_FONT => "font",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_XML_HTTP_REQUEST
        | COREWEBVIEW2_WEB_RESOURCE_CONTEXT_FETCH => "xmlhttprequest",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_WEBSOCKET => "websocket",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_PING => "ping",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_CSP_VIOLATION_REPORT => "csp_report",
        _ => "other",
    }
}

fn install_blocking(
    view: &tauri::webview::PlatformWebview,
    blocker: Arc<Blocker>,
    window: tauri::WebviewWindow,
    verify: bool,
) -> windows::core::Result<()> {
    // WebView2 interfaces are accessed only on Tauri's UI thread.
    unsafe {
        let core = view.controller().CoreWebView2()?;
        let environment = view.environment();
        // Include child frames, service workers and shared workers, not only the top page.
        // Only http(s) and ws(s) requests need inspection; skip data:,
        // blob:, and extension URIs in WebView2. Audit F2: the ws/wss
        // patterns matter — without them the WEBSOCKET arm of
        // `request_kind` was unreachable, `$websocket`-scoped rules
        // never applied, and tracker sockets bypassed native inspection
        // entirely (the uBOL layer alone decided). `Request::preparsed`
        // already supports ws/wss (forces `RequestType::Websocket`), so
        // admission is the only gate that needed widening.
        // Older runtimes predate `_22` (source-kind filters): degrade to the
        // base filter (document/subresources only) instead of failing startup.
        match core.cast::<ICoreWebView2_22>() {
            Ok(core_22) => {
                for pattern in [w!("http://*"), w!("https://*"), w!("ws://*"), w!("wss://*")] {
                    core_22.AddWebResourceRequestedFilterWithRequestSourceKinds(
                        pattern,
                        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
                        COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_ALL,
                    )?;
                }
            }
            Err(err) => {
                log_error!(
                    "ICoreWebView2_22 unavailable ({err}); falling back to base request filter"
                );
                for pattern in [w!("http://*"), w!("https://*"), w!("ws://*"), w!("wss://*")] {
                    core.AddWebResourceRequestedFilter(
                        pattern,
                        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
                    )?;
                }
            }
        }
        let mut token = 0;
        // Last navigated main-frame document (host + its registrable domain
        // precomputed once here), so subresources without a Referer
        // (no-referrer policies, stripped cross-origin referers) are
        // classified against the page that loaded them instead of the
        // Everglow origin, which wrongly marked embedded players' requests
        // first-party. The full URI is never stored: only the classification
        // inputs are needed on the per-request path.
        let document_source: Arc<std::sync::Mutex<Option<(String, String)>>> =
            Arc::new(std::sync::Mutex::new(None));
        let document_source_nav = Arc::clone(&document_source);
        // Audit F12: track the document source at NavigationCompleted
        // success, not NavigationStarting. Storing at Starting (even gated
        // on allow_navigation) let a canceled/failed navigation leave the
        // still-displayed page's subresources classified against the dead
        // host until the next navigation. The tradeoff: subresources fired
        // before completion classify against the previous document — the
        // same stale-source window `startup.rs` accepts. Only navigations
        // the policy actually allows may replace the classification source.
        // The completed URL comes from `Source` on the core (mirroring
        // `startup.rs`'s NavigationCompleted handler); the event args
        // expose only success/status, no Uri.
        let source_core = core.clone();
        core.add_NavigationCompleted(
            &webview2_com::NavigationCompletedEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else {
                    return Ok(());
                };
                let mut success = BOOL::default();
                match args.IsSuccess(&mut success) {
                    Err(err) => {
                        // Audit F4: a silent COM failure here froze document
                        // classification for the session ($first-party/
                        // $third-party rules misclassified on every request).
                        // Throttle-log like the request/process-failed paths
                        // so the failure is visible without log spam.
                        static NAVIGATION_FAILURES: std::sync::OnceLock<
                            std::sync::atomic::AtomicU64,
                        > = OnceLock::new();
                        let count = NAVIGATION_FAILURES
                            .get_or_init(|| std::sync::atomic::AtomicU64::new(0))
                            .fetch_add(1, Ordering::Relaxed)
                            + 1;
                        if should_log_request_failure(count) {
                            log_error!(
                                "NavigationCompleted IsSuccess failed (source unchanged, #{count}): {err}"
                            );
                        }
                        return Ok(());
                    }
                    Ok(()) if !success.as_bool() => return Ok(()),
                    Ok(()) => {}
                }
                let mut uri = PWSTR::null();
                if let Err(err) = source_core.Source(&mut uri) {
                    log_error!("NavigationCompleted source URI: {err}");
                    return Ok(());
                }
                let uri = take_pwstr(uri);
                if let Ok(url) = url::Url::parse(&uri) {
                    if matches!(url.scheme(), "http" | "https") && allow_navigation(&url, verify) {
                        let host = url.host_str().unwrap_or_default().to_owned();
                        let domain = blocker::registered_domain(&host);
                        let mut slot = document_source_nav
                            .lock()
                            .unwrap_or_else(|error| error.into_inner());
                        *slot = Some((host, domain));
                    }
                }
                Ok(())
            })),
            &mut token,
        )?;
        let request_blocker = Arc::clone(&blocker);
        let request_app = window.app_handle().clone();
        core.add_WebResourceRequested(
            &WebResourceRequestedEventHandler::create(Box::new(move |_, args| {
                let blocker = &request_blocker;
                if !blocker.enabled.load(Ordering::Relaxed) {
                    return Ok(());
                }
                let Some(args) = args else {
                    return Ok(());
                };
                // COM failures here previously propagated with `?`, letting the
                // request through uninspected with nothing in the log. Fail open
                // deliberately and log throttled: the first failure and every
                // 10,000th thereafter, with the running count — a broken
                // controller must not spam the log on every request, but a
                // single early transient must not silence diagnostics for
                // the rest of the session either.
                static REQUEST_FAILURES: std::sync::OnceLock<std::sync::atomic::AtomicU64> =
                    OnceLock::new();
                // Audit L-2: failing open silently for the whole session while
                // the title bar still says "protected" is worse than a warning.
                // Surface the first failure per session through the settings
                // status line; keep failing open afterwards.
                // Audit C7b/D2: borrow `request_app` (only read on failure
                // paths, synchronously) instead of cloning the handle per
                // request on the UI thread — no Arc bump on the hot path.
                let request_failed = |err: windows::core::Error| {
                    let counter = REQUEST_FAILURES
                        .get_or_init(|| std::sync::atomic::AtomicU64::new(0));
                    let count = counter.fetch_add(1, Ordering::Relaxed) + 1;
                    if should_log_request_failure(count) {
                        log_error!(
                            "WebResourceRequested inspection failed (failing open, failure #{count}): {err}"
                        );
                    }
                    if count == 1 {
                        // Audit M-1: latch the flag first so every later
                        // `sync_window` payload carries `inspectionFailed`
                        // and re-asserts the warning, even if this direct
                        // eval lands before the page listener exists.
                        INSPECTION_FAILED.store(true, Ordering::Release);
                        if let Some(window) = request_app.get_webview_window("main") {
                            if let Err(err) = window.eval(
                                "window.dispatchEvent(new CustomEvent('everglow-inspection-error', {detail:'Request inspection failed; ads may slip through. Please restart Everglow.'}))",
                            ) {
                                log_error!("Inspection-failure warning eval: {err}");
                            }
                        }
                    }
                };
                let request = match args.Request() {
                    Ok(request) => request,
                    Err(err) => {
                        request_failed(err);
                        return Ok(());
                    }
                };
                let mut uri = PWSTR::null();
                if let Err(err) = request.Uri(&mut uri) {
                    request_failed(err);
                    return Ok(());
                }
                let uri = take_pwstr(uri);
                let Some(url) = blocker.should_inspect(&uri) else {
                    return Ok(());
                };
                let mut referer = PWSTR::null();
                let headers = match request.Headers() {
                    Ok(headers) => headers,
                    Err(err) => {
                        request_failed(err);
                        return Ok(());
                    }
                };
                let referer_header = if headers.GetHeader(w!("Referer"), &mut referer).is_ok() {
                    Some(take_pwstr(referer))
                } else {
                    None
                };
                // Fall back to the tracked document, never HOME: assuming the
                // Everglow origin made third-party requests look first-party
                // to Everglow whenever the browser omitted the Referer.
                // Borrowed throughout: this runs per request on the UI thread,
                // so no String clones on either branch (the lock guard is held
                // only across the check, which is a pure read of the engine).
                let mut context = COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL;
                if let Err(err) = args.ResourceContext(&mut context) {
                    request_failed(err);
                    return Ok(());
                }
                let kind = request_kind(context);
                let inspect = |source_host: &str, source_domain: &str| {
                    // Request-side PSL lookup is cached (F2); the source side
                    // arrives precomputed from the Referer/document caches.
                    with_request_domain(&url, |request_domain| {
                        let third_party = source_domain != request_domain;
                        blocker.blocks_inspected(&uri, &url, source_host, third_party, kind)
                    })
                };
                // Audit L-1: `with_referer_classification` borrows the cached
                // (host, domain) straight into `inspect` — no clones on a hit.
                let blocked = match referer_header
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .and_then(|referer| with_referer_classification(referer, inspect))
                {
                    Some(blocked) => blocked,
                    None => {
                        let document = document_source
                            .lock()
                            .unwrap_or_else(|error| error.into_inner());
                        match document.as_ref() {
                            Some((page_host, page_domain)) => inspect(page_host, page_domain),
                            None => blocker.blocks_inspected(&uri, &url, "", true, kind),
                        }
                    }
                };
                if blocked {
                    let response = environment.CreateWebResourceResponse(
                        None,
                        204,
                        w!("Blocked by Everglow Desktop"),
                        w!("Access-Control-Allow-Origin: *\r\n"),
                    );
                    let response = match response {
                        Ok(response) => response,
                        Err(err) => {
                            request_failed(err);
                            return Ok(());
                        }
                    };
                    if let Err(err) = args.SetResponse(&response) {
                        request_failed(err);
                    }
                }
                Ok(())
            })),
            &mut token,
        )?;
        // A dead browser/renderer process leaves a frozen, unclickable window
        // with no log entry; route process failures through the startup
        // recovery UI instead. Browser-process death needs a full restart —
        // the controller is gone, so reconnecting cannot work.
        let crash_app = window.app_handle().clone();
        let crash_blocker = Arc::clone(&blocker);
        core.add_ProcessFailed(
            &ProcessFailedEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else {
                    return Ok(());
                };
                // A crash-looping GPU/renderer must not spam the log or
                // fsync on every event: throttle like the request path
                // (first + every 10,000th) and only persist changed stats.
                static PROCESS_FAILURES: std::sync::OnceLock<std::sync::atomic::AtomicU64> =
                    OnceLock::new();
                let counter = PROCESS_FAILURES.get_or_init(|| std::sync::atomic::AtomicU64::new(0));
                let failures = counter.fetch_add(1, Ordering::Relaxed) + 1;
                let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND_UNKNOWN_PROCESS_EXITED;
                if let Err(err) = args.ProcessFailedKind(&mut kind) {
                    if should_log_request_failure(failures) {
                        log_error!("WebView2 process failure kind: {err}");
                    }
                } else if should_log_request_failure(failures) {
                    log_error!("WebView2 process failed: kind {}", kind.0);
                }
                crash_blocker.save_stats_if_changed();
                if kind == COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED {
                    // A deterministic browser death (broken GPU driver, corrupt
                    // profile) survives the restart every time because
                    // `restart()` reuses argv and profile. Count deaths in a
                    // persisted window and stop after 3 within 5 minutes,
                    // telling the user to reinstall (which clears the profile)
                    // instead of looping invisibly forever.
                    if startup::note_browser_crash(&crash_app) {
                        fatal_startup(
                            "Everglow keeps crashing on startup. Please uninstall Everglow and tick “Delete the application data”, then reinstall — reinstalling alone keeps the saved browser profile.",
                        );
                    }
                    crash_app.restart();
                } else {
                    startup::fail(&crash_app, "Everglow stopped responding. Please retry.");
                }
                Ok(())
            })),
            &mut token,
        )?;
        let fullscreen_window = window.clone();
        // Audit follow-up F5: a transient COM failure reading the fullscreen
        // state must not propagate an error HRESULT out of the handler
        // (leaving fullscreen state silently desynced with no log trace).
        // Log throttled like every sibling handler and drop the event.
        static FULLSCREEN_FAILURES: std::sync::OnceLock<std::sync::atomic::AtomicU64> =
            OnceLock::new();
        let fullscreen_failures =
            FULLSCREEN_FAILURES.get_or_init(|| std::sync::atomic::AtomicU64::new(0));
        core.add_ContainsFullScreenElementChanged(
            &ContainsFullScreenElementChangedEventHandler::create(Box::new(move |sender, _| {
                if let Some(sender) = sender {
                    let mut fullscreen = BOOL::default();
                    if let Err(err) = sender.ContainsFullScreenElement(&mut fullscreen) {
                        let failures = fullscreen_failures.fetch_add(1, Ordering::Relaxed) + 1;
                        if should_log_request_failure(failures) {
                            log_error!("Fullscreen state read: {err}");
                        }
                        return Ok(());
                    }
                    if let Err(err) = set_fullscreen(&fullscreen_window, fullscreen.as_bool()) {
                        log_error!("Fullscreen: {err}");
                    }
                }
                Ok(())
            })),
            &mut token,
        )?;
    }
    Ok(())
}

/// Fatal pre-window startup failure: show a dialog and exit. Returning
/// `Ok(())` from setup with no window would leave a windowless process
/// running forever (no console in release, single-instance blocks relaunch,
/// nothing triggers exit when `windows: []`). The log line may itself fail
/// (e.g. the data folder could not be created), so the dialog is the trace.
pub(crate) fn fatal_startup(detail: &str) -> ! {
    // Non-panicking stderr echo (audit follow-up F4): a broken-pipe stderr
    // must not unwind before the file record + dialog below.
    {
        use std::io::Write as _;
        let _ = writeln!(
            std::io::stderr(),
            "Everglow Desktop could not start: {detail}"
        );
    }
    diagnostics::record(&format!("Fatal startup: {detail}"));
    // Audit S2: MessageBoxW pumps its own modal message loop. Callers
    // include WebView2 COM callbacks (browser-process death), where a
    // modal pump re-enters dispatch while the handler frame is live.
    // Show the dialog on a dedicated thread and only exit once it is
    // dismissed; spawn failure falls back to exiting immediately.
    let text = format!(
        "Everglow Desktop could not start.\n\n{detail}\n\nPlease reinstall Everglow Desktop."
    );
    let spawned = std::thread::Builder::new()
        .name("everglow-fatal-dialog".into())
        .spawn(move || {
            use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
            let text = HSTRING::from(text);
            unsafe {
                let _ = MessageBoxW(
                    None,
                    &text,
                    &HSTRING::from("Everglow Desktop"),
                    MB_OK | MB_ICONERROR,
                );
            }
        });
    if let Ok(handle) = spawned {
        let _ = handle.join();
    }
    std::process::exit(1);
}

/// The native Everglow menu and the shared controls handle for the in-page title bar.
/// Zoom and adblock items carry no native accelerators: the page script owns
/// Ctrl/+/-/0 and Ctrl+Shift+B keys while the webview is focused, which is
/// always. (A native accelerator plus the in-page handler would both fire
/// on one physical press and double-toggle adblock.)
fn everglow_menu(
    app: &tauri::AppHandle,
    blocker: &Arc<Blocker>,
) -> tauri::Result<(Menu<tauri::Wry>, actions::Controls)> {
    // Audit B-1: seed the checkmark from the persisted preference (the
    // blocker atomic is seeded from the same value in setup), not a
    // hardcoded checked=true.
    let adblock_enabled = blocker.enabled.load(Ordering::Relaxed);
    let adblock = CheckMenuItem::with_id(
        app,
        "adblock",
        "Block ads and trackers",
        true,
        adblock_enabled,
        None::<&str>,
    )?;
    let controls = actions::Controls {
        blocker: Arc::clone(blocker),
        adblock: adblock.clone(),
    };
    let home = MenuItem::with_id(app, "home", "Home", true, Some("Alt+Home"))?;
    let reload = MenuItem::with_id(app, "reload", "Refresh Everglow", true, Some("Ctrl+R"))?;
    let fullscreen = MenuItem::with_id(app, "fullscreen", "Fullscreen", true, Some("F11"))?;
    let zoom_in = MenuItem::with_id(app, "zoom_in", "Zoom In", true, None::<&str>)?;
    let zoom_out = MenuItem::with_id(app, "zoom_out", "Zoom Out", true, None::<&str>)?;
    let zoom_reset = MenuItem::with_id(app, "zoom_reset", "Actual Size", true, None::<&str>)?;
    let status = MenuItem::with_id(app, "status", "Protection status", true, None::<&str>)?;
    let check_updates = MenuItem::with_id(
        app,
        "check_updates",
        "Check for Updates…",
        true,
        None::<&str>,
    )?;
    let settings = MenuItem::with_id(app, "settings", "Desktop settings…", true, None::<&str>)?;
    let separator = PredefinedMenuItem::separator(app)?;
    let separator2 = PredefinedMenuItem::separator(app)?;
    let quit = PredefinedMenuItem::quit(app, Some("Close Everglow"))?;
    let submenu = Submenu::with_items(
        app,
        "Everglow",
        true,
        &[
            &home,
            &reload,
            &fullscreen,
            &zoom_in,
            &zoom_out,
            &zoom_reset,
            &separator,
            &adblock,
            &status,
            &check_updates,
            &settings,
            &separator2,
            &quit,
        ],
    )?;
    let menu = Menu::with_items(app, &[&submenu])?;
    Ok((menu, controls))
}

fn main() {
    // Audit F2: record panics to the diagnostic log before anything else.
    // In release there is no console, so without this a panic (especially
    // across a COM FFI boundary or in a detached thread) vanishes silently.
    diagnostics::install_panic_hook();
    // Verification uses fake local pages and a separate profile; normal runs expose no debug port.
    // Audit F3: verify mode opens a loopback remote-debugging port plus a
    // loopback navigation allowance. Gate it out of release binaries
    // entirely — CI builds debug for the E2E suite, so nothing there
    // changes, while a shipped exe can no longer be launched into debug
    // mode by argv alone.
    // Audit L-3: even in debug builds, the argv flag alone binds a
    // localhost CDP port and remaps a host, reachable by any same-user
    // local process. Require the existing EVERGLOW_VERIFY_DATA_DIR
    // convention as a second, env-only gate so a chance `--verify`
    // argument (or a shortcut carrying one) cannot expose the debugging
    // port on its own. Test launches already set the env var (see
    // scripts/test-desktop.mjs and scripts/verify-live.mjs).
    #[cfg(debug_assertions)]
    let verify_live = std::env::args().any(|arg| arg == "--verify-live")
        && std::env::var_os("EVERGLOW_VERIFY_DATA_DIR").is_some();
    #[cfg(not(debug_assertions))]
    let verify_live = false;
    #[cfg(debug_assertions)]
    let verify = verify_live
        || (std::env::args().any(|arg| arg == "--verify")
            && std::env::var_os("EVERGLOW_VERIFY_DATA_DIR").is_some());
    #[cfg(not(debug_assertions))]
    let verify = false;
    let mut context = tauri::generate_context!();
    if verify {
        use std::hash::{Hash, Hasher};
        let mut hash = std::collections::hash_map::DefaultHasher::new();
        std::env::var("EVERGLOW_VERIFY_DATA_DIR")
            .unwrap_or_else(|_| std::process::id().to_string())
            .hash(&mut hash);
        context.config_mut().identifier =
            format!("com.everglow.desktop.verify-{:x}", hash.finish());
    }
    let layout_generation = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let run_layout_generation = Arc::clone(&layout_generation);
    let builder = tauri::Builder::default()
    .plugin(tauri_plugin_single_instance::init(|app, _, _| {
        let label = second_instance_label(
            app.get_webview_window("main").is_some(),
            app.try_state::<startup::StartupState>()
                .is_some_and(|state| state.is_ready()),
            app.get_webview_window("startup").is_some(),
        );
        if let Some(window) = label.and_then(|label| app.get_webview_window(label)) {
            // Audit L-2: a second launch that silently fails to raise the
            // window looks like a hang; log each failed step.
            if let Err(error) = window.unminimize() {
                log_error!("Second-instance unminimize: {error}");
            }
            if let Err(error) = window.show() {
                log_error!("Second-instance show: {error}");
            }
            if let Err(error) = window.set_focus() {
                log_error!("Second-instance focus: {error}");
            }
        }
    }))
    .plugin(tauri_plugin_updater::Builder::new().build())
    .manage(updater::UpdateState::default())
    .setup(move |app| {
        let data = match app.path().app_local_data_dir() {
            Ok(data) => data,
            Err(err) => fatal_startup(&format!("Could not locate the app data folder: {err}")),
        };
        // Init logging before creating the folder so later failures are
        // recorded; a failure of create_dir_all itself still cannot write
        // the log (the parent dir is the thing that failed), so that branch
        // exits via dialog instead of returning with no window.
        diagnostics::init(data.join("desktop.log"));
        if let Err(err) = std::fs::create_dir_all(&data) {
            fatal_startup(&format!("Could not create the app data folder {data:?}: {err}"));
        }
        diagnostics::record(&format!(
            "started Everglow Desktop {} (verify={verify})",
            env!("CARGO_PKG_VERSION")
        ));
        let settings_dir = if verify { std::env::var_os("EVERGLOW_VERIFY_DATA_DIR").map(std::path::PathBuf::from).unwrap_or_else(|| data.clone()) } else { data.clone() };
        if let Err(err) = std::fs::create_dir_all(&settings_dir) {
            log_error!("Create settings folder {settings_dir:?}: {err}");
            fatal_startup(&format!("Could not create the settings folder: {err}"));
        }
        let desktop_state = Arc::new(desktop::DesktopState::load(settings_dir.join("desktop-settings.json")));
        app.manage(Arc::clone(&desktop_state));
        let target = if verify && !verify_live { format!("http://127.0.0.1:{}/", blocker::verification_port()) } else { HOME.to_owned() };
        let profile = data.join(if verify { format!("verification-profile-{}", std::process::id()) } else { "profile".to_owned() });
        if verify {
            // Verification profiles are per-PID and were never cleaned up:
            // every --verify launch (3x per test run, plus restart retries)
            // left a full profile dir behind forever. Sweep stale siblings
            // before use — but audit L-7: two concurrent verifies with
            // different data dirs have different PIDs (so single-instance
            // doesn't exclude each other); deleting a profile whose PID
            // parses to a live process corrupts the other run. Skip recent
            // dirs (<1h) and live-PID dirs.
            //
            // Audit R-1: the harness passes a fresh temp dir per run, which
            // hashes to a *new* `com.everglow.desktop.verify-<hash>`
            // identifier dir each run — so the in-dir sweep above never
            // sees the sibling verify-* trees (each holding its own stale
            // verification-profile-<pid>) and dev machines filled with
            // orphaned trees without bound. Extend the sweep across the
            // sibling verify-* dirs under `data.parent()`, skipping the
            // current dir and any tree still containing a live/recent
            // profile (same guards as the in-dir sweep).
            if let Ok(entries) = std::fs::read_dir(&data) {
                for entry in entries.flatten() {
                    sweep_stale_verification_profile(&entry.path(), &profile);
                }
            }
            if let Some(parent) = data.parent() {
                let current = data.canonicalize().ok();
                if let Ok(entries) = std::fs::read_dir(parent) {
                    for entry in entries.flatten() {
                        // Audit L-8 guard applies at this level too: never
                        // recurse through a planted junction sibling.
                        if entry.file_type().is_ok_and(|ft| ft.is_symlink()) {
                            continue;
                        }
                        let sibling = entry.path();
                        let Some(name) = sibling.file_name().and_then(|n| n.to_str()) else {
                            continue;
                        };
                        if !name.starts_with("com.everglow.desktop.verify-") {
                            continue;
                        }
                        if sibling == data
                            || (current.is_some()
                                && sibling.canonicalize().ok().as_ref() == current.as_ref())
                        {
                            continue;
                        }
                        if let Ok(children) = std::fs::read_dir(&sibling) {
                            for child in children.flatten() {
                                sweep_stale_verification_profile(&child.path(), &profile);
                            }
                        }
                    }
                }
            }
        }
        app.manage(startup::StartupState::new(target, profile.clone(), verify, data.clone()));
        if let Err(err) = startup::create(app.handle(), &profile, verify) {
            log_error!("Create startup window: {err}");
            // The fail screen needs the startup window itself, which is what
            // just failed to build; if none materialized, exit via dialog.
            startup::fail(app.handle(), "Could not create the startup window. Update Microsoft Edge WebView2 Runtime, then retry.");
            if app.get_webview_window("startup").is_none()
                && app.get_webview_window("main").is_none()
            {
                fatal_startup(&format!("Could not create the startup window: {err}"));
            }
            return Ok(());
        }
        let cache = data.join("adblock-lists.txt");
        // Audit B-1: seed every adblock layer from the persisted
        // preference so a relaunch while paused starts paused — the
        // native blocker atomic, the extension intent/confirmed
        // atomics (install `Enable` reads DESIRED_ENABLED), the menu
        // checkmark (seeded in `everglow_menu` from the blocker), and
        // the initial window title below.
        let adblock_enabled = desktop_state.preferences().adblock_enabled;
        extension::seed_enabled(adblock_enabled);
        let blocker = Blocker::new(&cache, verify, adblock_enabled);
        app.manage(Arc::clone(&blocker));
        let (menu, controls) = match everglow_menu(app.handle(), &blocker) {
            Ok(parts) => parts,
            Err(err) => {
                log_error!("Create Everglow menu: {err}");
                startup::fail(app.handle(), "Could not prepare the desktop controls. Please retry.");
                return Ok(());
            }
        };
        let extension_path = if cfg!(debug_assertions) {
            // Audit L-6: CARGO_MANIFEST_DIR is baked to the build machine, so
            // a debug exe tested on another machine/checkout (DESKTOP_EXE)
            // failed extension load. Prefer the exe-relative sibling
            // (target/debug/vendor/ubol, or a copied repo layout) when it
            // exists; fall back to the baked manifest path for the normal
            // in-repo debug build.
            let manifest_path =
                std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../vendor/ubol");
            let exe_relative = std::env::current_exe()
                .ok()
                .and_then(|exe| exe.parent().map(|dir| dir.join("vendor/ubol")));
            match exe_relative {
                Some(candidate) if candidate.is_dir() => candidate,
                _ => manifest_path,
            }
        } else {
            match app.path().resource_dir() {
                Ok(dir) => dir.join("ubol"),
                Err(err) => {
                    log_error!("Locate bundled extension folder: {err}");
                    startup::fail(app.handle(), "Could not load protection. Please reinstall Everglow Desktop.");
                    return Ok(());
                }
            }
        };
        let mut builder = WebviewWindowBuilder::new(app, "main", WebviewUrl::External("about:blank".parse()?))
            // Audit B-1: a relaunch while paused must not claim "protected".
            .title(if adblock_enabled {
                "Everglow Desktop — protected"
            } else {
                "Everglow Desktop — adblock paused"
            })
            .inner_size(1280.0, 850.0).min_inner_size(420.0, 600.0)
            .background_color(tauri::webview::Color(16, 16, 17, 255))
            .menu(menu).decorations(false).visible(false).browser_extensions_enabled(true)
            .initialization_script(website_bridge::script())
            .initialization_script(chrome::script(verify))
            // No `on_page_load` sync for the main window: the initialization
            // script always mounts and requests state (`everglow-window:state`),
            // so a page-load eval usually fires before any listener exists and
            // the mount request repeats it anyway.
            .data_directory(profile)
            .on_navigation(move |url| allow_navigation(url, verify));
        if let Some(args) =
            blocker::browser_args(verify, desktop_state.preferences().hardware_acceleration)
        {
            builder = builder.additional_browser_args(&args);
        }
        let window = match builder.build() {
            Ok(window) => window,
            Err(error) => {
                log_error!("Create Everglow window: {error}");
                startup::fail(app.handle(), "Could not create the Everglow window. Update Microsoft Edge WebView2 Runtime, then retry.");
                return Ok(());
            }
        };
        match window.hwnd() {
            Ok(hwnd) => {
                if SUBCLASS_STATE.set(Arc::clone(&desktop_state)).is_err() {
                    // Already installed for this process (a second main
                    // window): keep the first registration; the subclass
                    // reads the shared static.
                    log_error!("Fullscreen subclass state already registered");
                }
                unsafe {
                    if !SetWindowSubclass(hwnd, Some(fullscreen_subclass), 1, 0).as_bool() {
                        log_error!("Install fullscreen window subclass failed (borderless-fullscreen fix inactive)");
                    }
                }
            }
            Err(err) => {
                log_error!("Window handle unavailable for fullscreen subclass: {err}");
            }
        }
        // The native menu stays attached (hidden only during fullscreen via
        // set_fullscreen). Detaching it here permanently would strand the
        // menu_command path — the E2E toggle helper proves it must remain
        // reachable through GetMenu.
        chrome::watch_top_edge(&window);
        let resized_window = window.clone();
        // Layout persists on close, but a crash or kill would lose the last move/resize.
        // Debounce saves while dragging; GetWindowPlacement is safe off the UI thread
        // (the updater already saves layout from a blocking thread).
        let move_generation = Arc::clone(&layout_generation);
        // One long-lived debouncer instead of a sleeping task per move/resize
        // event: each event bumps the generation and notifies; the task saves
        // only after 500ms of quiet with the generation unchanged. Close sets
        // `layout_closed` (and bumps the generation) so a pending save can
        // never overwrite the layout saved during teardown.
        let layout_wake = Arc::new(tokio::sync::Notify::new());
        let layout_closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        {
            let debouncer_window = resized_window.clone();
            let debouncer_generation = Arc::clone(&layout_generation);
            let debouncer_wake = Arc::clone(&layout_wake);
            let debouncer_closed = Arc::clone(&layout_closed);
            tauri::async_runtime::spawn(async move {
                let mut last_saved = 0u64;
                // Audit R-2 + review D5 (merged on rebase): failed-save
                // attempt count for the currently unsaved generation
                // (reset whenever the generation changes or a save
                // lands), with a hard retry cap so a permanently failing
                // write (read-only prefs file) cannot spin I/O + logging
                // forever — the pre-R-2 code left `last_saved` stale but
                // then `break`ed unconditionally, so no retry ever
                // re-armed until the next move/resize, contradicting the
                // P2-2 comment above. `continue` with bounded backoff
                // (`layout_retry_delay`) keeps the retry the comment
                // promised; at the cap, fall back to the outer wait.
                let mut failed_attempts: u32 = 0;
                let mut failed_for_generation = 0u64;
                'outer: loop {
                    debouncer_wake.notified().await;
                    loop {
                        if debouncer_closed.load(Ordering::Acquire) {
                            break 'outer;
                        }
                        let seen = debouncer_generation.load(Ordering::Acquire);
                        // Quiet period: 500 ms normally, growing backoff
                        // while retrying a failed save for this generation.
                        if failed_for_generation != seen {
                            failed_attempts = 0;
                            failed_for_generation = seen;
                        }
                        let quiet = if failed_attempts == 0 {
                            std::time::Duration::from_millis(500)
                        } else {
                            match layout_retry_delay(failed_attempts) {
                                Some(delay) => delay,
                                // Budget spent for this generation: wait
                                // for the next move/resize notify (the
                                // outer loop) and let close/exit save
                                // synchronously.
                                None => break,
                            }
                        };
                        tokio::time::sleep(quiet).await;
                        if debouncer_closed.load(Ordering::Acquire) {
                            break 'outer;
                        }
                        if debouncer_generation.load(Ordering::Acquire) != seen {
                            // Still moving (or a notification was missed while
                            // sleeping): keep waiting for quiet instead of
                            // awaiting a notify that may never come again.
                            failed_attempts = 0;
                            failed_for_generation = seen;
                            continue;
                        }
                        if seen != last_saved {
                            // save_layout fsyncs (write_bytes_atomic) — keep
                            // the Tokio worker free on slow disks/AV (audit
                            // F7, same treatment as the settings toggle).
                            // A close landing during the write sets
                            // layout_closed and saves synchronously in
                            // teardown; the loop-top closed check then ends
                            // the debouncer after this save (the teardown's
                            // `exit(0)` is what guarantees ordering).
                            let save_window = debouncer_window.clone();
                            // Audit P2-2: only mark the generation saved when
                            // the write actually landed (or there was nothing
                            // to write). On failure leave `last_saved` stale
                            // so the next quiet period retries instead of
                            // losing the layout until the next move/resize.
                            let saved = tauri::async_runtime::spawn_blocking(move || {
                                desktop::save_layout(&save_window)
                            })
                            .await
                            .unwrap_or(false);
                            if saved {
                                last_saved = seen;
                                failed_attempts = 0;
                                break;
                            }
                            // Audit R-2 + review D5: retry after quiet
                            // again (bounded backoff above) instead of
                            // breaking out and waiting for a move that may
                            // never come — with a hard cap (8) so a
                            // permanently unwritable prefs file cannot
                            // spin I/O + `save_layout` logging forever.
                            // At the cap, `layout_retry_delay` returns
                            // `None` on the next quiet check and the loop
                            // falls back to the outer wait; the close/exit
                            // save is synchronous, so teardown is safe.
                            failed_attempts = failed_attempts.saturating_add(1);
                            continue;
                        }
                        break;
                    }
                }
            });
        }
        let move_wake = Arc::clone(&layout_wake);
        let move_closed = Arc::clone(&layout_closed);
        // Resize fires continuously while dragging; the page only tracks the maximized flag, so sync on change.
        let maximized_seen = std::sync::atomic::AtomicBool::new(false);
        window.on_window_event(move |event| {
            if matches!(event, tauri::WindowEvent::CloseRequested { .. }) {
                // Cancel any pending debounced save so it cannot overwrite the
                // layout saved here while the window is being torn down.
                move_closed.store(true, Ordering::Release);
                move_generation.fetch_add(1, Ordering::AcqRel);
                move_wake.notify_one();
                desktop::save_layout(&resized_window);
                resized_window
                    .state::<Arc<desktop::DesktopState>>()
                    .notify_edge_watcher();
                resized_window.app_handle().exit(0);
            }
            if matches!(
                event,
                tauri::WindowEvent::Resized(_) | tauri::WindowEvent::Moved(_) | tauri::WindowEvent::Focused(_)
            ) {
                resized_window
                    .state::<Arc<desktop::DesktopState>>()
                    .notify_edge_watcher();
            }
            if matches!(
                event,
                tauri::WindowEvent::Moved(_) | tauri::WindowEvent::Resized(_)
            ) {
                move_generation.fetch_add(1, Ordering::AcqRel);
                move_wake.notify_one();
            }
            if matches!(event, tauri::WindowEvent::Resized(_)) {
                // Audit D6: a failed is_maximized() must not be silently
                // discarded like the sync failure below (audit C7a/L-3) —
                // route both through the throttled logger (no nudge — the
                // next resize/move re-fires this handler).
                match resized_window.is_maximized() {
                    Ok(maximized) => {
                        if maximized_seen.swap(maximized, Ordering::Relaxed) != maximized {
                            if let Err(error) = chrome::sync_window(&resized_window) {
                                crate::diagnostics::log_eval_failure("maximize sync", &error);
                            }
                        }
                    }
                    Err(error) => {
                        crate::diagnostics::log_eval_failure("maximized-flag read", &error);
                    }
                }
            }
        });
        let menu_controls = controls.clone();
        window.on_menu_event(move |native_window, event| {
            let Some(window) = native_window.app_handle().get_webview_window("main") else { return; };
            let Some(action) = actions::Action::from_menu_id(event.id().as_ref()) else { return; };
            if let Err(err) = actions::run(&window, &menu_controls, action, verify) { log_error!("Desktop menu: {err}"); }
        });
        let lists = Arc::clone(&blocker);
        let start_window = window.clone();
        let app_handle = app.handle().clone();
        let install_app_handle = app_handle.clone();
        let install_controls = controls.clone();
        let popup_blocker = Arc::clone(&blocker);
        let downloads_fallback = data.clone();
        if let Err(err) = window.with_webview(move |view| {
            if let Err(err) = chrome::install(&view, start_window.clone(), install_controls, verify) {
                log_error!("Unable to install desktop top bar: {err}");
                startup::fail(&app_handle, "Could not prepare the desktop controls. Please retry.");
                return;
            }
            if let Err(err) = website_bridge::install(&view, start_window.clone(), verify) {
                log_error!("Unable to install desktop update bridge: {err}");
                startup::fail(&app_handle, "Could not prepare desktop updates. Please retry.");
                return;
            }
            let result = install_blocking(&view, blocker, start_window.clone(), verify);
            // Never load remote content before native protection is installed.
            if let Err(err) = result {
                log_error!("Unable to enable WebView2 adblock: {err}. Update Microsoft Edge WebView2 Runtime.");
                startup::fail(&app_handle, "Could not enable protection. Update Microsoft Edge WebView2 Runtime, then retry.");
                return;
            }
            if let Err(err) = popups::install(&view, popup_blocker) {
                log_error!("Unable to route new windows: {err}");
                startup::fail(&app_handle, "Could not enable protection. Please retry.");
                return;
            }
            if let Err(err) = downloads::install(&view, start_window.clone(), verify, downloads_fallback) {
                log_error!("Unable to handle downloads: {err}");
                startup::fail(&app_handle, "Could not prepare downloads. Please retry.");
                return;
            }
            if let Err(err) = startup::install(&view, start_window.clone(), verify) {
                log_error!("Startup recovery: {err}");
                startup::fail(&app_handle, "Could not prepare startup recovery. Please retry.");
                return;
            }
            if let Err(err) = extension::install(&view, extension_path, start_window) {
                log_error!("Install extension: {err}");
                startup::fail(&app_handle, "Could not load protection. Update Microsoft Edge WebView2 Runtime, then retry.");
            }
        }) {
            // The closure already reported every install failure above; this
            // only fires if the webview itself was unavailable.
            log_error!("Install webview handlers: {err}");
            startup::fail(&install_app_handle, "Could not prepare Everglow. Please retry.");
        }
        if !verify {
            lists.refresh(cache.clone());
            lists.spawn_stats_saver();
            // `refresh` is TTL-gated (24 h) and only spawns when stale, so a
            // long-running session re-checks cheaply instead of serving
            // increasingly stale rules for days. A bare thread would keep
            // the Blocker alive after exit; the async task ends with the app.
            let lists = Arc::clone(&lists);
            tauri::async_runtime::spawn(async move {
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(6 * 60 * 60)).await;
                    lists.refresh(cache.clone());
                }
            });
        }
        updater::check_on_startup(app.handle(), verify);
        Ok(())
    });
    let built = builder.build(context);
    let app = match built {
        Ok(app) => app,
        Err(err) => fatal_startup(&format!("{err}")),
    };
    app.run(move |app, event| {
        if matches!(event, tauri::RunEvent::ExitRequested { .. }) {
            run_layout_generation.fetch_add(1, Ordering::AcqRel);
            // Only persist the layout once startup reached ready (B2): closing
            // during the hidden default-placement window must not overwrite the
            // remembered layout with defaults. Stats are unconditional.
            let ready = app
                .try_state::<startup::StartupState>()
                .is_some_and(|state| state.is_ready());
            if ready {
                if let Some(window) = app.get_webview_window("main") {
                    desktop::save_layout(&window);
                }
            }
            if let Some(blocker) = app.try_state::<Arc<blocker::Blocker>>() {
                blocker.save_stats();
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::{
        layout_retry_delay, request_kind, second_instance_label, should_log_request_failure,
        with_referer_classification, LAYOUT_SAVE_RETRY_CAP,
    };
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_CSP_VIOLATION_REPORT,
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_FETCH,
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_FONT, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_IMAGE,
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_MEDIA, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_OTHER,
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_PING, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_SCRIPT,
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_STYLESHEET, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_TEXT_TRACK,
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_WEBSOCKET,
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_XML_HTTP_REQUEST,
    };

    #[test]
    fn layout_retry_delay_grows_then_gives_up() {
        // Audit R-2: a transiently failed debounced save must retry
        // (attempts 1..=5), but a permanently broken settings file must
        // stop after the bounded budget instead of fsync-spinning every
        // 500 ms for the session. Delays double from 1 s and stay capped.
        assert_eq!(
            layout_retry_delay(1),
            Some(std::time::Duration::from_millis(1000))
        );
        assert_eq!(
            layout_retry_delay(2),
            Some(std::time::Duration::from_millis(2000))
        );
        assert_eq!(
            layout_retry_delay(5),
            Some(std::time::Duration::from_millis(16000))
        );
        assert_eq!(layout_retry_delay(6), None);
        assert_eq!(layout_retry_delay(u32::MAX), None);
        // Review D5 (merged on rebase): the session bound
        // `LAYOUT_SAVE_RETRY_CAP` stays above the operative 6-retry
        // budget (the policy's `min(cap, 6)`), so the backoff gives up
        // first and the cap can never be the path that drops a retry
        // the policy still wants.
        assert!(LAYOUT_SAVE_RETRY_CAP >= 6);
        assert_eq!(layout_retry_delay(LAYOUT_SAVE_RETRY_CAP), None);
    }

    #[test]
    fn second_instance_label_prefers_the_visible_ready_window() {
        // Audit follow-up: "main" exists hidden long before first
        // ready, so a second launch during the initial load must raise
        // the visible "startup" window, not the blank "main". Once
        // ready (handoff recorded) "main" wins; during a reconnect the
        // startup window is gone and "main" is the only target even
        // though `connect()` reset the phase to "loading".
        // (main_exists, main_ready, startup_exists)
        assert_eq!(second_instance_label(true, false, true), Some("startup"));
        assert_eq!(second_instance_label(true, true, true), Some("main"));
        assert_eq!(second_instance_label(true, false, false), Some("main"));
        assert_eq!(second_instance_label(true, true, false), Some("main"));
        assert_eq!(second_instance_label(false, false, true), Some("startup"));
        assert_eq!(second_instance_label(false, false, false), None);
        // `main_ready` without an existing main window can never name
        // "main" — and must not suppress the startup fallback either.
        assert_eq!(second_instance_label(false, true, false), None);
        assert_eq!(second_instance_label(false, true, true), Some("startup"));
    }

    #[test]
    fn request_kind_maps_webview2_contexts_to_adblock_types() {
        // Audit M-1: DOCUMENT is the main-frame document context (WebView2
        // has no subdocument constant), so it must map to "document" for
        // $document/$subdocument rules to classify correctly; text tracks
        // are media; CSP reports are csp_report. adblock 0.12 maps unknown
        // strings to Other, so unmapped contexts stay "other".
        assert_eq!(
            request_kind(COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT),
            "document"
        );
        assert_eq!(
            request_kind(COREWEBVIEW2_WEB_RESOURCE_CONTEXT_SCRIPT),
            "script"
        );
        assert_eq!(
            request_kind(COREWEBVIEW2_WEB_RESOURCE_CONTEXT_STYLESHEET),
            "stylesheet"
        );
        assert_eq!(
            request_kind(COREWEBVIEW2_WEB_RESOURCE_CONTEXT_IMAGE),
            "image"
        );
        assert_eq!(
            request_kind(COREWEBVIEW2_WEB_RESOURCE_CONTEXT_MEDIA),
            "media"
        );
        assert_eq!(
            request_kind(COREWEBVIEW2_WEB_RESOURCE_CONTEXT_TEXT_TRACK),
            "media"
        );
        assert_eq!(request_kind(COREWEBVIEW2_WEB_RESOURCE_CONTEXT_FONT), "font");
        assert_eq!(
            request_kind(COREWEBVIEW2_WEB_RESOURCE_CONTEXT_XML_HTTP_REQUEST),
            "xmlhttprequest"
        );
        assert_eq!(
            request_kind(COREWEBVIEW2_WEB_RESOURCE_CONTEXT_FETCH),
            "xmlhttprequest"
        );
        assert_eq!(
            request_kind(COREWEBVIEW2_WEB_RESOURCE_CONTEXT_WEBSOCKET),
            "websocket"
        );
        assert_eq!(request_kind(COREWEBVIEW2_WEB_RESOURCE_CONTEXT_PING), "ping");
        assert_eq!(
            request_kind(COREWEBVIEW2_WEB_RESOURCE_CONTEXT_CSP_VIOLATION_REPORT),
            "csp_report"
        );
        // Unmapped contexts (event-source, manifest, signed-exchange,
        // other, all) stay "other" — the adblock crate has no type for them.
        assert_eq!(
            request_kind(COREWEBVIEW2_WEB_RESOURCE_CONTEXT_OTHER),
            "other"
        );
        assert_eq!(request_kind(COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL), "other");
        assert_eq!(
            request_kind(COREWEBVIEW2_WEB_RESOURCE_CONTEXT(99)),
            "other",
            "unknown numeric context must fall through to other"
        );
    }

    #[test]
    fn request_failure_logging_is_throttled_but_not_once_ever() {
        // REL-3: first failure always logs; then only every 10,000th.
        assert!(should_log_request_failure(1));
        for count in [2, 3, 100, 9_999, 10_001, 19_999] {
            assert!(
                !should_log_request_failure(count),
                "count {count} must stay silent"
            );
        }
        for count in [10_000, 20_000, 1_000_000] {
            assert!(should_log_request_failure(count), "count {count} must log");
        }
    }

    #[test]
    fn referer_classification_caches_the_page_url() {
        // Audit L-1: the borrowed-callback form must return identical
        // results on miss and hit (the hit no longer clones).
        let classify = |referer: &str| {
            with_referer_classification(referer, |host, domain| {
                (host.to_owned(), domain.to_owned())
            })
        };
        let first = classify("https://video.example.test/watch?id=1").unwrap();
        assert_eq!(first.0, "video.example.test");
        assert_eq!(first.1, "example.test");
        // Same referer again: identical result (cache hit path).
        let again = classify("https://video.example.test/watch?id=1").unwrap();
        assert_eq!(first, again);
        // A different page replaces the cache entry.
        let other = classify("https://other.example.org/").unwrap();
        assert_eq!(other.0, "other.example.org");
        // Audit F4: a rotating query string on the same page URL still
        // classifies identically (the key strips `?`/`#`, and the result
        // only depends on host/domain).
        let rotated = classify("https://video.example.test/watch?token=rotated-2").unwrap();
        assert_eq!(rotated, first);
        // Unparseable referers stay unparseable (third-party fallback).
        assert!(classify("not a url").is_none());
        assert!(classify("").is_none());
    }
}
