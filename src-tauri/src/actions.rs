//! One path for menu actions, whether they come from the native menu or the in-page title bar.
use crate::{blocker::Blocker, chrome, desktop, extension, set_fullscreen, updater};
use std::sync::{atomic::Ordering, Arc};
use tauri::{menu::CheckMenuItem, Manager, WebviewWindow, Wry};

const PROTECTED: &str = "Everglow Desktop — protected";
const PAUSED: &str = "Everglow Desktop — adblock paused";

/// Persist the adblock intent to `desktop-settings.json` (audit B-1) so
/// a pause survives relaunch like every other menu toggle. Synchronous
/// set-valued write under `write_lock` (fail-atomic: memory untouched
/// on failure) returning whether the persisted value now equals the
/// intent. Callers roll every in-memory layer back when this returns
/// `false` — the same contract as a failed extension toggle. The
/// off-thread main-toggle path goes through
/// [`persist_adblock_at_generation`] instead (generation-claimed,
/// review D2).
fn persist_adblock(window: &WebviewWindow, enabled: bool) -> bool {
    let state = window.app_handle().state::<Arc<desktop::DesktopState>>();
    match state.set_adblock_enabled(enabled) {
        Ok(preferences) => preferences.adblock_enabled == enabled,
        Err(error) => {
            log_error!("Persist adblock state: {error}");
            false
        }
    }
}

/// Set-valued persist off-thread under a generation claim (review
/// D2/D3): the currency check runs twice — a cheap pre-check here, and
/// the authoritative recheck inside `set_adblock_enabled_at` AFTER
/// acquiring `write_lock` (review D3), so a persist that queued behind
/// a newer intent's write stands down instead of landing last. A stale
/// generation skips the write entirely and reports success (the newer
/// intent's own persist/revert owns the outcome); a current one lands
/// exactly `enabled` — never a flip. Same fail-atomic contract as
/// [`persist_adblock`]: `false` means the write failed and the caller
/// must revert (after rechecking currency — see the `false` branch in
/// `Action::Adblock`).
fn persist_adblock_at_generation(
    state: &desktop::DesktopState,
    enabled: bool,
    generation: u64,
) -> bool {
    if !state.adblock_generation_is_current(generation) {
        return true;
    }
    persist_adblock_inner_at(state, enabled, generation)
}

/// Generation-checked inner (review D3): same bool contract as
/// [`persist_adblock`], but the write is the generation-checked
/// `set_adblock_enabled_at`, whose stale arm returns the CURRENT
/// preferences — so a stale write whose value happens to match the
/// newest intent reports success either way, and a stale write whose
/// value differs also reports success (stood down; the newer intent
/// owns the outcome). Only a genuine write failure reports `false`.
fn persist_adblock_inner_at(state: &desktop::DesktopState, enabled: bool, generation: u64) -> bool {
    match state.set_adblock_enabled_at(enabled, generation) {
        Ok(preferences) => {
            preferences.adblock_enabled == enabled
                || !state.adblock_generation_is_current(generation)
        }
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
    // Review D2/D3: a rollback is a newer intent than any in-flight
    // async persist for the toggle it reverts — claim it so that
    // persist's under-lock recheck fails and it stands down instead of
    // landing its stale value over this rollback. (`set_adblock_enabled`
    // below claims again under the same lock; harmless monotonic bump.)
    let state = window.app_handle().state::<Arc<desktop::DesktopState>>();
    state.claim_adblock_generation();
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
                // B-1/D2 revert below hops back to the UI thread before
                // touching any layer: `set_enabled` dispatches the COM
                // toggle through the webview proxy and must run there.
                // Review D2/D3: the persist carries this toggle's intent
                // generation (owned by `DesktopState`, so the check can
                // re-run under `write_lock`) — a newer toggle or rollback
                // claims the next token, and a stale persist stands down
                // (success, no revert) instead of landing after it.
                let intent_generation = window
                    .app_handle()
                    .state::<Arc<desktop::DesktopState>>()
                    .claim_adblock_generation();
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
                    // Own clone for the closure: `state` is borrowed
                    // again below for the currency recheck (review D3).
                    let persist_state = Arc::clone(&state);
                    let persist_result = tauri::async_runtime::spawn_blocking(move || {
                        persist_adblock_at_generation(&persist_state, enabled, intent_generation)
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
                    // Review D3: a newer toggle/rollback may have
                    // claimed the intent while this persist was in
                    // flight — its revert (or success) owns the outcome
                    // now. Reverting to `!enabled` here would land one
                    // toggle off the newest intent (and the rollback's
                    // generation claim would invalidate the newest
                    // toggle's own in-flight persist). Stand down. This
                    // off-thread recheck only short-circuits the common
                    // case; the authoritative recheck is the first
                    // statement inside the hop closure below, because a
                    // toggle can claim a new generation between this
                    // check and the hop's dispatch on the main thread.
                    if !state.adblock_generation_is_current(intent_generation) {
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
                    // Review D3 (round 3): the authoritative currency
                    // recheck is the FIRST statement inside the hop.
                    // Main-thread serialization makes check-and-effect
                    // atomic against `Action::Adblock`: a toggle queued
                    // before this hop but dispatched after it claims its
                    // generation after the recheck, so the revert stands
                    // down instead of landing one toggle off (and its
                    // rollback claim invalidating the newest toggle's
                    // in-flight persist). The state Arc rides along.
                    let hop_state = Arc::clone(&state);
                    if let Err(error) = hop_window.run_on_main_thread(move || {
                        if !hop_state.adblock_generation_is_current(intent_generation) {
                            return;
                        }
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
    use super::persist_adblock_at_generation;
    use crate::desktop::DesktopState;
    use std::path::PathBuf;
    use std::sync::Mutex;

    /// Set-valued persist over a borrowed state for the sync-contract
    /// tests below (the production sync path is `persist_adblock` over
    /// a window; this is its state-only twin so the bool contract is
    /// testable without a COM window).
    fn persist_adblock_inner(state: &DesktopState, enabled: bool) -> bool {
        match state.set_adblock_enabled(enabled) {
            Ok(preferences) => preferences.adblock_enabled == enabled,
            Err(error) => {
                log_error!("Persist adblock state: {error}");
                false
            }
        }
    }

    /// Review D4: serializes the two generation-claiming tests. The
    /// generation lives on `DesktopState` (per-instance), but the test
    /// harness still runs tests in parallel threads, and each of these
    /// tests asserts currency immediately after its own claim — a
    /// concurrent bump from the sibling test would stale the claim
    /// nondeterministically. Holding this lock for each test's whole
    /// body makes every claim+assert atomic against its sibling.
    static GENERATION_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn lock_generation_tests() -> std::sync::MutexGuard<'static, ()> {
        GENERATION_TEST_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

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

    /// Review D2/D3: the generation-claimed set-valued persist converges
    /// on the newest intent regardless of completion order, and a
    /// stale generation never writes or reverts:
    /// - current generation lands the exact value (idempotent re-land);
    /// - a stale generation reports success and leaves prefs on disk
    ///   untouched (the newer intent's persist owns the outcome);
    /// - a current generation against a blocked path still reports
    ///   `false` (fail-atomic) so the caller's revert fires.
    /// The generation is owned per-`DesktopState`; the sibling
    /// generation test is serialized behind `GENERATION_TEST_LOCK`
    /// (review D4) so parallel harness threads cannot stale each
    /// other's claim between bump and assert.
    #[test]
    fn persist_at_generation_converges_on_newest_intent() {
        let _lock = lock_generation_tests();
        let dir = std::env::temp_dir().join(format!("everglow-adblock-gen-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("desktop-settings.json");
        let state = DesktopState::load(path.clone());

        let gen_pause = state.claim_adblock_generation();
        assert!(state.adblock_generation_is_current(gen_pause));
        assert!(persist_adblock_at_generation(&state, false, gen_pause));
        assert!(!state.preferences().adblock_enabled);

        // A newer intent supersedes gen_pause: its persist stands down
        // (success, no write) even when it carries the opposite value.
        let gen_resume = state.claim_adblock_generation();
        assert!(!state.adblock_generation_is_current(gen_pause));
        assert!(persist_adblock_at_generation(&state, true, gen_pause));
        assert!(
            !state.preferences().adblock_enabled,
            "stale persist must not write"
        );
        assert!(
            !DesktopState::load(path.clone())
                .preferences()
                .adblock_enabled,
            "disk must keep the newest landed intent"
        );

        // The current generation lands its value; re-landing is a no-op.
        assert!(persist_adblock_at_generation(&state, true, gen_resume));
        assert!(state.preferences().adblock_enabled);
        assert!(persist_adblock_at_generation(&state, true, gen_resume));
        assert!(state.preferences().adblock_enabled);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn persist_at_generation_failure_is_false_and_memory_untouched() {
        let _lock = lock_generation_tests();
        let dir =
            std::env::temp_dir().join(format!("everglow-adblock-gen-fail-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let blocker_file = dir.join("blocking-file");
        std::fs::write(&blocker_file, b"x").unwrap();
        let state = DesktopState::load(blocker_file.join("desktop-settings.json"));
        let before = state.preferences();
        let generation = state.claim_adblock_generation();
        assert!(!persist_adblock_at_generation(&state, false, generation));
        assert_eq!(state.preferences(), before);
        let _ = std::fs::remove_dir_all(dir);
    }
}
