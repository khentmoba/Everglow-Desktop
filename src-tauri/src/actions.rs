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
/// layer back when this returns `false` on the synchronous path — the
/// same contract as a failed extension toggle.
fn persist_adblock(window: &WebviewWindow, enabled: bool) -> bool {
    let state = window.app_handle().state::<Arc<desktop::DesktopState>>();
    persist_adblock_inner(&state, enabled)
}

/// Persist the adblock intent (audit B-1/F2): the same fail-atomic
/// bool contract as [`persist_adblock`], over a borrowed state so the
/// off-UI-thread path can clone the `Arc` into the blocking pool like
/// `chrome.rs`'s settings toggles (audit F7). Unit-testable without a
/// COM window; the `toggle` fsync itself is covered by the desktop
/// tests.
fn persist_adblock_inner(state: &desktop::DesktopState, enabled: bool) -> bool {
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

/// The UI half of an adblock rollback, shared by the synchronous path
/// (in `Action::Adblock` below) and the off-thread persist revert: flip
/// the blocker atomic, persist the rollback target (audit B-1 — the
/// persisted preference must follow the rollback or the next relaunch
/// resurrects the failed toggle's intent while disk and memory
/// diverge; best-effort, the next successful toggle re-converges),
/// flip checkmark/title, and send the settings-error event. Runs on
/// whatever thread the caller is on: the synchronous path is the UI
/// thread, the extension-failure hops are the UI thread, and the
/// off-thread revert hops back via `run_on_main_thread` first.
fn rollback_adblock_ui(window: &WebviewWindow, controls: &Controls, previous: bool) {
    controls.blocker.enabled.store(previous, Ordering::Relaxed);
    let _ = persist_adblock(window, previous);
    if let Err(error) = controls.adblock.set_checked(previous) {
        crate::diagnostics::log_eval_failure("adblock rollback checkmark", &error);
    }
    if let Err(error) = chrome::set_title(window, if previous { PROTECTED } else { PAUSED }) {
        crate::diagnostics::log_eval_failure("adblock rollback title", &error);
    }
    if let Err(error) = window.eval(
        "window.dispatchEvent(new CustomEvent('everglow-settings-error', {detail:'Could not update adblock. Please try again.'}))",
    ) {
        crate::diagnostics::log_eval_failure("adblock rollback event", &error);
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
            // The body lives in `rollback_adblock_ui` so the off-thread
            // persist revert below can share it verbatim.
            let rollback = |window: &WebviewWindow, controls: &Controls, previous: bool| {
                rollback_adblock_ui(window, controls, previous);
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
            } else {
                // Audit (bugs/perf/reliability) F2: the persist fsyncs
                // (`write_bytes_atomic` `sync_all`) — run it on the
                // blocking pool like the settings toggles (F7) instead
                // of freezing the UI thread per toggle. On failure the
                // B-1/D2 revert (in `persist_adblock_off_thread`) hops
                // back to the UI thread before touching any layer:
                // `set_enabled` dispatches the COM toggle through the
                // webview proxy and must run there.
                let persist_window = window.clone();
                let persist_controls = controls.clone();
                tauri::async_runtime::spawn(async move {
                    // Clone the state Arc before the hop: it is the only
                    // thing the blocking persist needs, and grabbing it
                    // through the app handle off-thread is fine (state
                    // access is thread-safe) — but resolving it here,
                    // before `run_on_main_thread`, keeps the hop closure
                    // free of app-handle lookups.
                    let state: Arc<desktop::DesktopState> = persist_window
                        .app_handle()
                        .state::<Arc<desktop::DesktopState>>()
                        .inner()
                        .clone();
                    let persist_result = tauri::async_runtime::spawn_blocking(move || {
                        persist_adblock_inner(&state, enabled)
                    })
                    .await;
                    let persisted = match persist_result {
                        Ok(persisted) => persisted,
                        Err(error) => {
                            log_error!("Persist adblock state task failed: {error}");
                            false
                        }
                    };
                    if persisted {
                        return;
                    }
                    // Audit B-1/D2: a failed settings write must not
                    // leave the pause in-memory-only while the next
                    // launch silently re-enables. Revert EVERY layer on
                    // the UI thread, including the extension: the first
                    // `set_enabled` already enqueued `enabled`, so its
                    // async completion would otherwise land `enabled` on
                    // the physical extension while the checkmark/title/
                    // blocker claim `!enabled`. A new-generation
                    // `set_enabled(!enabled)` supersedes the in-flight
                    // toggle (generation gate); its failure path
                    // re-converges the UI to the confirmed extension
                    // state, mirroring the async callback. The revert is
                    // deliberately NOT inside the shared rollback
                    // closure: that closure also runs from the first
                    // toggle's own failure callback, where re-enqueueing
                    // `set_enabled` would recurse into its failure
                    // handler. Audit D4: `set_enabled` fires its failure
                    // callback synchronously on COM/`with_webview`
                    // dispatch failure and still returns Ok, so the
                    // unconditional rollback below would run a second
                    // time (duplicate settings-error event, and in a
                    // triple-fault corner targeting `!enabled` instead
                    // of the confirmed state the callback used). Gate
                    // the sync rollback on the flag the callback sets.
                    let revert_window = persist_window.clone();
                    let revert_controls = persist_controls.clone();
                    // The closure borrows `persist_window` for the sync
                    // rollback arms below, so the hop receiver needs its
                    // own clone (`run_on_main_thread` takes `&self` — the
                    // closure would otherwise move the only handle while
                    // the borrow is still live).
                    let hop_window = persist_window.clone();
                    if let Err(error) = hop_window.run_on_main_thread(move || {
                        let revert_failed_elsewhere =
                            Arc::new(std::sync::atomic::AtomicBool::new(false));
                        let revert_failed_flag = Arc::clone(&revert_failed_elsewhere);
                        let reverted = extension::set_enabled(
                            revert_window.clone(),
                            !enabled,
                            move || {
                                revert_failed_flag.store(true, Ordering::Release);
                                log_error!("Toggle adblock: settings-write revert failed (reverting adblock state)");
                                let previous =
                                    crate::extension::desired_enabled_confirmed();
                                rollback_adblock_ui(
                                    &revert_window,
                                    &revert_controls,
                                    previous,
                                );
                            },
                        );
                        match reverted {
                            Ok(()) => {
                                if !revert_failed_elsewhere.load(Ordering::Acquire) {
                                    rollback_adblock_ui(
                                        &persist_window,
                                        &persist_controls,
                                        !enabled,
                                    );
                                }
                            }
                            Err(error) => {
                                log_error!(
                                    "Toggle adblock: settings-write revert failed: {error}"
                                );
                                rollback_adblock_ui(
                                    &persist_window,
                                    &persist_controls,
                                    !enabled,
                                );
                            }
                        }
                    }) {
                        // The window is gone; the revert is moot. Log
                        // throttled like every sibling hop — never panic
                        // for it.
                        crate::diagnostics::log_eval_failure("adblock persist hop", &error);
                    }
                });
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

#[cfg(test)]
mod tests {
    use super::persist_adblock_inner;
    use crate::desktop::DesktopState;
    use std::path::PathBuf;

    /// Audit B-1/F2: the off-thread persist carries the same bool
    /// contract as the synchronous path this replaced — already-equal
    /// prefs are a no-op success (no toggle, no fsync), a real flip
    /// persists and reports the new value, and a failed write reports
    /// `false` with memory untouched (fail-atomic, so the caller's
    /// revert fires and the next launch cannot resurrect the intent).
    #[test]
    fn persist_adblock_inner_matches_the_sync_contract() {
        let dir =
            std::env::temp_dir().join(format!("everglow-adblock-persist-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("desktop-settings.json");
        let state = DesktopState::load(path.clone());

        // Default is enabled: persisting `true` is already-equal.
        assert!(persist_adblock_inner(&state, true));
        assert!(state.preferences().adblock_enabled);

        // Persisting the pause flips memory and disk together.
        assert!(persist_adblock_inner(&state, false));
        assert!(!state.preferences().adblock_enabled);
        assert!(
            !DesktopState::load(path.clone())
                .preferences()
                .adblock_enabled,
            "pause must survive a reload"
        );

        // Second persist of the same intent is a no-op success.
        assert!(persist_adblock_inner(&state, false));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn persist_adblock_inner_failure_leaves_memory_untouched() {
        // Block the settings path with a regular FILE (the writer's
        // `create_dir_all` on the parent then fails) — same fixture as
        // the desktop fail-atomic tests.
        let dir = std::env::temp_dir().join(format!(
            "everglow-adblock-persist-fail-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let blocker_file = dir.join("blocking-file");
        std::fs::write(&blocker_file, b"x").unwrap();
        let path = blocker_file.join("desktop-settings.json");
        let state = DesktopState::load(path);
        let before = state.preferences();
        assert!(!persist_adblock_inner(&state, false));
        assert_eq!(state.preferences(), before);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn persist_adblock_inner_unknown_path_failure_is_false() {
        // An empty path (a state that was never given a settings file)
        // must report false rather than panicking — the revert path in
        // `Action::Adblock` keys off this bool.
        let state = DesktopState::load(PathBuf::new());
        assert!(!persist_adblock_inner(&state, false));
        assert!(state.preferences().adblock_enabled);
    }
}
