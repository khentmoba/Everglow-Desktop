use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, OnceLock,
};
use tauri::{Manager, WebviewWindow};
static EXTENSION_ID: OnceLock<String> = OnceLock::new();
static TOGGLE_GENERATION: AtomicU64 = AtomicU64::new(0);
static DESIRED_ENABLED: AtomicBool = AtomicBool::new(true);
use webview2_com::{
    take_pwstr, BrowserExtensionEnableCompletedHandler, Microsoft::Web::WebView2::Win32::*,
    ProfileAddBrowserExtensionCompletedHandler, ProfileGetBrowserExtensionsCompletedHandler,
    WebMessageReceivedEventHandler,
};
use windows::core::{Interface, HSTRING, PWSTR};

fn wait_for_protection(
    core: ICoreWebView2,
    extension: ICoreWebView2BrowserExtension,
    window: WebviewWindow,
) -> windows::core::Result<()> {
    unsafe {
        let mut id = PWSTR::null();
        extension.Id(&mut id)?;
        let ready_url = format!("chrome-extension://{}/desktop-ready.html", take_pwstr(id));
        let expected_source = ready_url.clone();
        let ready_core = core.clone();
        let mut token = 0;
        // Each startup installs one handler, removed after its single-use ready message.
        // `settled` lets the timeout below win exactly once if the ready page never answers.
        let settled = Arc::new(AtomicBool::new(false));
        let settled_handler = Arc::clone(&settled);
        let timeout_app = window.app_handle().clone();
        let handler_token = std::rc::Rc::new(std::cell::Cell::new(0));
        let remove_token = handler_token.clone();
        core.add_WebMessageReceived(
            &WebMessageReceivedEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else {
                    return Ok(());
                };
                let mut source = PWSTR::null();
                args.Source(&mut source)?;
                // No general-purpose IPC: only our local extension's exact ready page is accepted.
                if take_pwstr(source) != expected_source {
                    return Ok(());
                }
                let mut message = PWSTR::null();
                if args.TryGetWebMessageAsString(&mut message).is_ok() {
                    let message = take_pwstr(message);
                    if message == "everglow-desktop-protection-ready" {
                        if settled_handler.swap(true, Ordering::AcqRel) {
                            return Ok(());
                        }
                        if let Err(err) = ready_core.remove_WebMessageReceived(remove_token.get()) {
                            log_error!("Remove protection-ready handler: {err}");
                        }
                        if let Err(err) = crate::startup::connect(&window) {
                            log_error!("Open Everglow: {err}");
                            crate::startup::fail(
                                window.app_handle(),
                                "Could not connect to Everglow. Please retry.",
                            );
                        }
                    } else if let Some(detail) =
                        message.strip_prefix("everglow-desktop-protection-error:")
                    {
                        if settled_handler.swap(true, Ordering::AcqRel) {
                            return Ok(());
                        }
                        if let Err(err) = ready_core.remove_WebMessageReceived(remove_token.get()) {
                            log_error!("Remove protection-ready handler: {err}");
                        }
                        log_error!("Protection ready script failed: {detail}");
                        crate::startup::fail(
                            window.app_handle(),
                            "Could not initialize protection. Please retry.",
                        );
                    }
                }
                Ok(())
            })),
            &mut token,
        )?;
        handler_token.set(token);
        // The generic 30-second startup watchdog remains a backstop, but a protection
        // handshake that never answers gets its own message instead of a silent hang.
        let timeout_settled = Arc::clone(&settled);
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(15)).await;
            if !timeout_settled.swap(true, Ordering::AcqRel) {
                log_error!("Protection did not signal readiness within 15 seconds");
                crate::startup::fail(&timeout_app, "Protection did not start. Please retry.");
            }
        });
        core.Navigate(&HSTRING::from(ready_url))?;
    }
    Ok(())
}

pub fn install(
    view: &tauri::webview::PlatformWebview,
    path: std::path::PathBuf,
    window: WebviewWindow,
) -> windows::core::Result<()> {
    unsafe {
        let core = view.controller().CoreWebView2()?;
        let profile = core
            .cast::<ICoreWebView2_13>()?
            .Profile()?
            .cast::<ICoreWebView2Profile7>()?;
        profile.AddBrowserExtension(
            &HSTRING::from(path.as_path()),
            &ProfileAddBrowserExtensionCompletedHandler::create(Box::new(
                move |result, extension| {
                    if result.is_err() || extension.is_none() {
                        log_error!("Unable to load cosmetic/scriptlet blocker: {result:?}");
                        crate::startup::fail(
                            window.app_handle(),
                            "Could not load protection. Please retry.",
                        );
                        return Ok(());
                    }
                    let extension = extension.expect("checked extension");
                    let init_result = (|| -> windows::core::Result<()> {
                        let mut id = PWSTR::null();
                        extension.Id(&mut id)?;
                        let _ = EXTENSION_ID.set(take_pwstr(id));
                        let ready_extension = extension.clone();
                        let core = core.clone();
                        let enable_window = window.clone();
                        // Pausing protection is session-only: restore BOTH layers on next launch.
                        extension.Enable(
                            true,
                            &BrowserExtensionEnableCompletedHandler::create(Box::new(
                                move |result| {
                                    if let Err(error) = result {
                                        log_error!("Enable protection: {error}");
                                        crate::startup::fail(
                                            enable_window.app_handle(),
                                            "Could not enable protection. Please retry.",
                                        );
                                        return Ok(());
                                    }
                                    if let Err(error) = wait_for_protection(
                                        core.clone(),
                                        ready_extension.clone(),
                                        enable_window.clone(),
                                    ) {
                                        log_error!("Wait for protection: {error}");
                                        crate::startup::fail(
                                            enable_window.app_handle(),
                                            "Could not start protection. Please retry.",
                                        );
                                    }
                                    Ok(())
                                },
                            )),
                        )
                    })();
                    if let Err(error) = init_result {
                        log_error!("Initialize protection extension: {error}");
                        crate::startup::fail(
                            window.app_handle(),
                            "Could not load protection. Please retry.",
                        );
                    }
                    Ok(())
                },
            )),
        )?;
    }
    Ok(())
}

pub fn set_enabled(window: WebviewWindow, enabled: bool) -> tauri::Result<()> {
    DESIRED_ENABLED.store(enabled, Ordering::Release);
    let generation = TOGGLE_GENERATION.fetch_add(1, Ordering::AcqRel) + 1;
    let reload_window = window.clone();
    window.with_webview(move |view| unsafe {
        let result = (|| -> windows::core::Result<()> {
            let core = view.controller().CoreWebView2()?;
            let profile = core
                .cast::<ICoreWebView2_13>()?
                .Profile()?
                .cast::<ICoreWebView2Profile7>()?;
            profile.GetBrowserExtensions(&ProfileGetBrowserExtensionsCompletedHandler::create(
                Box::new(move |result, list| {
                    if TOGGLE_GENERATION.load(Ordering::Acquire) != generation {
                        return Ok(());
                    }
                    let target_enabled = DESIRED_ENABLED.load(Ordering::Acquire);
                    let step = (|| -> windows::core::Result<()> {
                        result?;
                        if let Some(list) = list {
                            let mut count = 0;
                            list.Count(&mut count)?;
                            let mut found = false;
                            for index in 0..count {
                                let extension = list.GetValueAtIndex(index)?;
                                let mut id = PWSTR::null();
                                extension.Id(&mut id)?;
                                if EXTENSION_ID.get() != Some(&take_pwstr(id)) {
                                    continue;
                                }
                                let window = reload_window.clone();
                                extension.Enable(
                                    target_enabled,
                                    &BrowserExtensionEnableCompletedHandler::create(Box::new(
                                        move |result| {
                                            if let Err(err) = result {
                                                log_error!("Toggle extension blocker: {err}");
                                                return Ok(());
                                            }
                                            if TOGGLE_GENERATION.load(Ordering::Acquire)
                                                != generation
                                            {
                                                return Ok(());
                                            }
                                            if let Err(err) = window.reload() {
                                                log_error!("Reload after adblock toggle: {err}");
                                            }
                                            Ok(())
                                        },
                                    )),
                                )?;
                                found = true;
                                break;
                            }
                            if !found {
                                log_error!("Toggle extension blocker: extension is not loaded yet");
                            }
                        }
                        Ok(())
                    })();
                    if let Err(err) = step {
                        log_error!("Toggle extension blocker: {err}");
                    }
                    Ok(())
                }),
            ))?;
            Ok(())
        })();
        if let Err(err) = result {
            log_error!("Toggle extension blocker: {err}");
        }
    })
}
