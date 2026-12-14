//! Threat model (audit F10): the trusted-origin check is the only
//! credential this IPC carries. WebView2 messages carry no user-gesture
//! proof, and any script running on the Everglow origin could read any
//! injected token, so a token scheme cannot authenticate intent. What the
//! native side *can* do is bound the blast radius of a compromised or
//! XSS'd first-party script: destructive actions (`update:install`,
//! `close`) are rate-limited exactly like external-link handoffs, so a
//! runaway script cannot spam installs, restarts, or browser launches.
//! Settings toggles carry their own (tighter) cooldown (audit follow-up
//! F3): each toggle fsyncs the settings file, so an unbounded message
//! loop would pile up blocking-pool tasks behind the write lock. `state`
//! syncs are deliberately unthrottled — the mount-time sync is the only
//! source of persisted prefs for the titlebar checkboxes.
//! The origin gate itself is exact-match (see `origins`) and is the real
//! boundary; everything else here is damage control.
use crate::{
    actions::{self, Action, Controls},
    popups,
};
use std::{
    sync::{atomic::Ordering, Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};
use tauri::{Manager, WebviewWindow};
use webview2_com::{take_pwstr, WebMessageReceivedEventHandler};
use windows::{
    core::PWSTR,
    Win32::{
        Foundation::{HWND, POINT, RECT},
        Graphics::Gdi::ClientToScreen,
        UI::{
            HiDpi::GetDpiForWindow,
            WindowsAndMessaging::{
                GetAncestor, GetClientRect, GetCursorPos, IsIconic, IsWindow, WindowFromPoint,
                GA_ROOT,
            },
        },
    },
};

const NEAR_POLL: std::time::Duration = std::time::Duration::from_millis(80);
const FAR_POLL: std::time::Duration = std::time::Duration::from_millis(500);
const PARKED_POLL: std::time::Duration = std::time::Duration::from_secs(2);
/// How long the cursor must be stationary over the window before NEAR_POLL
/// stretches toward FAR_POLL/PARKED_POLL. The watcher only needs fast polls
/// while the cursor is actually moving; a maximized app with a parked
/// cursor is the normal state (video playback), and 12.5 wakeups/sec for
/// the whole session prevents deep CPU idle and drains laptop battery.
const STATIONARY_STRETCH: std::time::Duration = std::time::Duration::from_secs(3);

struct Reading {
    at_edge: bool,
    over_window: bool,
    parked: bool,
    /// Screen-space cursor position, for the stationary-cursor stretch.
    /// `None` only when the position is genuinely unknown (suppressed /
    /// iconic, or `GetCursorPos` failed) — never for "cursor is
    /// off-window", which reports its real position so the stationary
    /// park can engage (review D1).
    cursor: Option<(i32, i32)>,
}

/// Poll cadence for one watcher reading (review D1): pure so the choice
/// is unit-testable without Win32. A stationary cursor away from the
/// window parks at the slow cadence — there is nothing to reveal, and
/// movement is picked up at the next poll; a moving cursor away keeps
/// FAR_POLL so the approach to the top edge still lands within ~500 ms,
/// and crossing onto the window takes the NEAR_POLL branch next poll.
fn choose_poll(reading: &Reading, stationary: bool) -> std::time::Duration {
    if reading.parked || (stationary && !reading.over_window) {
        PARKED_POLL
    } else if stationary || !reading.over_window {
        FAR_POLL
    } else {
        NEAR_POLL
    }
}

/// Plain Win32 calls: Tauri's window getters each round-trip to the UI thread.
/// Returns None once the window is gone.
fn read_pointer(hwnd: HWND, was_at_edge: bool, suppressed: bool) -> Option<Reading> {
    let idle = Reading {
        at_edge: false,
        over_window: false,
        parked: false,
        cursor: None,
    };
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return None;
        }
        if suppressed || IsIconic(hwnd).as_bool() {
            return Some(Reading {
                at_edge: false,
                over_window: false,
                parked: true,
                cursor: None,
            });
        }
        // The window stays fully responsive while unfocused (a visible,
        // unfocused window still reveals on top-edge hover); idle cost is
        // controlled by the 500ms FAR_POLL below instead of skipping checks.
        let mut cursor = POINT::default();
        if GetCursorPos(&mut cursor).is_err() {
            return Some(idle);
        }
        if GetAncestor(WindowFromPoint(cursor), GA_ROOT) != hwnd {
            // Off-window: still report the cursor position (review D1).
            // `cursor: None` here made the watcher reset its stationary
            // timer on every off-window poll, so a cursor parked away
            // from the window never reached `stationary` and the
            // stationary-off-window park could never engage — the
            // watcher stayed at FAR_POLL for the whole session.
            return Some(Reading {
                cursor: Some((cursor.x, cursor.y)),
                ..idle
            });
        }
        let mut origin = POINT::default();
        let mut client = RECT::default();
        if !ClientToScreen(hwnd, &mut origin).as_bool() || GetClientRect(hwnd, &mut client).is_err()
        {
            return Some(Reading {
                at_edge: false,
                over_window: true,
                parked: false,
                cursor: Some((cursor.x, cursor.y)),
            });
        }
        let scale = f64::from(GetDpiForWindow(hwnd).max(96)) / 96.0;
        let x = f64::from(cursor.x - origin.x);
        let y = f64::from(cursor.y - origin.y);
        let width = f64::from(client.right - client.left);
        let height = if was_at_edge { 44.0 } else { 8.0 } * scale;
        Some(Reading {
            at_edge: x >= 0.0 && x < width && y >= 0.0 && y < height,
            over_window: true,
            parked: false,
            cursor: Some((cursor.x, cursor.y)),
        })
    }
}

pub fn script(verify: bool) -> String {
    let mut allowed: Vec<&str> = crate::origins::ORIGINS.to_vec();
    let verify_origin = format!("http://127.0.0.1:{}", crate::blocker::verification_port());
    if verify {
        allowed.push(&verify_origin);
    }
    let origins = serde_json::to_string(&allowed).unwrap_or_else(|_| "[]".into());
    include_str!("../../ui/chrome.js")
        .replace("__EVERGLOW_ORIGINS__", &origins)
        .replace("__VERSION__", env!("CARGO_PKG_VERSION"))
}

pub(crate) fn trusted(source: &str, verify: bool) -> bool {
    let Ok(url) = url::Url::parse(source) else {
        return false;
    };
    // Audit: compare scheme/host/effective-port instead of the serialized
    // origin string — `ascii_serialization()` elides the scheme-default
    // port, so a verify port of 80 never matched the formatted
    // `http://127.0.0.1:80` string and every titlebar message was
    // rejected while the chrome was visibly mounted.
    crate::origins::allows_origin(&url)
        || (verify
            && url.scheme() == "http"
            && url.host_str() == Some("127.0.0.1")
            && url.port_or_known_default() == Some(crate::blocker::verification_port()))
}

/// Audit F10: destructive window-control messages (`update:install`,
/// `close`) are rate-limited at the native side, matching the external-link
/// cooldown in `popups`. The origin gate is the only credential on this IPC,
/// so a compromised first-party script could otherwise spam update installs
/// and restarts with one fixed string; a human-paced click is unaffected.
const DESTRUCTIVE_COOLDOWN: Duration = Duration::from_millis(750);
static LAST_DESTRUCTIVE: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();

fn claim_destructive_slot() -> bool {
    claim_destructive_slot_at(
        LAST_DESTRUCTIVE.get_or_init(|| Mutex::new(None)),
        Instant::now(),
    )
}

fn claim_destructive_slot_at(last: &Mutex<Option<Instant>>, now: Instant) -> bool {
    let mut last = last.lock().unwrap_or_else(|error| error.into_inner());
    if last.is_some_and(|t| now.duration_since(t) < DESTRUCTIVE_COOLDOWN) {
        return false;
    }
    *last = Some(now);
    true
}

/// Whether a window-control message is destructive (audit F10): only
/// `update:install` and the two close spellings. Pure so the classification
/// is unit-testable without the COM handler.
fn is_destructive(msg: &str) -> bool {
    matches!(
        msg,
        "everglow-window:update:install" | "everglow-window:close" | "everglow-window:menu:close"
    )
}

/// Audit follow-up (F1): `menu:adblock` and `settings:open-logs` get their
/// own cooldown slot, separate from `LAST_DESTRUCTIVE`. They are
/// heavyweight page dispatches — an accepted `menu:adblock` flips every
/// layer and reloads the page (extension `set_enabled` success path),
/// an accepted `open-logs` spawns a thread and launches Explorer — so a
/// compromised or XSS'd first-party script looping either must be
/// bounded like install/close. Sharing the destructive slot instead
/// would let an adblock click suppress a close (or an install) landing
/// inside the same 750 ms — the exact cross-action starvation the
/// settings slot was split to avoid (see `SETTINGS_COOLDOWN`). A dropped
/// toggle leaves the checkbox honest (aria-checked is only ever set
/// from the native state sync), and drops are now throttled-logged
/// instead of silent. Same 750 ms
/// window; the E2E Ctrl+Shift+B restore sequence is paced beyond it
/// (`scripts/test-desktop.mjs`).
const HEAVY_COOLDOWN: Duration = Duration::from_millis(750);
static LAST_HEAVY: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();

fn claim_heavy_slot() -> bool {
    claim_cooldown_slot_at(
        LAST_HEAVY.get_or_init(|| Mutex::new(None)),
        Instant::now(),
        HEAVY_COOLDOWN,
    )
}

/// Whether a message is a heavyweight page dispatch that needs the
/// heavy slot (audit follow-up F1): the adblock toggle and the
/// log-folder open. Pure so the classification is unit-testable.
fn is_heavyweight(msg: &str) -> bool {
    matches!(
        msg,
        "everglow-window:menu:adblock" | "everglow-window:settings:open-logs"
    )
}

/// Audit follow-up F3: settings toggles carry a cooldown. The 750 ms
/// destructive cooldown cannot gate them: the frontend fires settings on
/// `change` events, so a shared slot would drop legitimate flows that
/// arrive inside a destructive action's window. Bind the spam case, which
/// is a tight message loop at sub-millisecond spacing, not human-paced
/// clicks: a 2 ms window still caps the fsync flood at ~500/s while never
/// dropping a real interaction (even a synthetic CDP click followed
/// immediately by another).
///
/// `state` syncs are deliberately NOT throttled here. The mount-time sync
/// is load-bearing: it is the only source of persisted preferences for
/// the titlebar checkboxes, and dropping it (even a 1 ms race against a
/// second sync on a loaded runner) leaves the HTML default in place
/// until the next sync — the line-750 native-suite failure. A `state`
/// message carries no fsync and no side effect beyond one JSON build +
/// eval, so the flood it invites is bounded by the UI thread itself;
/// the settings fsync flood needed the gate, the sync does not.
const SETTINGS_COOLDOWN: Duration = Duration::from_millis(2);
/// One slot per setting kind (titlebar / layout / always-on-top /
/// hardware-acceleration — see `settings_toggle_kind`), so two *distinct*
/// toggles landing inside the same 2 ms window never drop each other; the
/// window still bounds same-kind spam. Indexing is via the kind function
/// below, which is the single source of truth for the mapping.
static LAST_SETTINGS_TOGGLES: [Mutex<Option<Instant>>; 4] = [
    Mutex::new(None),
    Mutex::new(None),
    Mutex::new(None),
    Mutex::new(None),
];

fn claim_settings_slot(kind: usize) -> bool {
    claim_cooldown_slot_at(
        &LAST_SETTINGS_TOGGLES[kind],
        Instant::now(),
        SETTINGS_COOLDOWN,
    )
}

fn claim_cooldown_slot_at(last: &Mutex<Option<Instant>>, now: Instant, cooldown: Duration) -> bool {
    let mut last = last.lock().unwrap_or_else(|error| error.into_inner());
    if last.is_some_and(|t| now.duration_since(t) < cooldown) {
        return false;
    }
    *last = Some(now);
    true
}

/// Which settings toggle a message is (audit follow-up F3): the four IPC
/// spellings that reach `DesktopState::toggle` and its fsync write, mapped
/// to their per-kind cooldown slot index. `None` for everything else.
/// Pure so the classification is unit-testable without the COM handler.
fn settings_toggle_kind(msg: &str) -> Option<usize> {
    match msg {
        "everglow-window:settings:titlebar" => Some(0),
        "everglow-window:settings:layout" => Some(1),
        "everglow-window:settings:always-on-top" => Some(2),
        "everglow-window:settings:hardware-acceleration" => Some(3),
        _ => None,
    }
}

#[cfg(test)]
fn is_settings_toggle(msg: &str) -> bool {
    settings_toggle_kind(msg).is_some()
}

const ZOOM_STEPS: [f64; 13] = [
    0.5, 0.67, 0.75, 0.8, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0, 3.0, 5.0,
];

fn next_zoom(current: f64, zoom_in: bool) -> f64 {
    if zoom_in {
        ZOOM_STEPS
            .iter()
            .find(|step| **step > current + 0.001)
            .copied()
            .unwrap_or(*ZOOM_STEPS.last().unwrap())
    } else {
        ZOOM_STEPS
            .iter()
            .rev()
            .find(|step| **step < current - 0.001)
            .copied()
            .unwrap_or(ZOOM_STEPS[0])
    }
}

/// `Some(true)` zooms in one step, `Some(false)` out, `None` resets to 100%.
/// Controller zoom scales the whole webview, which also scales the title bar;
/// that matches browser zoom expectations closely enough for a video site.
pub fn adjust_zoom<R: tauri::Runtime>(window: &WebviewWindow<R>, step: Option<bool>) {
    // Audit L-1: this was the last unlogged with_webview site. A gone
    // webview mid-gesture silently no-ops; route it through the throttled
    // logger like every sibling site.
    if let Err(error) = window.with_webview(move |view| unsafe {
        if let Err(error) = (|| -> windows::core::Result<()> {
            let controller = view.controller();
            let target = match step {
                Some(zoom_in) => {
                    let mut current = 1.0;
                    controller.ZoomFactor(&mut current)?;
                    next_zoom(current, zoom_in)
                }
                None => 1.0,
            };
            controller.SetZoomFactor(target)
        })() {
            log_error!("Zoom: {error}");
        }
    }) {
        crate::diagnostics::log_eval_failure("zoom with_webview", &error);
    }
}

pub fn set_title<R: tauri::Runtime>(window: &WebviewWindow<R>, title: &str) -> tauri::Result<()> {
    window.set_title(title)?;
    sync_window(window)
}

pub fn sync_window<R: tauri::Runtime>(window: &WebviewWindow<R>) -> tauri::Result<()> {
    let fullscreen = window.is_fullscreen()?;
    let maximized = window.is_maximized()?;
    let title = window.title()?;
    let blocker = window.state::<Arc<crate::blocker::Blocker>>();
    let adblock = blocker.enabled.load(Ordering::Relaxed);
    let stats = serde_json::json!({
        "blocked": blocker.lifetime_blocked(),
        "popups": blocker.lifetime_popups(),
    });
    let desktop_state = window.state::<Arc<crate::desktop::DesktopState>>();
    let preferences = desktop_state.preferences();
    let update = window.state::<crate::updater::UpdateState>().status();
    // Snapshot the top-edge mirror with its sequence (audit follow-up):
    // the snapshot is taken before the eval below, so a payload built
    // just before a watcher flip can arrive after the newer top-edge
    // event; the JS side ignores payloads whose sequence is older than
    // the newest top-edge state it has applied.
    let (top_edge, top_edge_seq) = desktop_state.top_edge_snapshot();
    let state = serde_json::json!({
        "fullscreen": fullscreen,
        "maximized": maximized,
        "title": title,
        "adblock": adblock,
        "stats": stats,
        "preferences": preferences,
        "update": update,
        // Audit M-1: a session-long fail-open must survive any window sync.
        "inspectionFailed": crate::INSPECTION_FAILED.load(Ordering::Acquire),
        // Audit follow-up: a top-edge flip dispatched before the titlebar
        // script mounted is dropped, so the watcher mirrors its state (with
        // a sequence) here for mount-time reconciliation.
        "topEdge": top_edge,
        "topEdgeSeq": top_edge_seq,
    });
    window.eval(format!(
        "window.dispatchEvent(new CustomEvent('everglow-window-state', {{detail:{state}}}))"
    ))
}

/// Audit F13 (documented, not removed): the top-edge watcher polls the
/// cursor position for the process lifetime (80 ms near / 500 ms far, with
/// the stationary-cursor stretch and a parked 2 s poll). Replacing this with
/// a `WM_MOUSEMOVE` hook/subclass is the cleaner long-term design, but it
/// touches the fullscreen subclass path and needs on-device validation of
/// the reveal timing; the poll's cost is bounded (one `GetCursorPos` +
/// Tauri-state lookup per poll) and mitigated. Leave the mechanism, revisit
/// when the watcher is next touched.
pub fn watch_top_edge(window: &WebviewWindow) {
    // Audit L-8: resolve the HWND fresh each poll instead of pinning the
    // startup handle for the process lifetime. If the window is destroyed
    // and the handle recycled, a pinned HWND would keep polling a foreign
    // window; re-resolving from the WebviewWindow we already hold makes a
    // recycled handle at worst read as the same (gone) window.
    if window.hwnd().is_err() {
        return;
    }
    let window = window.clone();
    // Fallible spawn (audit follow-up F1): a refused thread degrades to
    // "no top-edge reveal" instead of panicking setup / aborting release.
    if let Err(err) = std::thread::Builder::new()
        .name("everglow-top-edge".into())
        .spawn(move || {
        let mut was_at_edge = false;
        let mut consecutive_failures: u32 = 0;
        let mut last_cursor: Option<(i32, i32)> = None;
        let mut stationary_since = std::time::Instant::now();
        loop {
            let desktop = window.state::<Arc<crate::desktop::DesktopState>>();
            // Capture the watcher generation before the pointer read:
            // a notify landing between the read and the wait below
            // bumps it past this value, and the wait short-circuits
            // instead of sleeping the full computed wait (audit F5).
            let watcher_seq = desktop.edge_watcher_seq();
            let suppressed = desktop.fullscreen.load(Ordering::Acquire)
                || desktop.always_show_titlebar.load(Ordering::Acquire);
            let Ok(handle) = window.hwnd() else {
                break;
            };
            let Some(reading) = read_pointer(handle, was_at_edge, suppressed) else {
                break;
            };
            if reading.at_edge != was_at_edge {
                let at_edge = reading.at_edge;
                // Store the mirror before the eval (audit follow-up):
                // sync_window snapshots carry this sequence, and storing
                // first means a payload built mid-dispatch can never carry
                // a stale value with a newer sequence. The event detail
                // carries the same sequence for the JS-side ordering.
                let seq = desktop.update_top_edge(at_edge);
                match window.eval(format!(
                    "window.dispatchEvent(new CustomEvent('everglow-top-edge', {{detail:{{atEdge:{at_edge},seq:{seq}}}}}))"
                )) {
                    Ok(()) => {
                        was_at_edge = at_edge;
                        consecutive_failures = 0;
                    }
                    Err(err) => {
                        consecutive_failures += 1;
                        if consecutive_failures == 1 || consecutive_failures.is_multiple_of(20) {
                            log_error!("Top-edge reveal ({consecutive_failures} failures): {err}");
                        }
                        if consecutive_failures >= 100 {
                            // Audit: never give up for the session. The HWND
                            // is re-resolved fresh every poll, so a lingering
                            // HWND with a transiently dead page recovers on
                            // its own — breaking here would permanently
                            // disable the reveal until restart. Reset the
                            // counter and keep polling at the capped backoff;
                            // the HWND-gone paths above remain the only exits.
                            log_error!("Top-edge watcher resetting failure counter after {consecutive_failures} failures (continuing at capped backoff)");
                            consecutive_failures = 1;
                        }
                    }
                }
            }
            // Only a successful eval resets the counter: resetting on any
            // steady reading would make fail→steady→fail alternation defeat
            // both the backoff and the give-up below.
            let backoff = 1u64
                .checked_shl(consecutive_failures.min(10))
                .unwrap_or(1024)
                .min(1024);
            // Stationary-cursor stretch: fast polls only matter while the
            // cursor moves. Once it has been still for a few seconds (the
            // parked-cursor-over-a-maximized-window normal state), slow the
            // cadence down; movement is picked up at the next poll.
            let now = std::time::Instant::now();
            match reading.cursor {
                Some(pos) if Some(pos) == last_cursor => {}
                Some(pos) => {
                    last_cursor = Some(pos);
                    stationary_since = now;
                }
                None => {
                    last_cursor = None;
                    stationary_since = now;
                }
            }
            let stationary = now.duration_since(stationary_since) >= STATIONARY_STRETCH;
            let base_wait = choose_poll(&reading, stationary);
            // Audit L-4: cap the total wait before the backoff multiplier
            // can park the watcher (~34 min at PARKED_POLL × 1024).
            let wait = (base_wait * backoff as u32).min(std::time::Duration::from_secs(5));
            desktop.wait_edge_watcher(wait, watcher_seq);
        }
        })
    {
        log_error!("Spawn top-edge watcher thread: {err}");
    }
}

pub fn install(
    view: &tauri::webview::PlatformWebview,
    window: WebviewWindow,
    controls: Controls,
    verify: bool,
) -> windows::core::Result<()> {
    unsafe {
        let core = view.controller().CoreWebView2()?;
        let mut token = 0;
        // Only main-document messages from the app origin reach window controls.
        core.add_WebMessageReceived(
            &WebMessageReceivedEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else { return Ok(()) };
                let mut source = PWSTR::null();
                // Audit L-4: a transient COM failure here must not surface
                // as an unlogged handler error — log and drop the message.
                if let Err(err) = args.Source(&mut source) {
                    log_error!("Window-control message source: {err}");
                    return Ok(());
                }
                let source = take_pwstr(source);
                if !trusted(&source, verify) {
                    return Ok(());
                }
                let mut message = PWSTR::null();
                if let Err(err) = args.TryGetWebMessageAsString(&mut message) {
                    // The protocol is string-only by design, but a
                    // frontend change sending objects would otherwise
                    // fail invisibly. Throttled like every other
                    // best-effort eval failure.
                    crate::diagnostics::log_eval_failure(
                        "window-control non-string message",
                        &err,
                    );
                    return Ok(());
                }
                let msg = take_pwstr(message);
                // Audit F10: bound destructive actions from a compromised
                // first-party script (see module docs). Dropped — a
                // human-paced click is never inside the 750 ms window —
                // but resync the update dialog first: the page already
                // transitioned optimistically on click, so a silent drop
                // would stick it on "Installing…" with no buttons.
                if is_destructive(&msg) && !claim_destructive_slot() {
                    // Audit D3: a dropped destructive message is otherwise
                    // silent — record it (throttled, so even a spam loop
                    // writes at most a handful of lines) before resyncing
                    // the update dialog.
                    crate::diagnostics::log_cooldown_drop(&msg);
                    if msg.ends_with(":update:install") {
                        crate::updater::publish_resync(window.app_handle());
                    }
                    return Ok(());
                }
                // Audit follow-up F1 (D3): heavyweight page dispatches
                // (adblock toggle, open-logs) bound on their own slot so
                // they can neither suppress nor be suppressed by a
                // destructive action. Drops are throttled-logged like
                // the destructive path above instead of silently
                // swallowing the click.
                if is_heavyweight(&msg) && !claim_heavy_slot() {
                    crate::diagnostics::log_cooldown_drop(&msg);
                    return Ok(());
                }
                // Audit follow-up F3: bound the fsync-each settings toggles
                // (per-kind slot, so a legitimate flow right after a
                // destructive action is never dropped). The window is
                // milliseconds-tight on purpose (see SETTINGS_COOLDOWN) —
                // it caps a tight spam loop, never a human or synthetic
                // click sequence. `state` syncs stay unthrottled: the
                // mount-time sync is the only source of persisted prefs
                // for the titlebar checkboxes (see SETTINGS_COOLDOWN).
                if let Some(kind) = settings_toggle_kind(&msg) {
                    if !claim_settings_slot(kind) {
                        // Same-kind spam dropped. The checkbox already
                        // flipped natively on the click (the page sends on
                        // `change`), so a silent drop leaves it disagreeing
                        // with persisted prefs until an unrelated sync. Log
                        // (throttled, like the drops above) and resync so
                        // the UI snaps back to native truth, mirroring the
                        // destructive-drop resync.
                        crate::diagnostics::log_cooldown_drop(&msg);
                        if let Err(error) = sync_window(&window) {
                            crate::diagnostics::log_eval_failure(
                                "settings-drop resync",
                                &error,
                            );
                        }
                        return Ok(());
                    }
                }
                let result = match msg.as_str() {
                    "everglow-window:drag" => window.start_dragging(),
                    "everglow-window:state" => sync_window(&window),
                    "everglow-window:settings:titlebar"
                    | "everglow-window:settings:layout"
                    | "everglow-window:settings:always-on-top"
                    | "everglow-window:settings:hardware-acceleration" => {
                        let setting = match msg.as_str() {
                            "everglow-window:settings:titlebar" => crate::desktop::Setting::Titlebar,
                            "everglow-window:settings:layout" => crate::desktop::Setting::Layout,
                            "everglow-window:settings:always-on-top" => {
                                crate::desktop::Setting::AlwaysOnTop
                            }
                            _ => crate::desktop::Setting::HardwareAcceleration,
                        };
                        // Audit F7: `toggle` writes settings with
                        // `sync_all` (write_bytes_atomic) — an fsync on the
                        // UI-thread message handler stalls every settings
                        // click on slow disks / aggressive AV. Run the write
                        // on the blocking pool; the fail-atomic ordering
                        // (write, then assign memory) is preserved inside
                        // `toggle`, and readers never queue behind it. The
                        // follow-ups (set_always_on_top, rollback toggle,
                        // status evals, and the trailing `sync_window`) also
                        // run off the UI thread; only the immediate handler
                        // Result stays synchronous.
                        let desktop_state: Arc<crate::desktop::DesktopState> =
                            window.state::<Arc<crate::desktop::DesktopState>>().inner().clone();
                        let toggle_window = window.clone();
                        tauri::async_runtime::spawn(async move {
                            let toggle_window_inner = toggle_window.clone();
                            // Audit F7: `toggle` returns `Box<dyn Error>`
                            // (not Send) — flatten to String here so the
                            // blocking pool boundary stays Send.
                            let result = tauri::async_runtime::spawn_blocking(move || {
                                desktop_state
                                    .toggle(setting)
                                    .map_err(|err| err.to_string())
                            })
                            .await;
                            match result {
                                Ok(Ok(prefs)) => {
                                    if matches!(setting, crate::desktop::Setting::AlwaysOnTop) {
                                        if let Err(error) =
                                            toggle_window_inner.set_always_on_top(prefs.always_on_top)
                                        {
                                            log_error!("Set always on top: {error}");
                                            // Rollback toggle also fsyncs — run
                                            // it on the blocking pool like the
                                            // primary toggle above (audit F7),
                                            // not inline on this async worker.
                                            let rollback_state: Arc<crate::desktop::DesktopState> =
                                                toggle_window_inner
                                                    .state::<Arc<crate::desktop::DesktopState>>()
                                                    .inner()
                                                    .clone();
                                            let rollback_setting = setting;
                                            let rollback_result =
                                                tauri::async_runtime::spawn_blocking(
                                                    move || {
                                                        rollback_state
                                                            .toggle(rollback_setting)
                                                            .map_err(|err| err.to_string())
                                                    },
                                                )
                                                .await;
                                            if let Err(rollback_error) = rollback_result
                                                .map_err(|err| err.to_string())
                                                .and_then(|result| result)
                                            {
                                                // Prefs now lie about the window
                                                // state (toggle is fail-atomic, so
                                                // the write itself failed); the
                                                // error event below still fires,
                                                // and the log makes the desync
                                                // diagnosable, so record it here.
                                                log_error!("Always-on-top rollback: {rollback_error}");
                                            }
                                            // Audit L-2: previously `let _ =`;
                                            // log throttled so a lost error event
                                            // leaves a trace in desktop.log.
                                            if let Err(error) = toggle_window_inner.eval(
                                                "window.dispatchEvent(new CustomEvent('everglow-settings-error', {detail:'Could not update Always on top. Please try again.'}))",
                                            ) {
                                                crate::diagnostics::log_eval_failure(
                                                    "always-on-top error event",
                                                    &error,
                                                );
                                            }
                                        }
                                    } else if matches!(
                                        setting,
                                        crate::desktop::Setting::HardwareAcceleration
                                    ) {
                                        if let Err(error) = toggle_window_inner.eval(
                                            "window.dispatchEvent(new CustomEvent('everglow-settings-status', {detail:'Restart Everglow to apply hardware acceleration changes.'}))",
                                        ) {
                                            crate::diagnostics::log_eval_failure(
                                                "hardware-acceleration status event",
                                                &error,
                                            );
                                        }
                                    }
                                }
                                Ok(Err(error)) => {
                                    log_error!("Save desktop settings: {error}");
                                    if let Err(eval_error) = toggle_window_inner.eval(
                                        "window.dispatchEvent(new CustomEvent('everglow-settings-error', {detail:'Could not save settings. Please try again.'}))",
                                    ) {
                                        crate::diagnostics::log_eval_failure(
                                            "settings-save error event",
                                            &eval_error,
                                        );
                                    }
                                }
                                Err(error) => {
                                    log_error!("Settings toggle task failed: {error}");
                                }
                            }
                            // sync_window makes several main-thread round-trips
                            // (fullscreen/maximized/title/eval) — run it on the
                            // blocking pool so this async worker never parks on
                            // a main-thread reply (audit follow-up).
                            let sync_window_handle = toggle_window_inner.clone();
                            let sync_result =
                                tauri::async_runtime::spawn_blocking(move || {
                                    sync_window(&sync_window_handle)
                                })
                                .await;
                            match sync_result {
                                Ok(Ok(())) => {}
                                Ok(Err(error)) => {
                                    log_error!("Sync window after settings toggle: {error}");
                                }
                                Err(error) => {
                                    log_error!("Sync window task failed: {error}");
                                }
                            }
                        });
                        Ok(())
                    }
                    "everglow-window:settings:clear-cache" => crate::desktop::clear_cache(&window),
                    "everglow-window:settings:open-logs" => {
                        crate::desktop::open_log_folder(verify);
                        Ok(())
                    }
                    "everglow-window:minimize" => window.minimize(),
                    "everglow-window:maximize" => window.is_maximized().and_then(|maximized| {
                        if maximized {
                            window.unmaximize()
                        } else {
                            window.maximize()
                        }
                    }),
                    "everglow-window:close" | "everglow-window:menu:close" => window.close(),
                    "everglow-window:update:download" | "everglow-window:update:install" => {
                        if !verify {
                            crate::updater::run(window.app_handle(), if msg.ends_with(":install") { "install" } else { "download" });
                        }
                        Ok(())
                    },
                    other if other.starts_with("everglow-window:external:") => {
                        popups::open_external(
                            &other["everglow-window:external:".len()..],
                            &source,
                            &controls.blocker,
                            verify,
                        );
                        Ok(())
                    }
                    other => match other.strip_prefix("everglow-window:menu:").and_then(Action::from_menu_id) {
                        Some(action) => actions::run(&window, &controls, action, verify),
                        None => return Ok(()),
                    },
                };
                if let Err(error) = result {
                    log_error!("Desktop top bar: {error}");
                }
                Ok(())
            })),
            &mut token,
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        choose_poll, claim_cooldown_slot_at, claim_destructive_slot, claim_destructive_slot_at,
        claim_heavy_slot, is_destructive, is_heavyweight, is_settings_toggle, next_zoom, script,
        settings_toggle_kind, trusted, Reading, FAR_POLL, HEAVY_COOLDOWN, NEAR_POLL, PARKED_POLL,
        SETTINGS_COOLDOWN,
    };
    use std::{
        sync::Mutex,
        time::{Duration, Instant},
    };

    #[test]
    fn window_controls_require_the_exact_app_origin() {
        assert!(trusted("https://everglow-1c6db.web.app/#/cinema", false));
        for source in [
            "https://everglow-1c6db.web.app.evil.test/",
            "https://everglow-1c6db.web.app@evil.test/",
            "http://everglow-1c6db.web.app/",
            "https://everglow-1c6db.web.app:444/",
            "http://127.0.0.1:18765/",
            "chrome-extension://example/",
            "not a URL",
        ] {
            assert!(!trusted(source, false), "{source}");
        }
    }

    #[test]
    fn chrome_script_embeds_origins_as_raw_json() {
        // Audit follow-up F8: the origins are now embedded as a raw JSON
        // array literal (`const allowedOrigins = __EVERGLOW_ORIGINS__;`),
        // matching website_bridge.rs. The old single-quoted
        // `JSON.parse('…')` form silently broke the whole titlebar script
        // for any future origin containing `'`, `\`, or a newline.
        let text = script(false);
        assert!(
            text.contains("const allowedOrigins = ["),
            "raw JSON array literal expected"
        );
        assert!(!text.contains("JSON.parse('"), "no JSON.parse('…') form");
        assert!(
            text.contains("https://everglow-1c6db.web.app"),
            "trusted origin present"
        );
    }

    #[test]
    fn poll_choice_parks_only_when_stationary_and_off_window() {
        // Review D1: the stationary-off-window park must actually engage.
        // `read_pointer` reports the cursor position off-window now, so
        // a parked-away cursor reaches `stationary` here; without that
        // report this branch was dead code and the watcher idled at
        // FAR_POLL forever.
        let off_window = Reading {
            at_edge: false,
            over_window: false,
            parked: false,
            cursor: Some((10, 10)),
        };
        let on_window = Reading {
            over_window: true,
            ..Reading {
                at_edge: false,
                over_window: false,
                parked: false,
                cursor: Some((10, 10)),
            }
        };
        let parked = Reading {
            parked: true,
            ..Reading {
                at_edge: false,
                over_window: true,
                parked: false,
                cursor: Some((10, 10)),
            }
        };
        assert_eq!(
            choose_poll(&off_window, true),
            PARKED_POLL,
            "stationary + off-window parks"
        );
        assert_eq!(
            choose_poll(&off_window, false),
            FAR_POLL,
            "moving off-window keeps the approach poll"
        );
        assert_eq!(
            choose_poll(&on_window, true),
            FAR_POLL,
            "stationary on-window stretches to far, not parked"
        );
        assert_eq!(
            choose_poll(&on_window, false),
            NEAR_POLL,
            "moving on-window polls near"
        );
        assert_eq!(
            choose_poll(&parked, false),
            PARKED_POLL,
            "suppressed/iconic always parks"
        );
    }

    #[test]
    fn zoom_steps_move_and_clamp() {
        assert_eq!(next_zoom(1.0, true), 1.1);
        assert_eq!(next_zoom(1.0, false), 0.9);
        assert_eq!(next_zoom(1.05, true), 1.1);
        assert_eq!(next_zoom(5.0, true), 5.0);
        assert_eq!(next_zoom(0.5, false), 0.5);
    }

    #[test]
    fn destructive_messages_are_rate_limited_like_external_handoffs() {
        // Audit F10/D4: cooldown-boundary behaviour via the `_at` seam —
        // first claim wins, a second inside 750 ms is dropped, one at the
        // boundary is allowed again.
        let last = Mutex::new(None);
        let now = Instant::now();
        assert!(claim_destructive_slot_at(&last, now));
        assert!(!claim_destructive_slot_at(&last, now));
        assert!(!claim_destructive_slot_at(
            &last,
            now + Duration::from_millis(700)
        ));
        assert!(claim_destructive_slot_at(
            &last,
            now + Duration::from_millis(800)
        ));
        // Classification: only install + the two close spellings. The
        // heavyweight page dispatches (`menu:adblock`, `open-logs`) are
        // deliberately NOT here — they ride their own slot (D1 below) so
        // an adblock click can never suppress a following close/install.
        assert!(is_destructive("everglow-window:update:install"));
        assert!(is_destructive("everglow-window:close"));
        assert!(is_destructive("everglow-window:menu:close"));
        assert!(!is_destructive("everglow-window:menu:adblock"));
        assert!(!is_destructive("everglow-window:settings:open-logs"));
        assert!(!is_destructive("everglow-window:update:download"));
        assert!(!is_destructive("everglow-window:minimize"));
        assert!(!is_destructive(
            "everglow-window:external:https://example.test/"
        ));
    }

    #[test]
    fn settings_toggles_have_their_own_cooldown() {
        // Audit follow-up F3: the settings cooldown binds the fsync flood
        // without gating `state` syncs (deliberately unthrottled — see
        // SETTINGS_COOLDOWN) or starving the destructive slot. Boundary
        // behaviour mirrors the F10 test.
        let settings_last = Mutex::new(None);
        let now = Instant::now();
        assert!(claim_cooldown_slot_at(
            &settings_last,
            now,
            SETTINGS_COOLDOWN
        ));
        assert!(!claim_cooldown_slot_at(
            &settings_last,
            now,
            SETTINGS_COOLDOWN
        ));
        assert!(!claim_cooldown_slot_at(
            &settings_last,
            now + SETTINGS_COOLDOWN / 2,
            SETTINGS_COOLDOWN
        ));
        assert!(claim_cooldown_slot_at(
            &settings_last,
            now + SETTINGS_COOLDOWN,
            SETTINGS_COOLDOWN
        ));
        // Classification: exactly the four fsync-backed toggle spellings.
        for toggle in [
            "everglow-window:settings:titlebar",
            "everglow-window:settings:layout",
            "everglow-window:settings:always-on-top",
            "everglow-window:settings:hardware-acceleration",
        ] {
            assert!(is_settings_toggle(toggle), "{toggle}");
        }
        assert!(!is_settings_toggle("everglow-window:settings:clear-cache"));
        assert!(!is_settings_toggle("everglow-window:settings:open-logs"));
        assert!(!is_settings_toggle("everglow-window:state"));
        assert!(!is_settings_toggle("everglow-window:close"));
        // Audit: per-kind slots — the four kinds map to distinct slot
        // indices, so a second *distinct* toggle inside the same 2 ms
        // window is never dropped (only same-kind spam is bounded).
        assert_eq!(
            settings_toggle_kind("everglow-window:settings:titlebar"),
            Some(0)
        );
        assert_eq!(
            settings_toggle_kind("everglow-window:settings:layout"),
            Some(1)
        );
        assert_eq!(
            settings_toggle_kind("everglow-window:settings:always-on-top"),
            Some(2)
        );
        assert_eq!(
            settings_toggle_kind("everglow-window:settings:hardware-acceleration"),
            Some(3)
        );
        assert_eq!(settings_toggle_kind("everglow-window:state"), None);
        let kinds = [
            "everglow-window:settings:titlebar",
            "everglow-window:settings:layout",
            "everglow-window:settings:always-on-top",
            "everglow-window:settings:hardware-acceleration",
        ]
        .map(settings_toggle_kind);
        for (i, kind) in kinds.iter().enumerate() {
            for (j, other) in kinds.iter().enumerate() {
                if i != j {
                    assert_ne!(kind, other, "kinds {i} and {j} must not share a slot");
                }
            }
        }
    }

    #[test]
    fn heavyweight_dispatches_have_their_own_slot() {
        // Audit D1: the heavyweight slot is independent of
        // LAST_DESTRUCTIVE, so an adblock claim never suppresses a
        // close/install inside the window (and vice versa) — while two
        // heavyweight claims inside the 750 ms window still drop.
        let heavy_last = Mutex::new(None);
        let destructive_last = Mutex::new(None);
        let now = Instant::now();
        assert!(claim_cooldown_slot_at(&heavy_last, now, HEAVY_COOLDOWN));
        // A heavy claim does not touch the destructive slot.
        assert!(claim_destructive_slot_at(&destructive_last, now));
        // Second heavy claim inside the window drops.
        assert!(!claim_cooldown_slot_at(
            &heavy_last,
            now + Duration::from_millis(500),
            HEAVY_COOLDOWN
        ));
        // ...but the destructive slot is unaffected by the heavy spam:
        // a close at +500 ms is still blocked by its *own* claim above,
        // never by the heavy one. At the boundary both open again.
        assert!(claim_cooldown_slot_at(
            &heavy_last,
            now + HEAVY_COOLDOWN,
            HEAVY_COOLDOWN
        ));
        // Classification: exactly the two heavyweight spellings.
        assert!(is_heavyweight("everglow-window:menu:adblock"));
        assert!(is_heavyweight("everglow-window:settings:open-logs"));
        assert!(!is_heavyweight("everglow-window:close"));
        assert!(!is_heavyweight("everglow-window:update:install"));
        assert!(!is_heavyweight("everglow-window:settings:clear-cache"));
        assert!(!is_heavyweight("everglow-window:state"));
        // No overlap between the two classifications.
        for msg in [
            "everglow-window:update:install",
            "everglow-window:close",
            "everglow-window:menu:close",
            "everglow-window:menu:adblock",
            "everglow-window:settings:open-logs",
        ] {
            assert!(
                is_destructive(msg) != is_heavyweight(msg),
                "{msg} must be in exactly one slot"
            );
        }
        // The production wrappers must point at distinct statics (D7):
        // claiming through either must not consume the other. These
        // statics are process-wide, but no other test claims them, so a
        // first claim here succeeds wherever the suite runs.
        assert!(claim_heavy_slot());
        assert!(claim_destructive_slot());
    }
}
