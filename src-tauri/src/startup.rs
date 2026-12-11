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
    NavigationStartingEventHandler, WebMessageReceivedEventHandler,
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
    target: String,
    profile: PathBuf,
    verify: bool,
}

impl StartupState {
    pub fn new(target: String, profile: PathBuf, verify: bool) -> Self {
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
            target,
            profile,
            verify,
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
        let _ = window.eval(format!(
            "window.dispatchEvent(new CustomEvent('everglow-startup-state', {{detail:{}}}))",
            serde_json::json!(status)
        ));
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
    sync(app);
    if let Some(window) = app.get_webview_window("startup") {
        let _ = window.show();
    }
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.hide();
    }
}

pub fn fail(app: &AppHandle, message: &str) {
    *app.state::<StartupState>()
        .status
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = Status {
        phase: "error",
        message: message.into(),
        details: crate::diagnostics::last_error().unwrap_or_default(),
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
    window.navigate(state.target.parse().expect("fixed Everglow URL"))?;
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
            let mut status = state
                .status
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if state.generation.load(Ordering::Acquire) == generation && status.phase == "loading" {
                log_error!("Everglow did not finish loading within 30 seconds");
                *status = Status {
                    phase: "error",
                    message: "Everglow is taking longer than expected. Check your internet connection, then try again.".into(),
                    details: crate::diagnostics::last_error().unwrap_or_default(),
                };
                true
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
                    args.Source(&mut source)?;
                    if !local_source(&take_pwstr(source)) {
                        return Ok(());
                    }
                    let mut message = PWSTR::null();
                    if args.TryGetWebMessageAsString(&mut message).is_err() {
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
            log_error!("Startup controls: {error}");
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
        let tracked_nav_id = Arc::new(AtomicU64::new(0));
        let start_nav_id = Arc::clone(&tracked_nav_id);
        let mut start_token = 0;
        core.add_NavigationStarting(
            &NavigationStartingEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else {
                    return Ok(());
                };
                let mut uri = PWSTR::null();
                args.Uri(&mut uri)?;
                if let Ok(url) = url::Url::parse(&take_pwstr(uri)) {
                    if matches!(url.scheme(), "http" | "https")
                        && crate::blocker::allow_navigation(&url, verify)
                    {
                        let mut nav_id = 0;
                        if args.NavigationId(&mut nav_id).is_ok() {
                            start_nav_id.store(nav_id, Ordering::Release);
                        }
                    }
                }
                Ok(())
            })),
            &mut start_token,
        )?;
        let source_core = core.clone();
        let mut token = 0;
        core.add_NavigationCompleted(&NavigationCompletedEventHandler::create(Box::new(move |_, args| {
            let Some(args) = args else { return Ok(()); };
            let mut nav_id = 0;
            let matched_nav = args.NavigationId(&mut nav_id).is_ok()
                && nav_id != 0
                && nav_id == tracked_nav_id.load(Ordering::Acquire);
            if !matched_nav {
                let mut source = PWSTR::null();
                if let Err(err) = source_core.Source(&mut source) {
                    log_error!("Navigation source: {err}");
                    fail(window.app_handle(), "Could not load Everglow. Check your internet connection, then try again.");
                    return Ok(());
                }
                let Ok(url) = url::Url::parse(&take_pwstr(source)) else { return Ok(()); };
                if !matches!(url.scheme(), "http" | "https") || !crate::blocker::allow_navigation(&url, verify) { return Ok(()); }
            }
            let mut success = BOOL::default();
            if let Err(err) = args.IsSuccess(&mut success) {
                // A COM failure here must not abort the handler silently and
                // strand the user on the startup screen until the watchdog.
                log_error!("Navigation completion check: {err}");
                fail(window.app_handle(), "Could not load Everglow. Check your internet connection, then try again.");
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
                    log_error!("Navigation error status: {err}");
                    fail(window.app_handle(), "Could not load Everglow. Check your internet connection, then try again.");
                    return Ok(());
                }
                if error != COREWEBVIEW2_WEB_ERROR_STATUS_OPERATION_CANCELED {
                    log_error!("Everglow did not load: HTTP {status}, WebView2 error {}", error.0);
                    fail(window.app_handle(), "Could not load Everglow. Check your internet connection, then try again.");
                }
                return Ok(());
            }
            let state = window.state::<StartupState>();
            *state
                .status
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = Status { phase: "ready", message: String::new(), details: String::new() };
            state.generation.fetch_add(1, Ordering::AcqRel);
            if !state.opened.swap(true, Ordering::AcqRel) {
                if let Err(error) = crate::desktop::restore_layout(&window) { log_error!("Restore layout: {error}"); }
                if window.state::<Arc<crate::desktop::DesktopState>>().preferences().always_on_top {
                    if let Err(error) = window.set_always_on_top(true) {
                        log_error!("Restore always on top: {error}");
                    }
                }
            }
            let _ = window.show();
            if let Some(startup) = window.app_handle().get_webview_window("startup") {
                if verify {
                    let _ = startup.hide();
                } else {
                    state.closing_startup.store(true, Ordering::Release);
                    let _ = startup.close();
                }
            }
            Ok(())
        })), &mut token)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::local_source;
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
}
