//! One path for menu actions, whether they come from the native menu or the in-page title bar.
use crate::{blocker::Blocker, chrome, extension, set_fullscreen, updater};
use std::sync::{atomic::Ordering, Arc};
use tauri::{menu::CheckMenuItem, Manager, WebviewWindow, Wry};

const PROTECTED: &str = "Everglow Desktop — protected";
const PAUSED: &str = "Everglow Desktop — adblock paused";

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
