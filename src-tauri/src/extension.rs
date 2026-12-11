use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, OnceLock,
};
use tauri::{Manager, WebviewWindow};
static EXTENSION_ID: OnceLock<String> = OnceLock::new();

/// Whether `url` belongs to our bundled uBOL extension. The ID is recorded
/// once when the extension finishes loading (before `Enable` and before the
/// ready-page navigation), so navigation is restricted to exactly this
/// extension. Unknown ID means NOT ours: the only legitimate extension
/// navigation (our ready page) strictly follows the ID being set, so any
/// `chrome-extension://` origin seen before that is foreign.
pub fn is_own_extension(url: &url::Url) -> bool {
    extension_matches(url, EXTENSION_ID.get().map(String::as_str))
}

/// Pure core of [`is_own_extension`] so the gate is unit-testable without
/// seeding the process-wide ID. Both the scheme and the host must match once
/// the ID is known (`https://<extension-id>/` must not pass); an unknown ID
/// matches nothing.
fn extension_matches(url: &url::Url, known_id: Option<&str>) -> bool {
    match known_id {
        Some(id) => url.scheme() == "chrome-extension" && url.host_str() == Some(id),
        None => false,
    }
}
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
        // WebMessageReceived removal must happen on the UI thread (the COM
        // objects are !Send), so the async timeout only flips the settled
        // flag and posts the removal back through the window handle.
        let timeout_token = std::sync::Arc::new(std::sync::Mutex::new(None::<i64>));
        let timeout_token_sink = std::sync::Arc::clone(&timeout_token);
        let timeout_window = window.clone();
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
                        // A pause during the handshake disables the extension and
                        // reloads; a ready message that still arrives is treated
                        // the same either way: connect (the native layer already
                        // honors the pause).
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
                        if !DESIRED_ENABLED.load(Ordering::Acquire) {
                            // Paused mid-handshake: the ready page errors because
                            // the reload disabled the extension. Open Everglow
                            // paused instead of showing a bogus failure.
                            if let Err(err) = crate::startup::connect(&window) {
                                log_error!("Open Everglow (extension paused): {err}");
                                crate::startup::fail(
                                    window.app_handle(),
                                    "Could not connect to Everglow. Please retry.",
                                );
                            }
                            return Ok(());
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
        if let Ok(mut slot) = timeout_token_sink.lock() {
            *slot = Some(token);
        }
        // The generic 30-second startup watchdog remains a backstop, but a protection
        // handshake that never answers gets its own message instead of a silent hang.
        let timeout_settled = Arc::clone(&settled);
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(15)).await;
            if !timeout_settled.swap(true, Ordering::AcqRel) {
                // Remove the handler too, or a late ready message is swallowed while the
                // user sits on the error screen and the handler leaks for the launch.
                // COM objects are !Send, so the removal runs on the UI thread via
                // with_webview; only the token (an i64 in an Arc<Mutex>) crosses threads.
                let token = timeout_token
                    .lock()
                    .ok()
                    .and_then(|slot| *slot)
                    .unwrap_or(0);
                let core_for_removal = timeout_window.clone();
                let _ = core_for_removal.with_webview(move |view| {
                    if let Ok(core) = view.controller().CoreWebView2() {
                        if let Err(err) = core.remove_WebMessageReceived(token) {
                            log_error!("Remove protection-ready handler on timeout: {err}");
                        }
                    }
                });
                // Pausing during the handshake disables the extension and reloads,
                // so the ready page will never answer; open Everglow paused
                // rather than failing. `timeout_window` is a WebviewWindow clone
                // moved into this task for exactly this connect.
                if !DESIRED_ENABLED.load(Ordering::Acquire) {
                    if let Err(err) = crate::startup::connect(&timeout_window) {
                        log_error!("Open Everglow (extension paused): {err}");
                        crate::startup::fail(
                            &timeout_app,
                            "Could not connect to Everglow. Please retry.",
                        );
                    }
                    return;
                }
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
                        if DESIRED_ENABLED.load(Ordering::Acquire) {
                            crate::startup::fail(
                                window.app_handle(),
                                "Could not load protection. Please retry.",
                            );
                        } else if let Err(err) = crate::startup::connect(&window) {
                            log_error!("Open Everglow (extension failed while paused): {err}");
                            crate::startup::fail(
                                window.app_handle(),
                                "Could not connect to Everglow. Please retry.",
                            );
                        }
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
                        // Apply any pause the user made before we finished loading; the native
                        // layer already honored it, so enabling unconditionally would desync
                        // the two layers for the whole session.
                        extension.Enable(
                            DESIRED_ENABLED.load(Ordering::Acquire),
                            &BrowserExtensionEnableCompletedHandler::create(Box::new(
                                move |result| {
                                    if let Err(error) = result {
                                        log_error!("Enable protection: {error}");
                                        if DESIRED_ENABLED.load(Ordering::Acquire) {
                                            crate::startup::fail(
                                                enable_window.app_handle(),
                                                "Could not enable protection. Please retry.",
                                            );
                                        } else if let Err(err) =
                                            crate::startup::connect(&enable_window)
                                        {
                                            log_error!("Open Everglow (extension paused, enable failed): {err}");
                                            crate::startup::fail(
                                                enable_window.app_handle(),
                                                "Could not connect to Everglow. Please retry.",
                                            );
                                        }
                                        return Ok(());
                                    }
                                    // A disabled extension never runs its service
                                    // worker, so the ready handshake would time out.
                                    // Pausing during load only needs the native
                                    // layer (already paused) to connect directly.
                                    if !DESIRED_ENABLED.load(Ordering::Acquire) {
                                        if let Err(err) = crate::startup::connect(&enable_window) {
                                            log_error!("Open Everglow (extension paused): {err}");
                                            crate::startup::fail(
                                                enable_window.app_handle(),
                                                "Could not connect to Everglow. Please retry.",
                                            );
                                        }
                                        return Ok(());
                                    }
                                    if let Err(error) = wait_for_protection(
                                        core.clone(),
                                        ready_extension.clone(),
                                        enable_window.clone(),
                                    ) {
                                        log_error!("Wait for protection: {error}");
                                        // A pause landing during the handshake can
                                        // surface as this error; like every sibling
                                        // branch, connect paused instead of failing.
                                        if DESIRED_ENABLED.load(Ordering::Acquire) {
                                            crate::startup::fail(
                                                enable_window.app_handle(),
                                                "Could not start protection. Please retry.",
                                            );
                                        } else if let Err(err) =
                                            crate::startup::connect(&enable_window)
                                        {
                                            log_error!("Open Everglow (extension paused, wait failed): {err}");
                                            crate::startup::fail(
                                                enable_window.app_handle(),
                                                "Could not connect to Everglow. Please retry.",
                                            );
                                        }
                                    }
                                    Ok(())
                                },
                            )),
                        )
                    })();
                    if let Err(error) = init_result {
                        log_error!("Initialize protection extension: {error}");
                        if DESIRED_ENABLED.load(Ordering::Acquire) {
                            crate::startup::fail(
                                window.app_handle(),
                                "Could not load protection. Please retry.",
                            );
                        } else if let Err(err) = crate::startup::connect(&window) {
                            log_error!("Open Everglow (extension paused, init failed): {err}");
                            crate::startup::fail(
                                window.app_handle(),
                                "Could not connect to Everglow. Please retry.",
                            );
                        }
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
                                // Extension still loading (or already gone): the completion
                                // path re-reads DESIRED_ENABLED, so the intent lands then.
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

#[cfg(test)]
mod tests {
    use super::extension_matches;
    use url::Url;

    #[test]
    fn known_extension_id_requires_matching_scheme_and_host() {
        let id = "abcdefghijklmnopabcdefghijklmnop";
        let own = Url::parse(&format!("chrome-extension://{id}/desktop-ready.html")).unwrap();
        assert!(
            extension_matches(&own, Some(id)),
            "own extension page allowed"
        );
        // Same host on a web scheme must not pass the gate.
        let imposter = Url::parse(&format!("https://{id}/")).unwrap();
        assert!(
            !extension_matches(&imposter, Some(id)),
            "https imposter rejected"
        );
        // A different extension is rejected once our ID is known.
        let other =
            Url::parse("chrome-extension://bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb/page.html").unwrap();
        assert!(
            !extension_matches(&other, Some(id)),
            "foreign extension rejected"
        );
    }

    #[test]
    fn unknown_extension_id_matches_nothing() {
        // The ready-page navigation only happens after the ID is set, so an
        // unknown ID must not open the gate to any extension origin.
        let any = Url::parse("chrome-extension://bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb/").unwrap();
        assert!(!extension_matches(&any, None));
        let web = Url::parse("https://example.com/").unwrap();
        assert!(!extension_matches(&web, None));
    }
}
