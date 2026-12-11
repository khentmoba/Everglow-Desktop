use crate::{
    actions::{self, Action, Controls},
    popups,
};
use std::sync::{atomic::Ordering, Arc};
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
    cursor: Option<(i32, i32)>,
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
            return Some(idle);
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
    crate::origins::allows_origin(&url)
        || (verify
            && url.origin().ascii_serialization()
                == format!("http://127.0.0.1:{}", crate::blocker::verification_port()))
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
    let _ = window.with_webview(move |view| unsafe {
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
    });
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
    let preferences = window
        .state::<Arc<crate::desktop::DesktopState>>()
        .preferences();
    let update = window.state::<crate::updater::UpdateState>().status();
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
    });
    window.eval(format!(
        "window.dispatchEvent(new CustomEvent('everglow-window-state', {{detail:{state}}}))"
    ))
}

pub fn watch_top_edge(window: &WebviewWindow) {
    let Ok(handle) = window.hwnd() else { return };
    let raw = handle.0 as isize;
    let window = window.clone();
    std::thread::spawn(move || {
        let mut was_at_edge = false;
        let mut consecutive_failures: u32 = 0;
        let mut last_cursor: Option<(i32, i32)> = None;
        let mut stationary_since = std::time::Instant::now();
        loop {
            let desktop = window.state::<Arc<crate::desktop::DesktopState>>();
            let suppressed = desktop.fullscreen.load(Ordering::Acquire)
                || desktop.always_show_titlebar.load(Ordering::Acquire);
            let Some(reading) = read_pointer(HWND(raw as *mut _), was_at_edge, suppressed) else {
                break;
            };
            if reading.at_edge != was_at_edge {
                let at_edge = reading.at_edge;
                match window.eval(format!(
                    "window.dispatchEvent(new CustomEvent('everglow-top-edge', {{detail:{at_edge}}}))"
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
                            // The webview is gone while the HWND lingers (or the
                            // HWND was reused): stop instead of logging forever.
                            log_error!("Top-edge watcher giving up after {consecutive_failures} failures");
                            break;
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
            let wait = if reading.parked {
                PARKED_POLL
            } else if stationary || !reading.over_window {
                FAR_POLL
            } else {
                NEAR_POLL
            } * backoff as u32;
            desktop.wait_edge_watcher(wait);
        }
    });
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
                if args.TryGetWebMessageAsString(&mut message).is_err() {
                    return Ok(());
                }
                let msg = take_pwstr(message);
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
                        match window
                            .state::<Arc<crate::desktop::DesktopState>>()
                            .toggle(setting)
                        {
                            Ok(prefs) => {
                                if matches!(setting, crate::desktop::Setting::AlwaysOnTop) {
                                    if let Err(error) =
                                        window.set_always_on_top(prefs.always_on_top)
                                    {
                                        log_error!("Set always on top: {error}");
                                        if let Err(rollback_error) = window
                                            .state::<Arc<crate::desktop::DesktopState>>()
                                            .toggle(setting)
                                        {
                                            // Prefs now lie about the window
                                            // state (toggle is fail-atomic, so
                                            // the write itself failed); the
                                            // error event below still fires,
                                            // and the log makes the desync
                                            // diagnosable, so record it here.
                                            log_error!("Always-on-top rollback: {rollback_error}");
                                        }
                                        let _ = window.eval(
                                            "window.dispatchEvent(new CustomEvent('everglow-settings-error', {detail:'Could not update Always on top. Please try again.'}))",
                                        );
                                    }
                                } else if matches!(
                                    setting,
                                    crate::desktop::Setting::HardwareAcceleration
                                ) {
                                    let _ = window.eval(
                                        "window.dispatchEvent(new CustomEvent('everglow-settings-status', {detail:'Restart Everglow to apply hardware acceleration changes.'}))",
                                    );
                                }
                            }
                            Err(error) => {
                                log_error!("Save desktop settings: {error}");
                                let _ = window.eval(
                                    "window.dispatchEvent(new CustomEvent('everglow-settings-error', {detail:'Could not save settings. Please try again.'}))",
                                );
                            }
                        }
                        sync_window(&window)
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
    use super::{next_zoom, trusted};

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
    fn zoom_steps_move_and_clamp() {
        assert_eq!(next_zoom(1.0, true), 1.1);
        assert_eq!(next_zoom(1.0, false), 0.9);
        assert_eq!(next_zoom(1.05, true), 1.1);
        assert_eq!(next_zoom(5.0, true), 5.0);
        assert_eq!(next_zoom(0.5, false), 0.5);
    }
}
