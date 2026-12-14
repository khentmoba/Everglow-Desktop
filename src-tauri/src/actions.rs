//! One path for menu actions, whether they come from the native menu or the in-page title bar.
use crate::{blocker::Blocker, chrome, desktop, extension, set_fullscreen, updater};
use std::sync::{atomic::Ordering, Arc};
use tauri::{menu::CheckMenuItem, Manager, WebviewWindow, Wry};

const PROTECTED: &str = "Everglow Desktop — protected";
const PAUSED: &str = "Everglow Desktop — adblock paused";

/// Persist the adblock intent to `desktop-settings.json` (audit B-1) so
/// a pause survives relaunch like every other menu toggle. Uses the
/// existing fail-atomic `DesktopState::toggle` write (serialized under
/// `write_lock`, memory untouched on failure) and returns whether the
/// persisted value now equals the intent. Callers roll every in-memory
/// layer back when this returns `false` — the same contract as a failed
/// extension toggle.
fn persist_adblock(window: &WebviewWindow, enabled: bool) -> bool {
    let state = window.app_handle().state::<Arc<desktop::DesktopState>>();
    if state.preferences().adblock_enabled == enabled {
        return true;
    }
    match state.toggle(desktop::Setting::Adblock) {
        Ok(preferences) => preferences.adblock_enabled == enabled,
        Err(error) => {
            log_error!("Persist adblock state: {error}");
            false
        }
    }
}

#[derive(Clone, Copy)]
pub enum Action {
    Home,
    Reload,
    Fullscreen,
    ZoomIn,
    ZoomOut,
    ZoomReset,
    Adblock,
    Status,
    CheckUpdates,
    Settings,
}

impl Action {
    pub fn from_menu_id(id: &str) -> Option<Self> {
        Some(match id {
            "home" => Self::Home,
            "reload" => Self::Reload,
            "fullscreen" => Self::Fullscreen,
            "zoom_in" => Self::ZoomIn,
            "zoom_out" => Self::ZoomOut,
            "zoom_reset" => Self::ZoomReset,
            "adblock" => Self::Adblock,
            "status" => Self::Status,
            "check_updates" => Self::CheckUpdates,
            "settings" => Self::Settings,
            _ => return None,
        })
    }
}

/// Both menus share these, so the checkmark, window title, and blocker state move together.
#[derive(Clone)]
pub struct Controls {
    pub blocker: Arc<Blocker>,
    pub adblock: CheckMenuItem<Wry>,
}

pub fn run(
    window: &WebviewWindow,
    controls: &Controls,
    action: Action,
    verify: bool,
) -> tauri::Result<()> {
    match action {
        // Audit L-5: `home_url()` parses the const once (pinned by tests)
        // instead of re-parsing (and panicking) on this UI-thread path.
        Action::Home => window.navigate(crate::origins::home_url()),
        Action::Reload => window.reload(),
        Action::Fullscreen => window
            .is_fullscreen()
            .and_then(|value| set_fullscreen(window, !value)),
        Action::ZoomIn => {
            chrome::adjust_zoom(window, Some(true));
            Ok(())
        }
        Action::ZoomOut => {
            chrome::adjust_zoom(window, Some(false));
            Ok(())
        }
        Action::ZoomReset => {
            chrome::adjust_zoom(window, None);
            Ok(())
        }
        Action::Adblock => {
            let enabled = !controls.blocker.enabled.load(Ordering::Relaxed);
            controls.blocker.enabled.store(enabled, Ordering::Relaxed);
            // Apply all three layers (checkmark, title, extension), then roll
            // every one back if any step fails, so the user never sees
            // "paused" (or "protected") while another layer disagrees.
            // Rollback target for the synchronous path. The async extension
            // path rolls back to the blocker state it reads at callback
            // time (see below), which under rapid toggles is the extension's
            // confirmed state rather than this toggle's intermediate intent.
            let rollback = |window: &WebviewWindow, controls: &Controls, previous: bool| {
                controls.blocker.enabled.store(previous, Ordering::Relaxed);
                // Audit B-1: the persisted preference must follow the
                // rollback too, or the next relaunch resurrects the
                // failed toggle's intent while disk and memory diverge.
                // Best-effort: a failed persist here is logged by
                // `persist_adblock` and the next successful toggle
                // re-converges; rolling back again would loop.
                let _ = persist_adblock(window, previous);
                // Audit L-2: a failed rollback step otherwise leaves the
                // checkmark/title telling the opposite story with no trace.
                if let Err(error) = controls.adblock.set_checked(previous) {
                    crate::diagnostics::log_eval_failure("adblock rollback checkmark", &error);
                }
                if let Err(error) =
                    chrome::set_title(window, if previous { PROTECTED } else { PAUSED })
                {
                    crate::diagnostics::log_eval_failure("adblock rollback title", &error);
                }
                if let Err(error) = window.eval(
                    "window.dispatchEvent(new CustomEvent('everglow-settings-error', {detail:'Could not update adblock. Please try again.'}))",
                ) {
                    crate::diagnostics::log_eval_failure("adblock rollback event", &error);
                }
            };
            let applied = controls
                .adblock
                .set_checked(enabled)
                .and_then(|()| chrome::set_title(window, if enabled { PROTECTED } else { PAUSED }))
                .and_then(|()| {
                    let window = window.clone();
                    let controls = controls.clone();
                    // The extension layer toggles asynchronously: its failure
                    // (COM/GetBrowserExtensions/Enable) arrives after this
                    // synchronous chain succeeds, so roll back from its
                    // on_error callback on the UI thread. extension::set_enabled
                    // itself restores the process-wide DESIRED_ENABLED intent.
                    extension::set_enabled(window.clone(), enabled, move || {
                        log_error!(
                            "Toggle adblock: extension layer failed (reverting adblock state)"
                        );
                        // extension::set_enabled already restored
                        // DESIRED_ENABLED to the extension's last confirmed
                        // state (EXTENSION_ENABLED); read it back so the UI
                        // mirrors the confirmed layer instead of this
                        // toggle's intermediate intent. Two rapid failed
                        // toggles then converge on the extension's real
                        // state instead of claiming paused while it runs.
                        let previous = crate::extension::desired_enabled_confirmed();
                        rollback(&window, &controls, previous);
                    })
                });
            if let Err(error) = applied {
                log_error!("Toggle adblock: {error}");
                rollback(window, controls, !enabled);
            } else if !persist_adblock(window, enabled) {
                // Audit B-1/D2: a failed settings write must not leave
                // the pause in-memory-only while the next launch
                // silently re-enables. Revert EVERY layer, including the
                // extension: the first `set_enabled` above already
                // enqueued this toggle, so its async completion would
                // otherwise land `enabled` on the physical extension
                // while the checkmark/title/blocker claim `!enabled`.
                // A new-generation `set_enabled(!enabled)` supersedes
                // the in-flight toggle (generation gate), and its
                // failure path re-converges the UI to the confirmed
                // extension state, mirroring the async callback. The
                // revert is deliberately NOT inside the shared rollback
                // closure: that closure also runs from the first
                // toggle's own failure callback, where re-enqueueing
                // `set_enabled` would recurse into its failure handler.
                let revert_window = window.clone();
                let revert_controls = controls.clone();
                // Audit D4 (review nit, triaged ignore; fixed anyway):
                // `set_enabled` fires this callback synchronously on
                // COM/`with_webview` dispatch failure and still returns
                // Ok, so the unconditional rollback below would run a
                // second time (duplicate settings-error event, and in a
                // triple-fault corner targeting `!enabled` instead of
                // the confirmed state the callback used). Gate the sync
                // rollback on the flag the callback sets.
                let revert_failed_elsewhere = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let revert_failed_flag = Arc::clone(&revert_failed_elsewhere);
                let reverted = extension::set_enabled(window.clone(), !enabled, move || {
                    revert_failed_flag.store(true, Ordering::Release);
                    log_error!(
                        "Toggle adblock: settings-write revert failed (reverting adblock state)"
                    );
                    let previous = crate::extension::desired_enabled_confirmed();
                    rollback(&revert_window, &revert_controls, previous);
                });
                match reverted {
                    Ok(()) => {
                        if !revert_failed_elsewhere.load(Ordering::Acquire) {
                            rollback(window, controls, !enabled);
                        }
                    }
                    Err(error) => {
                        log_error!("Toggle adblock: settings-write revert failed: {error}");
                        rollback(window, controls, !enabled);
                    }
                }
            }
            Ok(())
        }
        Action::Status => chrome::set_title(
            window,
            &format!(
                "Everglow Desktop — {} requests blocked · {} popups stopped",
                controls.blocker.lifetime_blocked(),
                controls.blocker.lifetime_popups()
            ),
        ),
        Action::CheckUpdates => {
            if !verify {
                updater::check_for_updates(window.app_handle(), true);
            }
            Ok(())
        }
        Action::Settings => {
            window.eval("window.dispatchEvent(new Event('everglow-open-settings'))")
        }
    }
}
