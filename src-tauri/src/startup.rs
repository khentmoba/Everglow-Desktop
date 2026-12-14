use serde::Serialize;
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
};
use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder};
use webview2_com::{
    take_pwstr, Microsoft::Web::WebView2::Win32::*, NavigationCompletedEventHandler,
    WebMessageReceivedEventHandler,
};
use windows::core::{Interface, BOOL, PWSTR};

#[derive(Clone, Serialize)]
struct Status {
    phase: &'static str,
    message: String,
    details: String,
}

pub struct StartupState {
    status: Mutex<Status>,
    protected: AtomicBool,
    opened: AtomicBool,
    closing_startup: AtomicBool,
    generation: AtomicU64,
    /// Parsed once at construction (with the `HOME` fallback) so `connect`
    /// never panics on the UI thread.
    target_url: url::Url,
    profile: PathBuf,
    verify: bool,
    /// App data dir for the persisted browser-crash counter.
    data_dir: Option<PathBuf>,
    /// Audit M-2: set only by `note_browser_crash`; `clear_browser_crash`
    /// skips its fsync write (and log line) while the flag is clear, so a
    /// clean session never pays a write per navigation.
    crash_dirty: AtomicBool,
}

impl StartupState {
    pub fn new(target: String, profile: PathBuf, verify: bool, data_dir: PathBuf) -> Self {
        let target_url = url::Url::parse(&target).unwrap_or_else(|_| crate::origins::home_url());
        Self {
            status: Mutex::new(Status {
                phase: "loading",
                message: "Preparing your protected window…".into(),
                details: String::new(),
            }),
            protected: false.into(),
            opened: false.into(),
            closing_startup: false.into(),
            generation: AtomicU64::new(0),
            target_url,
            profile,
            verify,
            data_dir: Some(data_dir),
            crash_dirty: true.into(),
        }
    }

    pub fn is_ready(&self) -> bool {
        self.status
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .phase
            == "ready"
    }
}

fn sync(app: &AppHandle) {
    let state = app.state::<StartupState>();
    let status = state
        .status
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone();
    if let Some(window) = app.get_webview_window("startup") {
        // Audit L-3: log (throttled) instead of discarding — a sync lost
        // mid-navigation otherwise leaves no trace in desktop.log.
        if let Err(err) = window.eval(format!(
            "window.dispatchEvent(new CustomEvent('everglow-startup-state', {{detail:{}}}))",
            serde_json::json!(status)
        )) {
            static SYNC_FAILURES: std::sync::OnceLock<std::sync::atomic::AtomicU64> =
                std::sync::OnceLock::new();
            let count = SYNC_FAILURES
                .get_or_init(|| std::sync::atomic::AtomicU64::new(0))
                .fetch_add(1, Ordering::Relaxed)
                + 1;
            if count == 1 || count.is_multiple_of(100) {
                log_error!("Startup status eval failed (#{count}): {err}");
            }
        }
    }
}

/// Throttle for steady-state navigation-failure logs (audit): first
/// failure and every 100th thereafter. Pure so the policy is
/// unit-testable (the COM failure itself is not).
fn should_log_navigation_failure(count: u64) -> bool {
    count == 1 || count.is_multiple_of(100)
}

/// Whether a steady-state (`ready`) navigation's transient COM-*read*
/// failure (Source/IsSuccess/WebErrorStatus getter) should end the
/// session: never (audit). Only the initial loading→ready transition
/// is fatal for read failures — see the `NavigationCompleted` handler.
/// Genuine load failures (a readable `!success` / HTTP ≥ 400) stay
/// fatal in every phase: the E2E suite pins offline/HTTP failures to
/// the recovery screen. Pure so the decision is unit-testable without COM.
fn navigation_failure_is_fatal(phase: &str) -> bool {
    phase != "ready"
}

fn steady_navigation_com_failure(context: &str, err: &windows::core::Error) {
    // Audit: a transient COM read failure on a healthy, already-ready
    // session must not tear the window down to the recovery screen. Log
    // throttled (mirroring sync's counter above) so a permanently
    // broken handler leaves a trace instead of an invisible loop.
    static NAV_FAILURES: std::sync::OnceLock<std::sync::atomic::AtomicU64> =
        std::sync::OnceLock::new();
    let count = NAV_FAILURES
        .get_or_init(|| std::sync::atomic::AtomicU64::new(0))
        .fetch_add(1, Ordering::Relaxed)
        + 1;
    if should_log_navigation_failure(count) {
        log_error!("{context} (steady state, ignoring; failure #{count}): {err}");
    }
}

fn is_error(app: &AppHandle) -> bool {
    app.state::<StartupState>()
        .status
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .phase
        == "error"
}

fn show_failure(app: &AppHandle) {
    if !is_error(app) {
        return;
    }
    if app.get_webview_window("startup").is_none() {
        let state = app.state::<StartupState>();
        state.closing_startup.store(false, Ordering::Release);
        if let Err(error) = create_window(app, &state.profile, state.verify) {
            log_error!("Recreate startup recovery window: {error}");
        }
    }
    if !is_error(app) {
        return;
    }
    // No recovery window to show the error on (WebView2 itself is broken —
    // the exact scenario this screen exists for): hiding `main` anyway
    // would leave a windowless process holding the single-instance lock.
    // Exit via dialog like `fatal_startup` instead.
    if app.get_webview_window("startup").is_none() {
        log_error!("Recovery window unavailable; exiting via fatal dialog");
        crate::fatal_startup(
            "Could not show the recovery screen. Update Microsoft Edge WebView2 Runtime, then retry.",
        );
    }
    sync(app);
    // Audit C3/D3: a discarded show() failure means the error screen
    // never appears — and hiding main afterwards would strand a
    // windowless process, the exact outcome the missing-window guard
    // above prevents. Escalate a failed recovery show() to the fatal
    // dialog instead of logging and hiding main anyway.
    if let Some(window) = app.get_webview_window("startup") {
        if let Err(error) = window.show() {
            log_error!("Recovery window show failed: {error}");
            crate::fatal_startup(
                "Could not show the recovery screen. Update Microsoft Edge WebView2 Runtime, then retry.",
            );
        }
    }
    if let Some(window) = app.get_webview_window("main") {
        if let Err(error) = window.hide() {
            log_error!("Main window hide failed: {error}");
        }
    }
}

/// Persisted counter of browser-process deaths, so a deterministic crash
/// (broken GPU driver, corrupt profile) stops restarting forever.
pub(crate) struct CrashRecord {
    pub count: u32,
    pub last: u64,
}

fn crash_path(data_dir: &std::path::Path) -> PathBuf {
    data_dir.join("browser-crash.json")
}

pub(crate) fn load_crash_record(data_dir: &std::path::Path) -> CrashRecord {
    load_crash_record_detailed(data_dir).0
}

/// Like `load_crash_record`, but also reports whether the on-disk file
/// was present yet unusable. Callers that skip a write when the record
/// reads `{0, 0}` need the distinction: any present-but-unusable file
/// (invalid JSON, wrong shape, oversized, or unreadable after metadata
/// succeeds) must still be rewritten (self-healed), not treated as
/// already-clear forever. A missing file is the only clean `{0, 0}`.
pub(crate) fn load_crash_record_detailed(data_dir: &std::path::Path) -> (CrashRecord, bool) {
    let path = crash_path(data_dir);
    // Present but `read_capped` refuses it (oversized — it logs itself —
    // or a read error after metadata succeeds): corrupt, not missing.
    // `read_capped` conflates the two, so probe existence first.
    if std::fs::metadata(&path).is_ok() {
        let Some(bytes) = crate::blocker::read_capped(&path, 8192) else {
            return (CrashRecord { count: 0, last: 0 }, true);
        };
        if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) {
            // Saturate, never wrap (audit M-3): `as u32` maps 4294967296 to
            // 0, silently disarming the crash-loop guard
            // (`should_stop_restarting`) for a corrupt/hand-edited record.
            // An out-of-range count must read as "many crashes", not none.
            let count = value
                .get("count")
                .and_then(serde_json::Value::as_u64)
                .map_or(0, |n| u32::try_from(n).unwrap_or(u32::MAX));
            let last = value
                .get("last")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            // Valid JSON of the wrong shape (non-object, or count/last
            // missing/non-numeric) reads {0,0} through the tolerant
            // defaults above but is still not a crash record: flag it so
            // the clear rewrites a proper one. The returned record keeps
            // the tolerant defaults either way.
            let well_shaped = value.as_object().is_some_and(|object| {
                object
                    .get("count")
                    .and_then(serde_json::Value::as_u64)
                    .is_some()
                    && object
                        .get("last")
                        .and_then(serde_json::Value::as_u64)
                        .is_some()
            });
            return (CrashRecord { count, last }, !well_shaped);
        }
        log_error!("Browser crash record unreadable; starting fresh");
        return (CrashRecord { count: 0, last: 0 }, true);
    }
    (CrashRecord { count: 0, last: 0 }, false)
}

pub(crate) fn save_crash_record(data_dir: &std::path::Path, record: &CrashRecord) -> bool {
    let bytes = serde_json::json!({ "count": record.count, "last": record.last }).to_string();
    match crate::blocker::write_bytes_atomic(&crash_path(data_dir), bytes.as_bytes()) {
        Ok(()) => true,
        Err(err) => {
            log_error!("Save browser crash record: {err}");
            false
        }
    }
}

/// The data dir recorded in `StartupState` at construction (empty in tests
/// that never reach the browser-crash path).
pub(crate) fn crash_dir(app: &AppHandle) -> Option<PathBuf> {
    app.state::<StartupState>().data_dir.clone()
}

/// Whether a new browser-process death should stop restarting: 3+ deaths
/// inside a 5-minute window means the cause survives every restart.
pub(crate) const CRASH_LIMIT: u32 = 3;
pub(crate) const CRASH_WINDOW_SECS: u64 = 300;

pub(crate) fn should_stop_restarting(record: &CrashRecord, now: u64) -> bool {
    record.count >= CRASH_LIMIT && now.saturating_sub(record.last) <= CRASH_WINDOW_SECS
}

/// Restart-stopping decision for `note_browser_crash`: stop when the
/// persisted streak is dense (see `should_stop_restarting`) OR when the
/// record could not be persisted (`persisted == false`) — an unpersisted
/// streak re-reads as {0, 0} next launch, so restarting would loop
/// invisibly forever on a deterministic death. Pure so the policy is
/// unit-testable without the AppHandle/COM stack.
fn crash_should_stop(record: &CrashRecord, now: u64, persisted: bool) -> bool {
    !persisted || should_stop_restarting(record, now)
}

/// Called when the browser process dies. Increments and persists the crash
/// counter; returns `true` when restarting must stop and the fatal dialog
/// should be shown instead.
pub(crate) fn note_browser_crash(app: &AppHandle) -> bool {
    let Some(dir) = crash_dir(app) else {
        return false;
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    let mut record = load_crash_record(&dir);
    // A death outside the window starts a fresh streak.
    if now.saturating_sub(record.last) > CRASH_WINDOW_SECS {
        record.count = 0;
    }
    record.count = record.count.saturating_add(1);
    record.last = now;
    // Audit (review F2): a failed persist must stop the restart loop, not
    // merely log: the next launch re-reads the old/missing record as
    // {0, 0}, so `restart()` would loop invisibly forever on a deterministic
    // death (broken GPU driver, corrupt profile) whenever the data dir is
    // unwritable/full/AV-locked — the exact condition the guard exists for.
    // Mirrors the clear path's re-arm keystone at `clear_browser_crash`.
    let persisted = save_crash_record(&dir, &record);
    if persisted {
        // Audit M-2: the next successful navigation must persist the clear;
        // until then `clear_browser_crash` is a no-op in a clean session.
        app.state::<StartupState>()
            .crash_dirty
            .store(true, Ordering::Release);
    }
    crash_should_stop(&record, now, persisted)
}

/// Clear the crash streak in `data_dir`. The on-disk record is already
/// `{0, 0}` in the steady state, so skip the create+fsync+rename when
/// there is nothing to clear: this runs on the UI thread per navigation.
/// A present-but-unusable file (invalid JSON, wrong shape, oversized,
/// unreadable) also reads `{0, 0}` but is NOT skipped: rewriting it
/// self-heals the file (and stops the unreadable-record error from
/// repeating on every navigation). Backs `clear_browser_crash`'s
/// dirty-gated fast path once a crash was noted this session.
pub(crate) fn clear_crash_record(data_dir: &std::path::Path) -> bool {
    let (current, corrupt) = load_crash_record_detailed(data_dir);
    if current.count == 0 && current.last == 0 && !corrupt {
        return true;
    }
    save_crash_record(data_dir, &CrashRecord { count: 0, last: 0 })
}

/// A successful navigation proves the app can run; clear the streak so one
/// bad day cannot haunt the next month. Audit M-2: runs on every
/// `NavigationCompleted` on the UI thread — skip the atomic fsync write
/// entirely unless a crash was noted this session.
pub(crate) fn clear_browser_crash(app: &AppHandle) {
    let state = app.state::<StartupState>();
    if !state.crash_dirty.swap(false, Ordering::AcqRel) {
        return;
    }
    let Some(dir) = crash_dir(app) else {
        return;
    };
    // Audit P2 follow-up: `crash_dirty` was consumed before the heal
    // write, so a failed write was never retried until the next noted
    // crash — the on-disk streak then only expired via the 5-minute
    // window. Re-arm the flag on failure so the next navigation
    // retries the clear.
    if !clear_crash_record(&dir) {
        state.crash_dirty.store(true, Ordering::Release);
    }
}

pub fn fail(app: &AppHandle, message: &str) {
    // Audit: evaluate `last_error()` (which takes the global log mutex)
    // before acquiring the status lock, so concurrent `sync()`/`is_ready()`
    // never block on disk I/O behind this guard. A concurrent `log_error!`
    // racing in between can make `details` name a sibling failure instead
    // of this one (review D3) — acceptable: the detail is diagnostic
    // context on the recovery screen, not the failure itself, and the
    // alternative (holding the status lock across disk I/O) couples every
    // UI-facing state read to disk latency.
    let details = crate::diagnostics::last_error().unwrap_or_default();
    *app.state::<StartupState>()
        .status
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = Status {
        phase: "error",
        message: message.into(),
        details,
    };
    show_failure(app);
}

pub fn connect(window: &WebviewWindow) -> tauri::Result<()> {
    let state = window.state::<StartupState>();
    state.protected.store(true, Ordering::Release);
    *state
        .status
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = Status {
        phase: "loading",
        message: "Connecting to Everglow…".into(),
        details: String::new(),
    };
    sync(window.app_handle());
    window.navigate(state.target_url.clone())?;
    watch_timeout(window.app_handle());
    Ok(())
}

fn retry(app: &AppHandle) {
    let state = app.state::<StartupState>();
    if state.protected.load(Ordering::Acquire) {
        if let Some(window) = app.get_webview_window("main") {
            if let Err(error) = connect(&window) {
                log_error!("Retry Everglow: {error}");
                fail(
                    app,
                    "Could not reconnect to Everglow. Check your connection and try again.",
                );
            }
            return;
        }
    }
    // Tauri's `restart()` preserves the original argv (verify-mode's
    // --verify flags survive) and cleans up resources — including the
    // single-instance lock — before relaunching, so a hand-rolled spawn
    // would race the lock and lose. Keep it for every mode.
    app.restart();
}

fn watch_timeout(app: &AppHandle) {
    let generation = app
        .state::<StartupState>()
        .generation
        .fetch_add(1, Ordering::AcqRel)
        + 1;
    let app = app.clone();
    // A Tauri task ends with the app; a bare thread would keep an AppHandle alive after exit.
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        let timed_out = {
            let state = app.state::<StartupState>();
            // Audit: build the log line and Status outside the status lock —
            // `log_error!` takes the global log mutex and writes to disk
            // (possible rotation rename/truncate), and `last_error()`
            // takes the same mutex. Holding the status guard across either
            // couples UI-facing state reads (`sync`/`is_ready`) to disk
            // behavior for the duration of the I/O.
            let status = state
                .status
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if state.generation.load(Ordering::Acquire) == generation && status.phase == "loading" {
                drop(status);
                // Log first, then capture details (review D3): `log_error!`
                // updates `last_error`, and the pre-audit order set the
                // timeout screen's details to this very line. Capturing
                // before the write guaranteed a stale detail.
                log_error!("Everglow did not finish loading within 30 seconds");
                let error_status = Status {
                    phase: "error",
                    message: "Everglow is taking longer than expected. Check your internet connection, then try again.".into(),
                    details: crate::diagnostics::last_error().unwrap_or_default(),
                };
                let mut status = state
                    .status
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                // Re-check under the lock: another thread may have advanced
                // the phase or generation during the unlocked I/O above.
                if state.generation.load(Ordering::Acquire) == generation
                    && status.phase == "loading"
                {
                    *status = error_status;
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        if timed_out {
            show_failure(&app);
        }
    });
}

fn create_window(app: &AppHandle, profile: &std::path::Path, verify: bool) -> tauri::Result<()> {
    let page = if verify {
        format!("index.html?verifyPid={}", std::process::id())
    } else {
        "index.html".into()
    };
    let mut builder = WebviewWindowBuilder::new(app, "startup", WebviewUrl::App(page.into()))
        .title("Everglow Desktop")
        .inner_size(520.0, 360.0)
        .min_inner_size(420.0, 320.0)
        .data_directory(profile.to_path_buf())
        .browser_extensions_enabled(true)
        .resizable(false)
        .center()
        .background_color(tauri::webview::Color(16, 16, 17, 255))
        .on_navigation(|url| {
            matches!(
                url.origin().ascii_serialization().as_str(),
                "http://tauri.localhost" | "tauri://localhost"
            )
        })
        .on_page_load(|window, _| sync(window.app_handle()));
    let hardware_acceleration = app
        .state::<Arc<crate::desktop::DesktopState>>()
        .preferences()
        .hardware_acceleration;
    if let Some(args) = crate::blocker::browser_args(verify, hardware_acceleration) {
        builder = builder.additional_browser_args(&args);
    }
    let window = builder.build()?;
    let app = app.clone();
    window.on_window_event(move |event| {
        if matches!(event, tauri::WindowEvent::CloseRequested { .. })
            && !app
                .state::<StartupState>()
                .closing_startup
                .load(Ordering::Acquire)
        {
            app.exit(0);
        }
    });
    let handle = window.app_handle().clone();
    window.with_webview(move |view| unsafe {
        let result = (|| -> windows::core::Result<()> {
            let mut token = 0;
            view.controller().CoreWebView2()?.add_WebMessageReceived(
                &WebMessageReceivedEventHandler::create(Box::new(move |_, args| {
                    let Some(args) = args else {
                        return Ok(());
                    };
                    let mut source = PWSTR::null();
                    // Audit L-4: log and drop instead of propagating.
                    if let Err(err) = args.Source(&mut source) {
                        log_error!("Startup message source: {err}");
                        return Ok(());
                    }
                    if !local_source(&take_pwstr(source)) {
                        return Ok(());
                    }
                    let mut message = PWSTR::null();
                    if let Err(err) = args.TryGetWebMessageAsString(&mut message) {
                        // String-only protocol (see chrome.rs): log
                        // throttled instead of dropping non-string
                        // messages invisibly.
                        crate::diagnostics::log_eval_failure("startup non-string message", &err);
                        return Ok(());
                    }
                    match take_pwstr(message).as_str() {
                        "everglow-startup:retry" => retry(&handle),
                        "everglow-startup:close" => handle.exit(0),
                        "everglow-startup:state" => sync(&handle),
                        _ => {}
                    }
                    Ok(())
                })),
                &mut token,
            )
        })();
        if let Err(error) = result {
            // Audit: a failed controls install means the recovery window's
            // Retry/Close buttons are inert (their postMessage calls have
            // no listener) while the process holds the single-instance
            // lock. Escalate like the main-window install failures in
            // `main.rs` instead of showing a dead recovery screen; the
            // window-close X still exits, but Retry must not be a trap.
            // The fatal dialog runs on its own thread (see
            // `fatal_startup`), so this never re-enters dispatch from
            // inside the `with_webview` frame.
            log_error!("Startup controls: {error}");
            crate::fatal_startup(
                "Could not prepare the recovery screen. Update Microsoft Edge WebView2 Runtime, then retry.",
            );
        }
    })?;
    Ok(())
}

pub fn create(app: &AppHandle, profile: &std::path::Path, verify: bool) -> tauri::Result<()> {
    create_window(app, profile, verify)?;
    watch_timeout(app);
    Ok(())
}

fn local_source(source: &str) -> bool {
    url::Url::parse(source).is_ok_and(|url| {
        matches!(
            url.origin().ascii_serialization().as_str(),
            "http://tauri.localhost" | "tauri://localhost"
        )
    })
}

pub fn install(
    view: &tauri::webview::PlatformWebview,
    window: WebviewWindow,
    verify: bool,
) -> windows::core::Result<()> {
    unsafe {
        let core = view.controller().CoreWebView2()?;
        let source_core = core.clone();
        let mut token = 0;
        core.add_NavigationCompleted(&NavigationCompletedEventHandler::create(Box::new(move |_, args| {
            // Audit S2: `fail()` can reach `fatal_startup`'s modal
            // MessageBoxW on this callback thread. The dialog shows on a
            // dedicated thread (see `fatal_startup`) so no modal message
            // pump re-enters dispatch while this COM frame is live.
            let Some(args) = args else { return Ok(()); };
            {
                // The source decides readiness even for a tracked nav id: the
                // own-extension ready page also passes allow_navigation, and
                // treating its completion as "Everglow opened" would flash the
                // blank extension page in the main window before connect()
                // navigates to HOME.
                let mut source = PWSTR::null();
                if let Err(err) = source_core.Source(&mut source) {
                    // Audit: only a not-yet-ready session fails on a COM
                    // read failure. A session already at "ready" keeps
                    // running (throttled log) — the navigation itself may
                    // have succeeded, and tearing it down would destroy
                    // playback state on a transient read error.
                    if navigation_failure_is_fatal(
                        window.state::<StartupState>().status.lock().unwrap_or_else(|error| error.into_inner()).phase,
                    ) {
                        log_error!("Navigation source: {err}");
                        fail(window.app_handle(), "Could not load Everglow. Check your internet connection, then try again.");
                    } else {
                        steady_navigation_com_failure("Navigation source", &err);
                    }
                    return Ok(());
                }
                let Ok(url) = url::Url::parse(&take_pwstr(source)) else { return Ok(()); };
                if !matches!(url.scheme(), "http" | "https") || !crate::blocker::allow_navigation(&url, verify) { return Ok(()); }
            }
            let mut success = BOOL::default();
            if let Err(err) = args.IsSuccess(&mut success) {
                // A COM failure here must not abort the handler silently and
                // strand the user on the startup screen until the watchdog —
                // but on an already-ready session it is transient noise, not
                // a load failure (audit): log throttled and keep running.
                if navigation_failure_is_fatal(
                    window.state::<StartupState>().status.lock().unwrap_or_else(|error| error.into_inner()).phase,
                ) {
                    log_error!("Navigation completion check: {err}");
                    fail(window.app_handle(), "Could not load Everglow. Check your internet connection, then try again.");
                } else {
                    steady_navigation_com_failure("Navigation completion check", &err);
                }
                return Ok(());
            }
            // ICoreWebView2NavigationCompletedEventArgs2 needs a recent WebView2
            // runtime; on older ones fall back to IsSuccess alone (status 0 =
            // "unknown, don't let it veto a success") instead of aborting the
            // ready-transition on every navigation.
            let mut status = 0;
            if let Ok(args2) = args.cast::<ICoreWebView2NavigationCompletedEventArgs2>() {
                let _ = args2.HttpStatusCode(&mut status);
            }
            if !success.as_bool() || status >= 400 {
                let mut error = COREWEBVIEW2_WEB_ERROR_STATUS_UNKNOWN;
                if let Err(err) = args.WebErrorStatus(&mut error) {
                    // Same steady-state guard as the Source/IsSuccess reads
                    // above (audit): a failed WebErrorStatus read on an
                    // already-ready session is transient; only the initial
                    // load is fatal.
                    if navigation_failure_is_fatal(
                        window.state::<StartupState>().status.lock().unwrap_or_else(|error| error.into_inner()).phase,
                    ) {
                        log_error!("Navigation error status: {err}");
                        fail(window.app_handle(), "Could not load Everglow. Check your internet connection, then try again.");
                    } else {
                        steady_navigation_com_failure("Navigation error status", &err);
                    }
                    return Ok(());
                }
                if error != COREWEBVIEW2_WEB_ERROR_STATUS_OPERATION_CANCELED {
                    // Genuine load failures stay fatal in every phase
                    // (pre-audit behavior, now E2E-pinned by
                    // scripts/test-desktop.mjs — "Offline navigation shows
                    // recovery", "HTTP failure shows actionable recovery"):
                    // an unusable main page must never sit visible behind
                    // a throttled log line. Only *COM-read* failures of the
                    // Source/IsSuccess/WebErrorStatus getters (above) are
                    // transient-tolerated in steady state.
                    log_error!("Everglow did not load: HTTP {status}, WebView2 error {}", error.0);
                    fail(window.app_handle(), "Could not load Everglow. Check your internet connection, then try again.");
                }
                return Ok(());
            }
            let state = window.state::<StartupState>();
            // Audit: capture whether this completion is the loading→ready
            // transition inside the same lock acquisition that writes
            // "ready", so the main-window show + startup-window close below
            // run only on the transition — a steady-state full navigation
            // (page reload, redirect) while minimized must not un-minimize
            // and steal focus. `connect()` sets phase "loading" first, so
            // retry-from-error still re-shows.
            let was_ready = {
                let mut status = state.status.lock().unwrap_or_else(|error| error.into_inner());
                let was_ready = status.phase == "ready";
                *status = Status { phase: "ready", message: String::new(), details: String::new() };
                was_ready
            };
            // A completed navigation proves the browser process can run:
            // clear the crash streak so a later isolated hiccup cannot
            // inherit an old count and stop restarting at 3.
            clear_browser_crash(window.app_handle());
            state.generation.fetch_add(1, Ordering::AcqRel);
            if !state.opened.swap(true, Ordering::AcqRel) {
                if let Err(error) = crate::desktop::restore_layout(&window) { log_error!("Restore layout: {error}"); }
                if window.state::<Arc<crate::desktop::DesktopState>>().preferences().always_on_top {
                    if let Err(error) = window.set_always_on_top(true) {
                        log_error!("Restore always on top: {error}");
                    }
                }
            }
            // Audit C3/L-2: a failed main-window show after the startup
            // window closes would leave a windowless process holding the
            // single-instance lock — exactly the hang fatal_startup exists
            // to prevent. Log the show/hide/close failures; escalate a
            // failed main show() before touching the startup window. Gated
            // on the loading→ready transition (see `was_ready` above):
            // steady-state navigations must not re-show a minimized window.
            if !was_ready {
                if let Err(error) = window.show() {
                    log_error!("Main window show failed: {error}");
                    crate::fatal_startup(
                        "Could not show the main window. Update Microsoft Edge WebView2 Runtime, then retry.",
                    );
                }
                if let Some(startup) = window.app_handle().get_webview_window("startup") {
                    if verify {
                        if let Err(error) = startup.hide() {
                            log_error!("Startup window hide failed: {error}");
                        }
                    } else {
                        state.closing_startup.store(true, Ordering::Release);
                        if let Err(error) = startup.close() {
                            log_error!("Startup window close failed: {error}");
                        }
                    }
                }
            }
            Ok(())
        })), &mut token)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        crash_should_stop, local_source, navigation_failure_is_fatal,
        should_log_navigation_failure, should_stop_restarting, CrashRecord, CRASH_WINDOW_SECS,
    };
    #[test]
    fn recovery_controls_only_accept_the_bundled_page() {
        assert!(local_source("http://tauri.localhost/index.html"));
        for source in [
            crate::blocker::HOME,
            "http://tauri.localhost.evil.test/",
            "http://127.0.0.1:18765/",
            "about:blank",
        ] {
            assert!(!local_source(source));
        }
    }

    #[test]
    fn steady_state_navigation_failures_are_not_fatal() {
        // Audit: only the initial loading→ready transition may fail on a
        // COM *read* failure; an already-ready session keeps running.
        // (Genuine load failures are deliberately not covered here —
        // they stay fatal in every phase; see the handler.)
        assert!(!navigation_failure_is_fatal("ready"));
        for phase in ["loading", "error", ""] {
            assert!(
                navigation_failure_is_fatal(phase),
                "phase {phase:?} must be fatal"
            );
        }
    }

    #[test]
    fn steady_state_navigation_log_is_throttled() {
        assert!(should_log_navigation_failure(1));
        for count in 2..100 {
            assert!(
                !should_log_navigation_failure(count),
                "count {count} must not log"
            );
        }
        assert!(should_log_navigation_failure(100));
        assert!(should_log_navigation_failure(200));
    }

    #[test]
    fn restart_stops_only_after_a_dense_crash_streak() {
        // Below the limit, or a stale streak from long ago: keep restarting.
        assert!(!should_stop_restarting(
            &CrashRecord {
                count: 2,
                last: 1_000
            },
            1_001
        ));
        assert!(!should_stop_restarting(
            &CrashRecord {
                count: 3,
                last: 1_000
            },
            1_000 + CRASH_WINDOW_SECS + 1
        ));
        // Three deaths inside the window: stop restarting forever.
        assert!(should_stop_restarting(
            &CrashRecord {
                count: 3,
                last: 1_000
            },
            1_100
        ));
        assert!(should_stop_restarting(
            &CrashRecord {
                count: 9,
                last: 1_000
            },
            1_000 + CRASH_WINDOW_SECS
        ));
    }

    #[test]
    fn unpersisted_crash_record_stops_restarting() {
        // Review F2: when the crash record cannot be persisted, the next
        // launch re-reads {0, 0} — restarting would loop invisibly forever
        // on a deterministic death. The save-failure path must stop.
        assert!(crash_should_stop(
            &CrashRecord {
                count: 1,
                last: 1_000
            },
            1_001,
            false
        ));
        // Persisted + below the limit: keep restarting (unchanged).
        assert!(!crash_should_stop(
            &CrashRecord {
                count: 1,
                last: 1_000
            },
            1_001,
            true
        ));
        // Persisted + dense streak: stop (unchanged).
        assert!(crash_should_stop(
            &CrashRecord {
                count: 3,
                last: 1_000
            },
            1_100,
            true
        ));
    }

    #[test]
    fn invalid_target_falls_back_to_the_home_url() {
        let state = super::StartupState::new(
            "not a url at all".to_owned(),
            std::path::PathBuf::new(),
            false,
            std::path::PathBuf::new(),
        );
        assert_eq!(state.target_url.as_str(), crate::blocker::HOME);
    }

    #[test]
    fn crash_record_round_trips_through_disk() {
        let dir = std::env::temp_dir().join(format!("everglow-crash-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        super::save_crash_record(
            &dir,
            &CrashRecord {
                count: 2,
                last: 123_456,
            },
        );
        let loaded = super::load_crash_record(&dir);
        assert_eq!(loaded.count, 2);
        assert_eq!(loaded.last, 123_456);
        // Cleared record reads back as a fresh streak.
        super::save_crash_record(&dir, &CrashRecord { count: 0, last: 0 });
        let cleared = super::load_crash_record(&dir);
        assert_eq!(cleared.count, 0);
        assert_eq!(cleared.last, 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn clearing_an_already_clear_crash_record_leaves_the_file_untouched() {
        // Steady state: every successful navigation calls
        // `clear_browser_crash`. When the record is already {0, 0} the
        // clear must not rewrite the file (create + fsync + rename on the
        // UI thread per navigation).
        let dir =
            std::env::temp_dir().join(format!("everglow-crash-clear-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        super::save_crash_record(&dir, &CrashRecord { count: 0, last: 0 });
        let path = super::crash_path(&dir);
        let before = std::fs::metadata(&path).unwrap();
        let before_bytes = std::fs::read(&path).unwrap();
        // `clear_browser_crash` delegates here; already clear -> no write.
        super::clear_crash_record(&dir);
        let after = std::fs::metadata(&path).unwrap();
        assert_eq!(before.modified().unwrap(), after.modified().unwrap());
        assert_eq!(before_bytes, std::fs::read(&path).unwrap());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn clearing_a_corrupt_crash_record_rewrites_it() {
        // A corrupt file reads {0, 0} but must NOT be treated as
        // already-clear: the clear rewrites it so the unreadable-record
        // error does not repeat on every navigation.
        let dir = std::env::temp_dir().join(format!(
            "everglow-crash-corrupt-test-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = super::crash_path(&dir);
        std::fs::write(&path, b"not json at all").unwrap();
        super::clear_crash_record(&dir);
        let healed = std::fs::read_to_string(&path).unwrap();
        assert!(
            healed.contains("\"count\":0"),
            "corrupt record rewritten: {healed}"
        );
        let loaded = super::load_crash_record(&dir);
        assert_eq!((loaded.count, loaded.last), (0, 0));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn wrong_shape_and_oversized_crash_records_are_corrupt() {
        // Every present-but-unusable shape must report corrupt so the
        // clear rewrites it; only a missing file or a well-shaped record
        // is clean.
        let dir =
            std::env::temp_dir().join(format!("everglow-crash-shape-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = super::crash_path(&dir);
        // Missing file: clean {0, 0}.
        let (record, corrupt) = super::load_crash_record_detailed(&dir);
        assert_eq!((record.count, record.last, corrupt), (0, 0, false));
        // Well-shaped record: clean, values kept.
        std::fs::write(&path, br#"{"count":2,"last":99}"#).unwrap();
        let (record, corrupt) = super::load_crash_record_detailed(&dir);
        assert_eq!((record.count, record.last, corrupt), (2, 99, false));
        // Valid JSON, wrong shape: corrupt; the returned record keeps the
        // tolerant per-field defaults (present numeric fields survive,
        // missing/non-numeric ones read 0).
        for wrong in [
            br#"[1,2]"#.as_slice(),
            br#"{"count":2}"#.as_slice(),
            br#"{"count":"x","last":1}"#.as_slice(),
        ] {
            std::fs::write(&path, wrong).unwrap();
            let (record, corrupt) = super::load_crash_record_detailed(&dir);
            assert!(
                corrupt,
                "wrong shape must be corrupt: {}",
                String::from_utf8_lossy(wrong)
            );
            let expected = match wrong as &[u8] {
                br#"{"count":2}"# => (2, 0),
                br#"{"count":"x","last":1}"# => (0, 1),
                _ => (0, 0),
            };
            assert_eq!((record.count, record.last), expected);
            // And the clear heals it into a proper record.
            super::clear_crash_record(&dir);
            let healed = super::load_crash_record_detailed(&dir);
            assert_eq!((healed.0.count, healed.0.last, healed.1), (0, 0, false));
        }
        // Oversized file (past the 8192 cap): present but refused -> corrupt.
        std::fs::write(&path, vec![b'x'; 8193]).unwrap();
        let (_, corrupt) = super::load_crash_record_detailed(&dir);
        assert!(corrupt, "oversized record must be corrupt");
        super::clear_crash_record(&dir);
        let healed = super::load_crash_record_detailed(&dir);
        assert_eq!((healed.0.count, healed.0.last, healed.1), (0, 0, false));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn oversized_crash_count_saturates_instead_of_wrapping() {
        // Audit M-3: `as u32` mapped 4294967296 to 0, silently disarming
        // the crash-loop guard. An out-of-range count must saturate to
        // u32::MAX so `should_stop_restarting` still trips.
        let dir =
            std::env::temp_dir().join(format!("everglow-crash-huge-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = super::crash_path(&dir);
        std::fs::write(&path, br#"{"count":4294967296,"last":1000}"#).unwrap();
        let (record, corrupt) = super::load_crash_record_detailed(&dir);
        assert_eq!(record.count, u32::MAX);
        assert_eq!(record.last, 1000);
        assert!(
            !corrupt,
            "well-shaped record with a huge count is clean but saturated"
        );
        assert!(should_stop_restarting(&record, 1005));
        let _ = std::fs::remove_dir_all(dir);
    }
}
