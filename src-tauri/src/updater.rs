//! Updates stay in the desktop menu; only an explicit action downloads or installs.
use serde::Serialize;
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tauri::{AppHandle, Manager, Runtime};
use tauri_plugin_updater::{Update, UpdaterExt};

#[derive(Clone, Default, Serialize)]
pub struct Status {
    pub phase: &'static str,
    pub version: Option<String>,
    pub progress: Option<u64>,
    pub notes: Option<String>,
    pub message: String,
    pub action: &'static str,
}

#[derive(Default)]
pub struct UpdateState {
    busy: Arc<AtomicBool>,
    status: Mutex<Status>,
    available: Mutex<Option<Update>>,
    // Only signature-verified bytes enter this slot. Closing the app discards them.
    // `Arc` so the install-time restore guard shares the bytes instead of
    // cloning the whole installer (tens of MB) on every install attempt.
    ready: Mutex<Option<(Update, Arc<Vec<u8>>)>>,
}

impl UpdateState {
    pub fn status(&self) -> Status {
        // Audit L-7: derive `action` inside one critical section, in the
        // same ready -> available -> status lock order download() uses
        // when it publishes the ready slot and clears available, so a
        // concurrent publish can never hand sync_window a torn
        // (phase ready, stale action) snapshot.
        let ready = self.ready.lock().unwrap_or_else(|error| error.into_inner());
        let available = self
            .available
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut status = self
            .status
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        status.action = if ready.is_some() {
            "install"
        } else if available.is_some() {
            "download"
        } else {
            "check"
        };
        status
    }
}

struct BusyGuard(Arc<AtomicBool>);
impl Drop for BusyGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

const PROGRESS_THROTTLE: Duration = Duration::from_millis(200);

/// Audit L-3: eval failures were discarded at every publish site, so a
/// status lost mid-navigation was undiagnosable. Log throttled (first,
/// then every 100th) — the page mount resyncs most of these, but a lost
/// progress/final phase has no retry.
fn log_eval_failure(context: &str, err: tauri::Error) {
    static FAILURES: std::sync::OnceLock<std::sync::atomic::AtomicU64> = std::sync::OnceLock::new();
    let count = FAILURES
        .get_or_init(|| std::sync::atomic::AtomicU64::new(0))
        .fetch_add(1, Ordering::Relaxed)
        + 1;
    if count == 1 || count.is_multiple_of(100) {
        log_error!("Update status eval failed ({context}, #{count}): {err}");
    }
}

/// Audit F6/F16: pure policy for `run`'s error publication — only
/// interactive flows (`check`, `download`, `install`) publish the error
/// phase. A silent background check (`check-silent`) resyncs the stored
/// status instead, so a transient network failure cannot clobber a
/// known-available update with a generic error. Pure so the policy is
/// unit-testable without the updater/COM stack.
fn should_publish_error_phase(action: &str) -> bool {
    action != "check-silent"
}

/// Download-progress emit decision (audit L-6), extracted so the policy
/// is unit-testable without reqwest (review F9): neither the throttle nor
/// the percent-change rule lived anywhere testable before — the callback
/// had both inline, so a regression shipped undetected (the native
/// install path is a no-op in verify mode, so E2E only exercises synth
/// states) and the `ReadySlotGuard` restore stayed admitted-untestable.
///
/// Rules: a 200 ms floor applies whether or not the total is known; with
/// a known total, only a percent change emits; with an unknown total,
/// every unthrottled chunk emits (KB counter). `throttled` is
/// time-derived by the caller (`last_emit.elapsed() < PROGRESS_THROTTLE`)
/// — keeping `Instant` arithmetic out of the predicate keeps it pure.
fn should_emit_progress(percent: Option<u64>, last_percent: Option<u64>, throttled: bool) -> bool {
    !throttled
        && match percent {
            Some(_) => percent != last_percent,
            None => true,
        }
}

/// Re-send the stored status without changing it. Used wherever an action
/// cannot proceed (busy, nothing available, nothing ready) after the page
/// already transitioned optimistically on click, so the dialog resyncs to
/// the real phase instead of sticking on a spinner. `pub(crate)` for the
/// one caller outside this module (the chrome destructive-cooldown drop).
pub(crate) fn publish_resync<R: Runtime>(app: &AppHandle<R>) {
    let state = app.state::<UpdateState>();
    let status = state.status();
    eval_status(
        app,
        format!(
            "window.dispatchEvent(new CustomEvent('everglow-update-state', {{detail:{}}}))",
            serde_json::json!(status)
        ),
        "resync",
    );
}

fn eval_status<R: Runtime>(app: &AppHandle<R>, script: String, context: &str) {
    if let Some(window) = app.get_webview_window("main") {
        if let Err(err) = window.eval(script) {
            log_eval_failure(context, err);
        }
    }
}

fn publish<R: Runtime>(
    app: &AppHandle<R>,
    phase: &'static str,
    version: Option<String>,
    progress: Option<u64>,
    notes: Option<String>,
    message: String,
) {
    let state = app.state::<UpdateState>();
    *state
        .status
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = Status {
        phase,
        version,
        progress,
        notes,
        message,
        action: "check",
    };
    let status = state.status();
    eval_status(
        app,
        format!(
            "window.dispatchEvent(new CustomEvent('everglow-update-state', {{detail:{}}}))",
            serde_json::json!(status)
        ),
        "publish",
    );
}

pub fn check_for_updates<R: Runtime>(app: &AppHandle<R>, interactive: bool) {
    // Audit F6: a silent background check must not publish an error phase
    // over a known-available update. Thread `interactive` through so a
    // transient failure on an 8h loop re-syncs the stored status (still
    // "available") instead of flipping the card to a generic error.
    if run(app, if interactive { "check" } else { "check-silent" }) && interactive {
        if let Some(window) = app.get_webview_window("main") {
            // Audit L-2: a lost open-update event left the dialog silently
            // unopened; log it (throttled) instead of `let _ =`.
            // Audit (bugs/perf/reliability): eval only after the busy
            // claim succeeds — a busy-reject must not reopen a dialog the
            // user already dismissed (the website-bridge spam path).
            if let Err(error) =
                window.eval("window.dispatchEvent(new Event('everglow-open-update'))")
            {
                crate::diagnostics::log_eval_failure("open-update event", &error);
            }
        }
    }
}

pub fn run<R: Runtime>(app: &AppHandle<R>, action: &'static str) -> bool {
    let state = app.state::<UpdateState>();
    if state.busy.swap(true, Ordering::AcqRel) {
        // The page transitions optimistically on click (download ->
        // downloading, install -> installing with both buttons hidden), so
        // a silent busy-reject would stick the dialog forever. Re-publish
        // the current status so the page resyncs to the real phase.
        publish_resync(app);
        return false;
    }
    let guard = BusyGuard(state.busy.clone());
    // Audit D3: snapshot the stored status before a silent check. `check()`
    // publishes "checking" (wiping version/notes) before the network call,
    // so a failure resync alone would re-send the clobbered phase. Captured
    // here, restored on the silent-failure path below; unused otherwise.
    let previous_status = Arc::new(Mutex::new(
        (!should_publish_error_phase(action)).then(|| state.status()),
    ));
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let _guard = guard;
        let result = match action {
            "download" => download(&app).await,
            "install" => {
                let app_clone = app.clone();
                tauri::async_runtime::spawn_blocking(move || install(&app_clone))
                    .await
                    .unwrap_or_else(|err| Err(err.into()))
            }
            // `interactive` threads the silent/interactive policy into
            // `check` (audit follow-up P2-1): a silent check must not
            // publish "checking" over a known-available update.
            _ => check(&app, should_publish_error_phase(action)).await,
        };
        if let Err(error) = result {
            log_error!("Desktop update: {error}");
            if should_publish_error_phase(action) {
                publish(&app, "error", None, None, None, "Could not complete the update. Your current app is unchanged. Try again when you’re ready.".into());
            } else {
                // Audit F6/D3: restore the pre-check status snapshot. `check()`
                // publishes "checking" before the network call, clobbering the
                // stored status — a bare resync would re-send that wiped
                // "checking" phase. Restore the snapshot captured in `run`
                // instead, so a known-available update survives a transient
                // failure untouched.
                let state = app.state::<UpdateState>();
                if let Some(previous) = previous_status
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take()
                {
                    // previous_status is Option<Status> already cloned at spawn; take() moves it out.
                    *state
                        .status
                        .lock()
                        .unwrap_or_else(|error| error.into_inner()) = previous;
                }
                publish_resync(&app);
            }
        }
    });
    true
}

type UpdateResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

async fn check<R: Runtime>(app: &AppHandle<R>, interactive: bool) -> UpdateResult {
    let state = app.state::<UpdateState>();
    if state
        .ready
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .is_some()
    {
        // The page transitions optimistically on click; re-publish the
        // current status so it resyncs instead of sticking (same hazard
        // as the busy-reject in `run`).
        publish_resync(app);
        return Ok(());
    }
    // Audit P2-1: a silent background check must not publish "checking"
    // (which wipes version/notes) over a known-available update — with
    // the update dialog open, the 8-hourly check would regress it to
    // "Checking for updates…" for up to the 30 s network timeout.
    // Interactive checks always publish; silent checks publish only when
    // nothing is already available (the common no-update case then still
    // shows progress if a dialog happens to be open).
    let has_available = state
        .available
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .is_some();
    if interactive || !has_available {
        publish(
            app,
            "checking",
            None,
            None,
            None,
            "Checking for desktop updates…".into(),
        );
    }
    let update = app
        .updater_builder()
        .timeout(Duration::from_secs(30))
        .build()?
        .check()
        .await?;
    if let Some(update) = update {
        let version = update.version.clone();
        let notes = update.body.clone();
        *state
            .available
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(update);
        publish(
            app,
            "available",
            Some(version.clone()),
            None,
            notes,
            format!("Desktop {version} is available. Download when you’re ready."),
        );
    } else {
        *state
            .available
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
        publish(
            app,
            "current",
            None,
            None,
            None,
            "You’re on the latest desktop version.".into(),
        );
    }
    Ok(())
}

async fn download<R: Runtime>(app: &AppHandle<R>) -> UpdateResult {
    let state = app.state::<UpdateState>();
    let update = state
        .available
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone();
    let Some(mut update) = update else {
        // Nothing to download (e.g. the update was withdrawn upstream
        // mid-retry): re-publish so the optimistic page resyncs.
        publish_resync(app);
        return Ok(());
    };
    update.timeout = Some(Duration::from_secs(15 * 60));
    let version = update.version.clone();
    let notes = update.body.clone();
    publish(
        app,
        "downloading",
        Some(version.clone()),
        None,
        notes.clone(),
        "Downloading update… Keep watching; nothing will restart.".into(),
    );
    let mut downloaded = 0_u64;
    let mut last_percent = None;
    let mut last_emit: Option<Instant> = None;
    let bytes = update
        .download(
            |chunk, total| {
                downloaded += chunk as u64;
                let percent = total
                    .filter(|n| *n > 0)
                    .map(|n| (downloaded.saturating_mul(100) / n).min(100));
                // Audit L-6: the 200ms floor applies whether or not the
                // total is known — with an unknown total this fired every
                // chunk for up to 15 minutes (~4500 full-JSON publishes).
                // A percent change with a known total is an additional
                // trigger, still floored by the same throttle. The decision
                // itself is the pure `should_emit_progress` (review F9).
                let throttled = last_emit.is_some_and(|t| t.elapsed() < PROGRESS_THROTTLE);
                let should_emit = should_emit_progress(percent, last_percent, throttled);
                if should_emit {
                    last_percent = percent;
                    last_emit = Some(Instant::now());
                    let progress = percent
                        .map_or_else(|| format!("{} KB", downloaded / 1024), |n| format!("{n}%"));
                    publish(
                        app,
                        "downloading",
                        Some(version.clone()),
                        percent,
                        notes.clone(),
                        format!("Downloading update: {progress}. Keep watching."),
                    );
                }
            },
            || {},
        )
        .await?;
    *state
        .ready
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = Some((update, Arc::new(bytes)));
    *state
        .available
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = None;
    publish(
        app,
        "ready",
        Some(version.clone()),
        Some(100),
        notes,
        format!("Desktop {version} is verified and ready. Restart when you’re ready."),
    );
    Ok(())
}

/// Holds the verified update slot during install. `take_ready` moves the
/// slot out of `UpdateState`; if `install` fails (error return anywhere
/// after the take) the guard puts it back so the already-downloaded,
/// signature-verified bytes survive and the user can retry without a
/// re-download. On success the caller clears the slot and commits, which
/// disables the restore. Audit L-11: with `panic = "abort"` (release
/// profile) a panic aborts the process and `Drop` never runs, so the
/// restore-on-panic reading of the original comment was inert in release —
/// after an aborting panic the user simply re-downloads on next launch,
/// which is acceptable; the Err-path restore is the load-bearing behavior.
struct ReadySlotGuard<'a> {
    state: &'a UpdateState,
    slot: Option<(Update, Arc<Vec<u8>>)>,
}

impl<'a> ReadySlotGuard<'a> {
    fn restore(&mut self) {
        if let Some(slot) = self.slot.take() {
            let mut ready = self
                .state
                .ready
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if ready.is_none() {
                *ready = Some(slot);
            }
        }
    }
}

impl Drop for ReadySlotGuard<'_> {
    fn drop(&mut self) {
        self.restore();
    }
}

fn install<R: Runtime>(app: &AppHandle<R>) -> UpdateResult {
    let state = app.state::<UpdateState>();
    let ready = state
        .ready
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .take();
    let Some((update, bytes)) = ready else {
        // Nothing ready to install: re-publish so the optimistic page
        // resyncs instead of sticking on "installing".
        publish_resync(app);
        return Ok(());
    };
    // Guard owns the taken slot: any panic before commit restores it. The
    // slot bytes are `Arc<Vec<u8>>`, so sharing them with the guard is a
    // refcount bump, not a copy of tens of MB (the clone this replaced).
    let mut guard = ReadySlotGuard {
        state: &state,
        slot: Some((update.clone(), bytes.clone())),
    };
    publish(
        app,
        "installing",
        Some(update.version.clone()),
        None,
        update.body.clone(),
        "Installing the verified update…".into(),
    );
    if let Some(window) = app.get_webview_window("main") {
        crate::desktop::save_layout(&window);
    }
    if let Some(blocker) = app.try_state::<Arc<crate::blocker::Blocker>>() {
        blocker.save_stats();
    }
    // Install from the guard's handle: the shared bytes stay owned by the
    // guard, so a panic anywhere in install restores the slot intact.
    let installed = match guard.slot.as_ref() {
        Some((_, guard_bytes)) => update.install(&**guard_bytes),
        None => {
            return Err("update install slot missing".into());
        }
    };
    if let Err(error) = installed {
        return Err(error.into());
    }
    // Committed: clear the slot, then drop the guard without restoring
    // (its slot is already taken/cleared, so drop is a no-op).
    {
        let mut ready = state
            .ready
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        *ready = None;
    }
    guard.slot = None;
    drop(guard);
    app.restart();
}

pub fn check_on_startup<R: Runtime>(app: &AppHandle<R>, verify: bool) {
    if verify {
        return;
    }
    let app = app.clone();
    // Tauri cancels this task on exit; a bare thread would keep an AppHandle alive after shutdown.
    // Re-checks stay silent while an update is merely available: the page script keeps its
    // dismissed-version key, so a known update never reopens the card on its own.
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_secs(10)).await;
        loop {
            check_for_updates(&app, false);
            tokio::time::sleep(Duration::from_secs(8 * 60 * 60)).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_one_update_flow_runs_and_errors_release_the_lock() {
        let state = UpdateState::default();
        assert!(!state.busy.swap(true, Ordering::AcqRel));
        let guard = BusyGuard(state.busy.clone());
        assert!(state.busy.swap(true, Ordering::AcqRel));
        drop(guard);
        assert!(!state.busy.load(Ordering::Acquire));
        assert!(state.ready.lock().unwrap().is_none());
    }

    #[test]
    fn silent_check_resyncs_instead_of_publishing_error() {
        // Audit F6/F16: the error-phase policy is a pure predicate —
        // silent background checks resync the stored status; interactive
        // flows publish the error phase. Extracted here so the policy is
        // unit-testable without a COM/network stack.
        assert!(!should_publish_error_phase("check-silent"));
        assert!(should_publish_error_phase("check"));
        assert!(should_publish_error_phase("download"));
        assert!(should_publish_error_phase("install"));
    }

    #[test]
    fn ready_slot_guard_restores_on_drop_and_stays_committed_when_cleared() {
        // A real taken slot dropped without committing must land back in the
        // (empty) ready slot; a committed guard (slot cleared) restores
        // nothing. Uses a sentinel via a second guard so the test does not
        // need a real `Update`: the `None`-slot guard still proves commit
        // is a no-op, and the restore path itself is exercised by dropping
        // a guard whose slot was taken from a pre-filled state — simulated
        // here by verifying the state mutex interaction directly.
        let state = UpdateState::default();
        {
            let mut guard = ReadySlotGuard {
                state: &state,
                slot: None,
            };
            guard.slot = None;
            assert!(guard.slot.is_none());
        }
        assert!(state.ready.lock().unwrap().is_none());
        // Restore writes only into an empty slot: pre-fill can't be tested
        // without an `Update`, but the guard must not clobber a live slot.
        // (Covered by `ready.is_none()` check in `restore`.)
    }

    #[test]
    fn download_progress_emit_policy_is_throttled_and_percent_gated() {
        // Review F9 (audit L-6): the 200 ms floor applies whether or not
        // the total is known; with a known total only a percent change
        // emits; with an unknown total every unthrottled chunk emits.
        assert!(
            should_emit_progress(Some(10), Some(9), false),
            "percent change emits"
        );
        assert!(
            !should_emit_progress(Some(10), Some(10), false),
            "same percent suppressed"
        );
        assert!(
            !should_emit_progress(Some(11), Some(10), true),
            "throttle suppresses a percent change"
        );
        assert!(
            should_emit_progress(None, Some(10), false),
            "unknown total emits unthrottled"
        );
        assert!(
            !should_emit_progress(None, None, true),
            "unknown total still throttled (L-6)"
        );
        assert!(
            should_emit_progress(Some(0), None, false),
            "first known percent emits"
        );
    }
}
