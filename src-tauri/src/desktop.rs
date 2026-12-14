use serde::{Deserialize, Serialize};
use std::{
    fs::OpenOptions,
    io::Write,
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc::{sync_channel, Receiver, SyncSender, TrySendError},
        Arc, Condvar, Mutex,
    },
    time::Duration,
};
use tauri::{Manager, WebviewWindow};
use webview2_com::{ClearBrowsingDataCompletedHandler, Microsoft::Web::WebView2::Win32::*};
use windows::{
    core::{w, Interface, HSTRING, PCWSTR},
    Win32::{
        System::Com::{
            CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
        },
        UI::{
            Shell::ShellExecuteW,
            WindowsAndMessaging::{
                GetWindowPlacement, SetWindowPlacement, SW_SHOWMAXIMIZED, SW_SHOWNORMAL,
                WINDOWPLACEMENT, WPF_RESTORETOMAXIMIZED,
            },
        },
    },
};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct Preferences {
    pub always_show_titlebar: bool,
    pub remember_layout: bool,
    pub always_on_top: bool,
    pub hardware_acceleration: bool,
    pub layout: Option<Layout>,
    // Audit B-1: pausing adblock used to be session-only (in-memory
    // atomics defaulted to enabled on every launch), while every other
    // toggle in the same menu persisted immediately. A user who paused
    // because a site was broken relaunched back to "protected" with no
    // warning. Serde-default `true` keeps settings files written before
    // this field existed loading as enabled (and `#{serde(default)}` on
    // the struct + the manual Default below agree).
    pub adblock_enabled: bool,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            always_show_titlebar: false,
            remember_layout: true,
            always_on_top: false,
            hardware_acceleration: true,
            layout: None,
            adblock_enabled: true,
        }
    }
}

#[derive(Clone, Copy)]
pub enum Setting {
    Titlebar,
    Layout,
    AlwaysOnTop,
    HardwareAcceleration,
    /// Retained for the `toggle` match arm and its tests; production
    /// adblock persistence goes through the set-valued
    /// `set_adblock_enabled` (review D2), so no production caller
    /// constructs this variant any more.
    #[allow(dead_code)]
    Adblock,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Layout {
    left: i32,
    top: i32,
    width: u32,
    height: u32,
    maximized: bool,
}

pub struct DesktopState {
    path: PathBuf,
    preferences: Mutex<Preferences>,
    // Serializes settings file writes against each other (never held with
    // `preferences`): writers take it, snapshot under `preferences`, unlock
    // `preferences`, write, then re-lock and assign. Without it two writers
    // could interleave unlocked writes and leave disk/memory diverged.
    write_lock: Mutex<()>,
    edge_wake: (Mutex<()>, Condvar),
    /// Lost-wakeup guard for the watcher (audit): `notify_all` with no
    /// waiter is a no-op, so a notify landing between the watcher's
    /// pointer read and its wait would sleep the full computed wait
    /// (up to the 5 s cap). Bumped on every notify *before* the
    /// `notify_all`. The watcher captures the generation *before*
    /// reading the pointer, and `wait_edge_watcher` short-circuits
    /// when the generation has moved since that capture — the input
    /// to the read is stale, so the next loop iteration must re-read
    /// instead of sleeping.
    edge_wake_seq: AtomicU64,
    pub cache_busy: std::sync::atomic::AtomicBool,
    /// Audit M-4: bumped per clear; the 30s watchdog only resets the busy
    /// flag when its generation still owns the slot (a completion that
    /// landed first bumps it too, so the watchdog never races a success).
    cache_generation: AtomicU64,
    pub fullscreen_transition: std::sync::atomic::AtomicBool,
    pub fullscreen: std::sync::atomic::AtomicBool,
    pub always_show_titlebar: std::sync::atomic::AtomicBool,
    /// Watcher's last dispatched top-edge state (audit follow-up): mirrored
    /// here so a `sync_window` payload can reconcile a page that mounted
    /// after the edge flip was already dispatched into the void. Paired
    /// with `top_edge_seq` under one lock so a snapshot can never mix a
    /// stale value with a newer sequence (or vice versa).
    top_edge: Mutex<(bool, u64)>,
    /// Review D3: newest adblock intent token, owned by `DesktopState`
    /// so the generation check can run under `write_lock` — a persist
    /// that claimed currency before queueing for the lock rechecks
    /// here and stands down instead of landing last. Bumped by every
    /// `Action::Adblock` and every adblock rollback (see `actions`);
    /// the sync rollback persist claims the newest token the same way,
    /// so no writer can land behind a newer intent's back.
    pub adblock_generation: AtomicU64,
}

/// Settings are a few KB of JSON; refuse a corrupt/stray huge file instead
/// of allocating for it whole at startup (same policy as the blocker cache).
const MAX_SETTINGS_BYTES: u64 = 1024 * 1024;

impl DesktopState {
    pub fn load(path: PathBuf) -> Self {
        let preferences: Preferences = match crate::blocker::read_capped(&path, MAX_SETTINGS_BYTES)
        {
            Some(bytes) => match serde_json::from_slice(&bytes) {
                Ok(preferences) => preferences,
                Err(err) => {
                    log_error!("Desktop settings unreadable; using defaults: {err}");
                    Preferences::default()
                }
            },
            None => Preferences::default(),
        };
        let always_show_titlebar = preferences.always_show_titlebar;
        Self {
            path,
            preferences: Mutex::new(preferences),
            write_lock: Mutex::new(()),
            edge_wake: (Mutex::new(()), Condvar::new()),
            edge_wake_seq: AtomicU64::new(0),
            cache_busy: false.into(),
            cache_generation: AtomicU64::new(0),
            fullscreen_transition: false.into(),
            fullscreen: false.into(),
            always_show_titlebar: always_show_titlebar.into(),
            top_edge: Mutex::new((false, 0)),
            adblock_generation: AtomicU64::new(0),
        }
    }

    /// Store the watcher's new top-edge state and return its sequence
    /// (audit follow-up): the watcher calls this *before* dispatching the
    /// `everglow-top-edge` event, so any `sync_window` payload built
    /// mid-dispatch already carries the newer (value, sequence) pair and
    /// can never overwrite newer watcher state on the JS side. The
    /// sequence is monotonic per flip; the JS side ignores payloads older
    /// than the newest top-edge state it has applied.
    pub fn update_top_edge(&self, at_edge: bool) -> u64 {
        let mut mirror = self
            .top_edge
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        mirror.0 = at_edge;
        mirror.1 += 1;
        mirror.1
    }

    /// Consistent (value, sequence) snapshot for `sync_window` payloads.
    pub fn top_edge_snapshot(&self) -> (bool, u64) {
        *self
            .top_edge
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    pub fn notify_edge_watcher(&self) {
        let _guard = self
            .edge_wake
            .0
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        // Bump while holding the mutex the waiter re-checks under, so
        // bump-vs-wait is serialized: either the bump lands before the
        // re-check (the waiter sees the newer generation and returns
        // immediately) or after the wait releases the mutex (the
        // `notify_all` wakes it). No wakeup is lost.
        self.edge_wake_seq.fetch_add(1, Ordering::AcqRel);
        self.edge_wake.1.notify_all();
    }

    /// Current watcher generation, for `wait_edge_watcher`'s
    /// lost-wakeup guard. Callers capture this *before* reading the
    /// pointer (see `edge_wake_seq`) and pass it to the wait.
    pub fn edge_watcher_seq(&self) -> u64 {
        self.edge_wake_seq.load(Ordering::Acquire)
    }

    pub fn wait_edge_watcher(&self, timeout: Duration, captured_seq: u64) {
        let guard = self
            .edge_wake
            .0
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        // A notify that already landed since the caller's pointer read
        // had no waiter to wake — and its info is worthless to this
        // iteration: the read predates it. Return at once so the
        // watcher re-reads the pointer on the next iteration instead
        // of sleeping the full computed wait (up to the 5 s cap).
        if self.edge_wake_seq.load(Ordering::Acquire) != captured_seq {
            return;
        }
        let _ = self.edge_wake.1.wait_timeout(guard, timeout);
    }

    pub fn preferences(&self) -> Preferences {
        self.preferences
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn write(&self, preferences: &Preferences) -> Result<(), Box<dyn std::error::Error>> {
        // Audit M-5: delegate to the shared atomic writer, which creates
        // the parent directory first — every other writer does; the
        // hand-rolled version failed every save forever if the dir was
        // deleted mid-session.
        crate::blocker::write_bytes_atomic(&self.path, &serde_json::to_vec_pretty(preferences)?)?;
        Ok(())
    }

    pub fn toggle(&self, setting: Setting) -> Result<Preferences, Box<dyn std::error::Error>> {
        // Serialize file writes: snapshot under `preferences`, drop it, write
        // under `write_lock`, then atomically assign. Readers never queue
        // behind fsync, writers never overwrite each other, and a failed
        // write leaves memory untouched (fail-atomic). While a writer holds
        // `write_lock`, another writer waits here — but only writers ever
        // touch `write_lock`, while UI-path readers only take `preferences`,
        // which is never held across the write.
        let _write_guard = self
            .write_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut next = self.preferences();
        match setting {
            Setting::Titlebar => next.always_show_titlebar = !next.always_show_titlebar,
            Setting::Layout => next.remember_layout = !next.remember_layout,
            Setting::AlwaysOnTop => next.always_on_top = !next.always_on_top,
            Setting::HardwareAcceleration => {
                next.hardware_acceleration = !next.hardware_acceleration;
            }
            Setting::Adblock => next.adblock_enabled = !next.adblock_enabled,
        }
        self.write(&next)?;
        {
            let mut current = self
                .preferences
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            *current = next.clone();
        }
        if matches!(setting, Setting::Titlebar) {
            self.always_show_titlebar.store(
                next.always_show_titlebar,
                std::sync::atomic::Ordering::Release,
            );
        }
        if matches!(setting, Setting::Titlebar) {
            self.notify_edge_watcher();
        }
        Ok(next)
    }

    /// Claim the next adblock intent generation (review D3): bumped by
    /// every `Action::Adblock` and every adblock rollback, so any async
    /// persist carrying an older token can stand down under
    /// `write_lock` instead of landing its (now stale) value last.
    pub fn claim_adblock_generation(&self) -> u64 {
        self.adblock_generation.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Whether `generation` is still the newest adblock intent.
    pub fn adblock_generation_is_current(&self, generation: u64) -> bool {
        self.adblock_generation.load(Ordering::Acquire) == generation
    }

    /// Set `adblock_enabled` to an explicit value (review D2/D3): the
    /// set-valued counterpart of [`Self::toggle`] for the adblock key,
    /// checked and written under the same `write_lock` serialization,
    /// so an unordered off-thread persist can never flip prefs to a
    /// stale intent — landing the same value twice is an idempotent
    /// no-op, and only the fail-atomic write can leave memory behind.
    /// Returns the preferences after the write (unchanged when the
    /// stored value already equals `enabled`).
    pub fn set_adblock_enabled(
        &self,
        enabled: bool,
    ) -> Result<Preferences, Box<dyn std::error::Error>> {
        // The sync path (rollback persist) IS the newest intent by the
        // time it runs on the UI thread: claim a fresh generation so
        // any in-flight async persist for the toggle it reverts stands
        // down under the lock instead of landing over it (review D3).
        let generation = self.claim_adblock_generation();
        self.set_adblock_enabled_at(enabled, generation)
    }

    /// Generation-checked set (review D3): the currency recheck runs
    /// AFTER acquiring `write_lock`, so a persist that claimed currency
    /// before queueing re-validates here — a newer intent that already
    /// landed wins, and this stale write stands down (success, no
    /// write) instead of landing last. Returns the preferences after
    /// the write (unchanged when the stored value already equals
    /// `enabled`, when stale, or when the write failed — the `Err`
    /// arm is the only failure return, fail-atomic).
    pub fn set_adblock_enabled_at(
        &self,
        enabled: bool,
        generation: u64,
    ) -> Result<Preferences, Box<dyn std::error::Error>> {
        let _write_guard = self
            .write_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if !self.adblock_generation_is_current(generation) {
            return Ok(self.preferences());
        }
        let mut next = self.preferences();
        if next.adblock_enabled == enabled {
            return Ok(next);
        }
        next.adblock_enabled = enabled;
        self.write(&next)?;
        {
            let mut current = self
                .preferences
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            *current = next.clone();
        }
        Ok(next)
    }
}

impl Layout {
    fn fit(&self, areas: &[(i32, i32, u32, u32)]) -> Option<Self> {
        let &(left, top, area_width, area_height) = areas
            .iter()
            .filter(|&&(_, _, w, h)| w > 0 && h > 0)
            .find(|&&(x, y, w, h)| {
                i64::from(self.left) < i64::from(x) + i64::from(w)
                    && i64::from(self.left) + i64::from(self.width) > i64::from(x)
                    && i64::from(self.top) < i64::from(y) + i64::from(h)
                    && i64::from(self.top) + i64::from(self.height) > i64::from(y)
            })
            .or_else(|| areas.iter().find(|&&(_, _, w, h)| w > 0 && h > 0))?;
        let width = self.width.max(420).min(area_width);
        let height = self.height.max(600).min(area_height);
        Some(Self {
            left: self
                .left
                .clamp(left, left.saturating_add((area_width - width) as i32)),
            top: self
                .top
                .clamp(top, top.saturating_add((area_height - height) as i32)),
            width,
            height,
            maximized: self.maximized,
        })
    }
}

/// Convert monitor work areas from screen coordinates into Win32 WINDOWPLACEMENT workspace
/// coordinates (which are shifted by the primary monitor's top/left taskbar offset).
fn workspace_areas(
    work_areas: &[(i32, i32, u32, u32)],
    primary_offset: (i32, i32),
) -> Vec<(i32, i32, u32, u32)> {
    work_areas
        .iter()
        .map(|&(x, y, w, h)| {
            (
                x.saturating_sub(primary_offset.0),
                y.saturating_sub(primary_offset.1),
                w,
                h,
            )
        })
        .collect()
}

/// Resolve the HWND (a Tauri UI-thread round-trip) — done *before*
/// `write_lock` so it never happens while holding it (audit S1).
fn resolve_hwnd<R: tauri::Runtime>(
    window: &WebviewWindow<R>,
) -> Result<windows::Win32::Foundation::HWND, Box<dyn std::error::Error>> {
    Ok(window.hwnd()?)
}

/// Read placement from an already-resolved HWND. Pure Win32 — no Tauri
/// marshal — so it is safe to call while holding `write_lock` (audit
/// follow-up F3): re-reading under the lock means the writer that
/// *acquires last* writes the placement as of its acquisition, not as
/// of a stale pre-lock capture.
fn query_layout(
    hwnd: windows::Win32::Foundation::HWND,
) -> Result<Layout, Box<dyn std::error::Error>> {
    let mut placement = WINDOWPLACEMENT {
        length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
        ..Default::default()
    };
    unsafe {
        GetWindowPlacement(hwnd, &mut placement)?;
    }
    let rect = placement.rcNormalPosition;
    Ok(Layout {
        left: rect.left,
        top: rect.top,
        // Audit L-7: a corrupt placement with extreme coords would panic on
        // i32 subtraction overflow (debug); saturating keeps the query total.
        width: rect.right.saturating_sub(rect.left).max(420) as u32,
        height: rect.bottom.saturating_sub(rect.top).max(600) as u32,
        maximized: placement.showCmd == SW_SHOWMAXIMIZED.0 as u32
            || placement.flags.0 & WPF_RESTORETOMAXIMIZED.0 != 0,
    })
}

/// Returns whether the layout is persisted (or there was nothing to
/// persist: fullscreen, layout-remembering off, or unchanged). Only a
/// genuine failure (HWND resolve, placement query, or settings write)
/// returns `false`, so the debouncer can leave its generation unsaved
/// and retry on the next quiet period instead of dropping the save
/// silently (audit P2-2).
pub fn save_layout<R: tauri::Runtime>(window: &WebviewWindow<R>) -> bool {
    let state = window.state::<Arc<DesktopState>>();
    if state.fullscreen.load(Ordering::Acquire) {
        return true;
    }
    let remember_layout = state
        .preferences
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .remember_layout;
    if !remember_layout || window.is_fullscreen().unwrap_or(false) {
        return true;
    }
    // Serialize file writes (see DesktopState::write_lock): snapshot under
    // `preferences`, write unlocked, then assign under the same write lock
    // so disk and memory never diverge. Readers still never queue behind fsync.
    // Audit S1: the HWND is resolved BEFORE the lock (a Tauri `hwnd()`
    // round-trip to the UI thread must never happen while holding
    // `write_lock` — a debouncer holding the lock and waiting for the UI
    // thread deadlocks against a close/exit save on the UI thread
    // blocked on the lock without pumping; CI caught exactly that hang).
    // Audit follow-up F3: the placement itself is re-read with raw
    // `GetWindowPlacement(hwnd)` *after* acquiring the lock (pure Win32
    // on the captured handle, no UI-thread marshal, so S1 is not
    // reintroduced) — the pre-lock capture could otherwise land *after*
    // a newer close/exit save that acquired the lock in between,
    // overwriting the truth with a stale position. The preferences
    // check is repeated under the lock for the same reason.
    let hwnd = match resolve_hwnd(window) {
        Ok(hwnd) => hwnd,
        Err(error) => {
            log_error!("Save window layout: {error}");
            return false;
        }
    };
    let _write_guard = state
        .write_lock
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let next_layout = match query_layout(hwnd) {
        Ok(layout) => layout,
        Err(error) => {
            log_error!("Save window layout: {error}");
            return false;
        }
    };
    let next_preferences = {
        let preferences = state
            .preferences
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if !preferences.remember_layout || preferences.layout.as_ref() == Some(&next_layout) {
            return true;
        }
        let mut next = preferences.clone();
        next.layout = Some(next_layout);
        next
    };
    if let Err(error) = state.write(&next_preferences) {
        log_error!("Save window layout: {error}");
        return false;
    }
    {
        let mut preferences = state
            .preferences
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        *preferences = next_preferences;
    }
    true
}

pub fn restore_layout(window: &WebviewWindow) -> Result<(), Box<dyn std::error::Error>> {
    let preferences = window.state::<Arc<DesktopState>>().preferences();
    if !preferences.remember_layout {
        return Ok(());
    }
    let mut monitors = window.available_monitors()?;
    let mut primary_offset = (0, 0);
    // Audit F5: a failed primary-monitor query no longer aborts the whole
    // restore — the monitor list above is still usable. With no primary
    // reported the offset stays (0, 0) and the layout is treated as
    // already in workspace coordinates (the `WINDOWPLACEMENT` basis).
    // Audit D3: log the error (per-launch, plain `log_error!`) instead of
    // silently conflating `Err` with `None` — a degraded restore must be
    // visible in diagnostics, like every sibling failure in this file.
    let primary_monitor = match window.primary_monitor() {
        Ok(primary) => primary,
        Err(err) => {
            log_error!(
                "Primary monitor query failed; restoring layout with workspace offset (0,0): {err}"
            );
            None
        }
    };
    if let Some(primary) = primary_monitor {
        let pos = primary.position();
        let work = primary.work_area().position;
        primary_offset = (work.x.saturating_sub(pos.x), work.y.saturating_sub(pos.y));
        monitors.sort_by_key(|m| m.position() != pos);
    }
    let screen_areas: Vec<_> = monitors
        .iter()
        .map(|m| {
            let area = m.work_area();
            (
                area.position.x,
                area.position.y,
                area.size.width,
                area.size.height,
            )
        })
        .collect();
    let areas = workspace_areas(&screen_areas, primary_offset);
    let Some(layout) = preferences.layout.and_then(|layout| layout.fit(&areas)) else {
        return Ok(());
    };
    let mut placement = WINDOWPLACEMENT {
        length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
        ..Default::default()
    };
    unsafe {
        GetWindowPlacement(window.hwnd()?, &mut placement)?;
        placement.rcNormalPosition.left = layout.left;
        placement.rcNormalPosition.top = layout.top;
        placement.rcNormalPosition.right = layout.left.saturating_add(layout.width as i32);
        placement.rcNormalPosition.bottom = layout.top.saturating_add(layout.height as i32);
        placement.showCmd = if layout.maximized {
            SW_SHOWMAXIMIZED.0
        } else {
            SW_SHOWNORMAL.0
        } as u32;
        SetWindowPlacement(window.hwnd()?, &placement)?;
    }
    Ok(())
}

fn cache_status(window: &WebviewWindow, message: &str) {
    // Audit L-3: log failures (throttled) instead of discarding them — the
    // clear-cache completion status has no retry.
    if let Err(err) = window.eval(format!(
        "window.dispatchEvent(new CustomEvent('everglow-cache-status', {{detail:{}}}))",
        serde_json::json!(message)
    )) {
        static CACHE_FAILURES: std::sync::OnceLock<std::sync::atomic::AtomicU64> =
            std::sync::OnceLock::new();
        let count = CACHE_FAILURES
            .get_or_init(|| std::sync::atomic::AtomicU64::new(0))
            .fetch_add(1, Ordering::Relaxed)
            + 1;
        if count == 1 || count.is_multiple_of(100) {
            log_error!("Cache status eval failed (#{count}): {err}");
        }
    }
}

/// How long a clear-cache operation may run before the COM completion is
/// presumed lost (e.g. the browser process died mid-clear). Clearing the
/// disk cache is a seconds-scale operation; 30 s is generous headroom.
/// The watchdog is scheduled on the shared extension dispatcher with
/// exactly this per-job delay (review D2) — the dispatcher's own
/// `TOGGLE_WATCHDOG` (15 s) is for toggles, not clears.
const CACHE_CLEAR_WATCHDOG: Duration = Duration::from_secs(30);

/// Claim and release the clear-cache latch for `generation`, atomically:
/// the winner of the generation `compare_exchange` (generation ->
/// generation+1) is the only caller allowed to clear `cache_busy` and
/// report status. A stale completion (its operation already timed out
/// and a newer clear is running) loses the claim and touches neither
/// the newer operation's latch nor its status; and because the claim is
/// a single atomic step, there is no check-then-act window for a
/// watchdog claim + reclick to slip through between a load and a CAS.
/// Returns whether this call claimed and released.
fn release_cache_latch(state: &DesktopState, generation: u64) -> bool {
    if state
        .cache_generation
        .compare_exchange(
            generation,
            generation + 1,
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .is_err()
    {
        return false;
    }
    state.cache_busy.store(false, Ordering::Release);
    true
}

/// Watchdog for a clear-cache operation whose completion callback never
/// fires: without this, `cache_busy` stays set forever, every later click
/// is silently dropped, and the button stays disabled until restart.
/// Scheduled on the shared extension watchdog dispatcher (audit — no
/// per-clear thread, review D2) with this module's own
/// `CACHE_CLEAR_WATCHDOG` delay, it claims the operation via the same
/// atomic `release_cache_latch` the completions use and reports failure —
/// unless the operation already finished and claimed the release itself.
/// Returns whether the watchdog was actually scheduled. On failure the
/// caller must abort the clear *before* starting it: claiming the latch
/// here and then letting `clear_cache` proceed would strand the UI on
/// "Clearing…" forever, because every later release loses the
/// generation CAS to this claim (audit follow-up D1).
fn spawn_cache_watchdog(window: WebviewWindow, generation: u64) -> bool {
    // Schedule on the shared extension watchdog dispatcher (audit) instead
    // of spawning a thread per clear: the old per-clear `std::thread` slept
    // the full 30 s even when the completion landed in 200 ms, so rapid
    // clears accumulated one sleeping thread per click. The dispatcher
    // takes this module's own `CACHE_CLEAR_WATCHDOG` delay per job (review
    // D2) — a legitimately slow (15-30 s) clear keeps its documented bound
    // instead of falsely timing out at the toggle watchdogs' 15 s. A
    // refused schedule degrades by claiming the latch now — the clear
    // button stays usable and reports failure — instead of leaving
    // `cache_busy` set forever (which is exactly what the watchdog exists
    // to prevent).
    let watchdog_window = window.clone();
    let scheduled = crate::extension::schedule_cache_watchdog(
        Box::new(move || {
            let state = watchdog_window.state::<Arc<DesktopState>>();
            if release_cache_latch(&state, generation) {
                cache_status(
                    &watchdog_window,
                    "Could not clear cached files. Please try again.",
                );
            }
        }),
        CACHE_CLEAR_WATCHDOG,
    );
    if scheduled {
        return true;
    }
    // Fallible scheduling (audit follow-up F1): a refused schedule must not
    // panic the UI message thread mid-clear.
    let state = window.state::<Arc<DesktopState>>();
    if release_cache_latch(&state, generation) {
        cache_status(&window, "Could not clear cached files. Please try again.");
    }
    log_error!("Schedule cache watchdog: dispatcher unavailable");
    false
}

pub fn clear_cache(window: &WebviewWindow) -> tauri::Result<()> {
    let state = window.state::<Arc<DesktopState>>();
    if state.cache_busy.swap(true, Ordering::AcqRel) {
        return Ok(());
    }
    // Audit M-4: `cache_busy` is cleared by the completion handler and the
    // synchronous error paths only — if the completion never fires (browser
    // process dies mid-clear), every later click silently no-ops. A
    // generation-tokened watchdog (like the extension handshake timeout)
    // resets the flag after 30s so Clear stays usable. The release is an
    // atomic generation claim (`release_cache_latch`): whichever of the
    // completion or the watchdog claims first wins, and a late completion
    // can never clear a newer operation's latch or overwrite its status.
    let generation = state.cache_generation.fetch_add(1, Ordering::AcqRel) + 1;
    if !spawn_cache_watchdog(window.clone(), generation) {
        // The watchdog already claimed the latch and reported failure
        // (audit follow-up D1): abort before the "Clearing…" status and
        // ClearBrowsingData, or the completion loses the generation CAS
        // and the UI strands on "Clearing…" with the button disabled.
        return Ok(());
    }
    cache_status(window, "Clearing cached files…");
    let callback_window = window.clone();
    let callback_generation = generation;
    let result = window.with_webview(move |view| unsafe {
        let result = (|| -> windows::core::Result<()> {
            let profile = view
                .controller()
                .CoreWebView2()?
                .cast::<ICoreWebView2_13>()?
                .Profile()?
                .cast::<ICoreWebView2Profile2>()?;
            let completed_window = callback_window.clone();
            profile.ClearBrowsingData(
                COREWEBVIEW2_BROWSING_DATA_KINDS_DISK_CACHE,
                &ClearBrowsingDataCompletedHandler::create(Box::new(move |result| {
                    // Guarded release: a late completion for a timed-out
                    // operation must not clear a newer operation's latch
                    // (and must not overwrite its status with our stale
                    // "Cleared" message either).
                    if release_cache_latch(
                        &completed_window.state::<Arc<DesktopState>>(),
                        callback_generation,
                    ) {
                        cache_status(
                            &completed_window,
                            if result.is_ok() {
                                "Cached files cleared. You’re still signed in."
                            } else {
                                "Could not clear cached files. Please try again."
                            },
                        );
                    }
                    Ok(())
                })),
            )
        })();
        if let Err(error) = result {
            log_error!("Clear cache: {error}");
            if release_cache_latch(
                &callback_window.state::<Arc<DesktopState>>(),
                callback_generation,
            ) {
                cache_status(
                    &callback_window,
                    "Could not clear cached files. Please try again.",
                );
            }
        }
    });
    if result.is_err() && release_cache_latch(&state, generation) {
        cache_status(window, "Could not clear cached files. Please try again.");
    }
    result
}

pub fn open_log_folder(verify: bool) {
    let Some(dir) = crate::diagnostics::log_dir() else {
        return;
    };
    if verify {
        if let Some(verify_dir) = std::env::var_os("EVERGLOW_VERIFY_DATA_DIR") {
            // Audit F3: the production branch logs every failure (spawn
            // and `ShellExecuteW`); this branch discarded the result
            // with `let _ =`, so a failed marker write surfaced only as
            // a misleading 5 s E2E timeout. Log it like the sibling.
            if let Err(err) = OpenOptions::new()
                .create(true)
                .append(true)
                .open(PathBuf::from(verify_dir).join("open-log-folder.txt"))
                .and_then(|mut file| writeln!(file, "{}", dir.display()))
            {
                log_error!("Record open-log-folder marker: {err}");
            }
        }
        return;
    }
    queue_log_folder(dir);
}

/// `ShellExecuteW` can block on an Explorer/DDE prompt. The handoff runs
/// on one long-lived worker thread fed by a bounded channel (capacity 1):
/// while the worker is busy on a hung prompt, further handoffs are dropped
/// instead of accumulating unbounded detached threads (the 750 ms page
/// cooldown caps the rate, not the count). Mirrors `popups::queue_external`;
/// the sender is kept in a static so the worker lives for the process; it
/// has no way back to the UI thread, so a hung worker fails safe
/// (dropped handoffs) rather than stalling the app.
static LOG_FOLDER_WORKER: Mutex<Option<SyncSender<PathBuf>>> = Mutex::new(None);

fn log_folder_worker() -> Option<SyncSender<PathBuf>> {
    // Only cache the sender when the worker thread actually spawned. A
    // refused spawn leaves the slot empty so the next click retries
    // instead of degrading for the session. The spawn runs under the
    // mutex, so concurrent first callers cannot each spawn a worker and
    // leak one parked on `recv` forever.
    let mut slot = LOG_FOLDER_WORKER
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if let Some(sender) = slot.as_ref() {
        return Some(sender.clone());
    }
    let (tx, rx) = sync_channel::<PathBuf>(1);
    match std::thread::Builder::new()
        .name("everglow-open-log-folder".into())
        .spawn(move || log_folder_worker_loop(rx))
    {
        Ok(_) => {
            *slot = Some(tx.clone());
            Some(tx)
        }
        Err(err) => {
            log_error!("Open log folder: handoff worker spawn failed: {err}");
            None
        }
    }
}

fn log_folder_worker_loop(rx: Receiver<PathBuf>) {
    while let Ok(dir) = rx.recv() {
        let target = HSTRING::from(dir.as_os_str());
        let launched = unsafe {
            let com_initialized =
                CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE).is_ok();
            let result = ShellExecuteW(
                None,
                w!("open"),
                &target,
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            );
            if com_initialized {
                CoUninitialize();
            }
            result
        };
        if launched.0 as isize <= 32 {
            log_error!(
                "Open log folder: ShellExecute returned {}",
                launched.0 as isize
            );
        }
    }
}

/// Clear the cached sender when the worker has exited (the receiver is
/// gone) so the next handoff respawns it instead of failing every later
/// handoff for the session. A `Full` channel still means the worker is
/// alive and busy, so the slot stays.
fn clear_dead_log_folder_worker() {
    let mut slot = LOG_FOLDER_WORKER
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    *slot = None;
}

/// Queue one handoff without blocking: `try_send` drops the path when the
/// worker is busy instead of spawning a thread per blocked prompt.
fn queue_log_folder(dir: PathBuf) {
    let Some(tx) = log_folder_worker() else {
        return;
    };
    match tx.try_send(dir) {
        Ok(()) => {}
        Err(TrySendError::Disconnected(_)) => {
            // The worker thread is gone (release uses `panic = "abort"`,
            // so in practice this is a debug-build unwind or a future
            // non-panicking exit). Without clearing the slot, every
            // later handoff would fail here forever, mislogged as "busy"
            // by the caller.
            clear_dead_log_folder_worker();
            log_error!("Open log folder: handoff worker exited; dropped");
        }
        Err(TrySendError::Full(_)) => {
            log_error!("Open log folder: handoff worker busy; dropped");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn layout_fits_disconnected_smaller_and_negative_monitors() {
        let layout = Layout {
            left: 4000,
            top: -2000,
            width: 2500,
            height: 1800,
            maximized: true,
        };
        assert_eq!(
            layout.fit(&[(0, 0, 1920, 1040)]),
            Some(Layout {
                left: 0,
                top: 0,
                width: 1920,
                height: 1040,
                maximized: true
            })
        );
        let layout = Layout {
            left: -1800,
            top: 40,
            width: 900,
            height: 700,
            maximized: false,
        };
        assert!(layout.fit(&[]).is_none());
        assert_eq!(
            layout.fit(&[(0, 0, 1920, 1040), (-1920, 0, 1920, 1040)]),
            Some(layout)
        );
    }

    #[test]
    fn verification_fixture_bounds_survive_a_small_ci_work_area() {
        // The native test places the window here before checking exact restore bounds.
        let layout = Layout {
            left: 20,
            top: 20,
            width: 700,
            height: 620,
            maximized: true,
        };
        assert_eq!(layout.fit(&[(0, 0, 1024, 720)]), Some(layout));
    }
    #[test]
    fn preferences_keep_defaults_for_missing_fields_and_reject_invalid_json() {
        let preferences: Preferences = serde_json::from_str("{}").unwrap();
        assert!(preferences.remember_layout);
        assert!(!preferences.always_show_titlebar);
        assert!(!preferences.always_on_top);
        assert!(preferences.hardware_acceleration);
        // Audit B-1: settings files written before `adblockEnabled`
        // existed must load as enabled (the pre-field behavior), not
        // paused — otherwise the first upgrade after the fix silently
        // turns blocking off for every user.
        assert!(preferences.adblock_enabled);
        assert!(serde_json::from_str::<Preferences>("{\"rememberLayout\":\"yes\"}").is_err());
        let paused: Preferences = serde_json::from_str("{\"adblockEnabled\":false}").unwrap();
        assert!(!paused.adblock_enabled);
    }

    #[test]
    fn edge_watcher_wait_short_circuits_after_a_missed_notify() {
        // Audit F5: a notify landing between the watcher's pointer
        // read and its wait must not sleep the full computed wait
        // (up to the 5 s cap). The watcher captures the generation
        // before reading; a later notify bumps it and the wait
        // returns at once so the next iteration re-reads.
        let state = DesktopState::load(PathBuf::new());
        let captured_before_read = state.edge_watcher_seq();
        // Simulated consumer: an event lands after the capture but
        // before the wait — the lost-wakeup window. Waiting with the
        // pre-read capture must return immediately, not sleep.
        state.notify_edge_watcher();
        let started = std::time::Instant::now();
        state.wait_edge_watcher(Duration::from_secs(5), captured_before_read);
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "wait must short-circuit on a missed notify"
        );
        // An unchanged generation still parks for the full timeout.
        let captured = state.edge_watcher_seq();
        let started = std::time::Instant::now();
        state.wait_edge_watcher(Duration::from_millis(120), captured);
        assert!(
            started.elapsed() >= Duration::from_millis(100),
            "wait must park when no notify landed"
        );
    }

    #[test]
    fn toggle_persists_all_desktop_preferences() {
        let dir = std::env::temp_dir().join(format!("everglow-prefs-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("desktop-settings.json");
        let state = DesktopState::load(path.clone());
        assert!(
            state
                .toggle(Setting::Titlebar)
                .unwrap()
                .always_show_titlebar
        );
        assert!(!state.toggle(Setting::Layout).unwrap().remember_layout);
        assert!(state.toggle(Setting::AlwaysOnTop).unwrap().always_on_top);
        assert!(
            !state
                .toggle(Setting::HardwareAcceleration)
                .unwrap()
                .hardware_acceleration
        );
        // Audit B-1: the adblock pause must persist like every other
        // toggle (default enabled; one toggle pauses and survives a
        // reload of the settings file — the relaunch case).
        assert!(!state.toggle(Setting::Adblock).unwrap().adblock_enabled);
        let reloaded = DesktopState::load(path).preferences();
        assert!(reloaded.always_show_titlebar);
        assert!(!reloaded.remember_layout);
        assert!(reloaded.always_on_top);
        assert!(!reloaded.hardware_acceleration);
        assert!(!reloaded.adblock_enabled);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn toggle_failure_leaves_preferences_unchanged() {
        // Audit M-5: the writer now creates the parent dir, so a missing dir
        // is no longer a failure — block the path with a regular FILE
        // instead (file-as-parent cannot be created), and the in-memory
        // preferences must stay put (fail-atomic).
        let dir =
            std::env::temp_dir().join(format!("everglow-prefs-fail-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let blocker_file = dir.join("blocking-file");
        std::fs::write(&blocker_file, b"x").unwrap();
        let path = blocker_file.join("desktop-settings.json");
        let state = DesktopState::load(path);
        let before = state.preferences();
        assert!(state.toggle(Setting::Titlebar).is_err());
        assert_eq!(state.preferences(), before);
        // Audit B-1: the adblock toggle is fail-atomic the same way — a
        // failed write must not flip the persisted pause state while the
        // in-memory blocker layers claim the opposite.
        assert!(state.toggle(Setting::Adblock).is_err());
        assert_eq!(state.preferences(), before);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn corrupt_settings_fall_back_to_defaults() {
        let dir =
            std::env::temp_dir().join(format!("everglow-prefs-corrupt-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("desktop-settings.json");
        std::fs::write(&path, b"{not json").unwrap();
        let state = DesktopState::load(path);
        assert_eq!(state.preferences(), Preferences::default());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn workspace_areas_do_not_drift_with_top_or_left_taskbar_and_ignore_zero_areas() {
        let layout = Layout {
            left: 20,
            top: 20,
            width: 800,
            height: 640,
            maximized: false,
        };
        // Primary monitor has a 48px top taskbar, so screen work area starts at y=48.
        let areas = workspace_areas(&[(0, 48, 1920, 1032)], (0, 48));
        assert_eq!(layout.fit(&areas), Some(layout.clone()));
        assert!(layout.fit(&[(0, 0, 0, 0)]).is_none());
        assert_eq!(
            layout.fit(&[(0, 0, 0, 0), (0, 0, 1920, 1040)]),
            Some(layout)
        );
    }
}
