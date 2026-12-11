//! One path for menu actions, whether they come from the native menu or the in-page title bar.
use crate::{
    blocker::{Blocker, HOME},
    chrome, extension, set_fullscreen, updater,
};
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
        Action::Home => window.navigate(HOME.parse().expect("home URL")),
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
            let applied = controls
                .adblock
                .set_checked(enabled)
                .and_then(|()| chrome::set_title(window, if enabled { PROTECTED } else { PAUSED }))
                .and_then(|()| extension::set_enabled(window.clone(), enabled));
            if let Err(error) = applied {
                controls.blocker.enabled.store(!enabled, Ordering::Relaxed);
                let _ = controls.adblock.set_checked(!enabled);
                let _ = chrome::set_title(window, if enabled { PAUSED } else { PROTECTED });
                log_error!("Toggle adblock: {error}");
                let _ = window.eval(
                    "window.dispatchEvent(new CustomEvent('everglow-settings-error', {detail:'Could not update adblock. Please try again.'}))",
                );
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
