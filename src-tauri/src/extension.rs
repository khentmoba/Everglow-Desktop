use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, Mutex, OnceLock,
};

/// Once-only toggle failure sink shared by every failure branch of
/// `set_enabled` (Enable/GetBrowserExtensions completion, sync COM):
/// `.take()` under the lock makes the callback exactly-once.
type ToggleErrorSink = Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>;
use tauri::{Manager, WebviewWindow};
static EXTENSION_ID: OnceLock<String> = OnceLock::new();

mod converge_trigger {
    //! The `!Send` convergence-timeout callback, ferried to the watchdog
    //! thread by raw pointer identity and only ever *invoked* on the main
    //! thread. The wrapper owns the pointer and reclaims the box in
    //! `Drop` — but only on the creating (main) thread: dropping the box
    //! on the watchdog thread would decref the `Rc` settlement cell (and
    //! drop its `!Send` continuation captures) off-thread, racing the
    //! main thread's access. Off-thread drops instead `mem::forget` the
    //! box, leaking the callback only on the already-degraded
    //! hop-failure path rather than racing it.
    //!
    //! SAFETY (all uses in this module): the pointer comes from
    //! `Box::into_raw` in [`TimeoutTrigger::new`], is only ever moved
    //! — never dereferenced — between threads, and is reclaimed exactly
    //! once here or forgotten (leaked) by `Drop` on a foreign thread.
    //! `spawn_converge_watchdog` is only called from `converge_enable` on
    //! the UI thread, and `run_on_main_thread` never runs the hop closure
    //! concurrently with the caller's stack, so the callback's `Rc` cell
    //! is only ever *touched* from the main thread, exactly as its other
    //! drain sites already do.
    use std::{ptr, thread::ThreadId};

    /// Owning `Send` wrapper around the boxed `!Send` timeout callback.
    /// `created_on` records the thread that built the box so `Drop` can
    /// refuse to free it anywhere else (see the module docs).
    pub(super) struct TimeoutTrigger {
        ptr_: *mut Box<dyn FnOnce()>,
        created_on: ThreadId,
    }

    // SAFETY: see the module docs — pointer moves only; the box is
    // reclaimed exactly once (or leaked) and invoked only on its
    // creating thread.
    unsafe impl Send for TimeoutTrigger {}

    impl TimeoutTrigger {
        pub(super) fn new(boxed: Box<Box<dyn FnOnce()>>) -> Self {
            TimeoutTrigger {
                ptr_: Box::into_raw(boxed),
                created_on: std::thread::current().id(),
            }
        }

        /// Reclaim the boxed callback (main thread only — see the module
        /// docs). A by-value method so the hop closure captures the whole
        /// wrapper (`Send`), never the raw pointer field. Nulls the
        /// field first so `Drop` cannot reclaim the box a second time.
        pub(super) fn take_box(mut self) -> Box<Box<dyn FnOnce()>> {
            // SAFETY: see the module docs; the watchdog thread never
            // dereferences the pointer, this method only runs on the
            // UI thread inside the hop.
            let reclaimed = std::mem::replace(&mut self.ptr_, ptr::null_mut());
            unsafe { Box::from_raw(reclaimed) }
        }
    }

    impl Drop for TimeoutTrigger {
        fn drop(&mut self) {
            if self.ptr_.is_null() {
                return;
            }
            if self.created_on != std::thread::current().id() {
                // Off-thread drop (e.g. `run_on_main_thread` refused and
                // discarded the hop closure on the watchdog thread):
                // dropping the box here would decref the `Rc` settlement
                // cell and, if last, drop the continuation's `!Send`
                // captures off-thread — a data race against UI-thread
                // access. Leak the box instead; this only happens on
                // the already-degraded hop-failure path.
                let _ = self.ptr_;
                return;
            }
            let reclaimed = std::mem::replace(&mut self.ptr_, ptr::null_mut());
            // SAFETY: see the module docs — created on this thread,
            // reclaimed exactly once, here.
            drop(unsafe { Box::from_raw(reclaimed) });
        }
    }
}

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

/// Seed the process-wide intent + confirmed state from the persisted
/// preference at startup (audit B-1), so a relaunch while paused starts
/// paused in every layer: the install-time `Enable` reads
/// `DESIRED_ENABLED`, and `EXTENSION_ENABLED` is the rollback target for
/// failed toggles. Called once during setup before the extension
/// installs; defaults to the pre-B-1 behavior (enabled) when the
/// preference file is absent/corrupt.
pub fn seed_enabled(enabled: bool) {
    DESIRED_ENABLED.store(enabled, Ordering::Release);
    EXTENSION_ENABLED.store(enabled, Ordering::Release);
}
/// Last confirmed extension enable state: set by the install-time `Enable`
/// success and by every successful toggle `Enable`. Failed toggles roll
/// back to this — never to `!target`, which desyncs after two rapid
/// toggles whose extension calls both fail (the older failure stays
/// generation-suppressed, the newer one would wrongly restore the
/// intermediate intent while the extension never changed state).
static EXTENSION_ENABLED: AtomicBool = AtomicBool::new(true);

/// The extension's last confirmed enable state — what failed-toggle
/// rollbacks restore DESIRED_ENABLED (and, via the callback, the UI) to.
pub fn desired_enabled_confirmed() -> bool {
    EXTENSION_ENABLED.load(Ordering::Acquire)
}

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
                // Audit L-4: log and drop instead of propagating.
                if let Err(err) = args.Source(&mut source) {
                    log_error!("Extension ready message source: {err}");
                    return Ok(());
                }
                // No general-purpose IPC: only our local extension's exact ready page is accepted.
                if take_pwstr(source) != expected_source {
                    return Ok(());
                }
                let mut message = PWSTR::null();
                if let Err(err) = args.TryGetWebMessageAsString(&mut message) {
                    // The ready protocol is string-only by design, but a
                    // page change sending objects would otherwise fail
                    // invisibly (the handshake would just time out).
                    // Throttled like every other best-effort eval failure.
                    crate::diagnostics::log_eval_failure(
                        "extension ready non-string message",
                        &err,
                    );
                    return Ok(());
                }
                {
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
        // House lock style (review F5): recover from poisoning instead of
        // dropping the token — a poisoned cell previously meant the
        // timeout path removed a bogus token 0 and leaked this handler.
        *timeout_token_sink
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(token);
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
                // Review F5: recover from poisoning like every sibling site, and
                // only call remove when a token is actually present — the old
                // `.ok().and_then(…).unwrap_or(0)` removed token 0 on a poisoned
                // cell and leaked the handler for the launch.
                let token = *timeout_token
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                let core_for_removal = timeout_window.clone();
                if let Some(token) = token {
                    // Audit D1 (review round 1): `with_webview` failure here must log,
                    // not swallow — a lost removal leaks the handler for the launch,
                    // and the timeout path below already fails visibly either way.
                    if let Err(error) = core_for_removal.with_webview(move |view| {
                        if let Ok(core) = view.controller().CoreWebView2() {
                            if let Err(err) = core.remove_WebMessageReceived(token) {
                                log_error!("Remove protection-ready handler on timeout: {err}");
                            }
                        }
                    }) {
                        crate::diagnostics::log_eval_failure(
                            "extension handler removal with_webview",
                            &error,
                        );
                    }
                }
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
        if let Err(err) = core.Navigate(&HSTRING::from(ready_url)) {
            // Settle before propagating: the caller already failed (or
            // connected paused) by the time this returns, and an unsettled
            // timeout would fire a second connect/fail ~15s later — in the
            // paused case a spurious re-navigation to HOME mid-playback.
            // Disarm first (swap wins exactly once), then remove the handler
            // so a late ready message cannot connect twice either.
            if !settled.swap(true, Ordering::AcqRel) {
                if let Err(remove_err) = core.remove_WebMessageReceived(token) {
                    log_error!("Remove protection-ready handler on navigate failure: {remove_err}");
                }
            }
            return Err(err);
        }
    }
    Ok(())
}

pub fn install(
    view: &tauri::webview::PlatformWebview,
    path: std::path::PathBuf,
    window: WebviewWindow,
) -> windows::core::Result<()> {
    // Audit F5: log the vendored extension version at install so
    // cosmetic/scriptlet staleness against the daily-refreshed native lists
    // is diagnosable from desktop.log. `Version` is not exposed on
    // `ICoreWebView2BrowserExtension` by webview2-com, so read it from the
    // bundled manifest — the version a release ships is the one on disk.
    // Audit N2: informational channel only — never `last_error`, so this
    // never becomes the startup-failure detail.
    {
        let manifest_path = path.join("manifest.json");
        // Capped read (audit follow-up F5): every other state-file read
        // is bounded (`read_capped`); this one ran uncapped on the UI
        // thread, so a corrupt/replaced multi-GB manifest would hang or
        // OOM startup. The legit manifest is ~3 KiB.
        if let Some(bytes) = crate::blocker::read_capped(&manifest_path, 64 * 1024) {
            if let Ok(manifest) = serde_json::from_slice::<serde_json::Value>(&bytes) {
                if let Some(version) = manifest.get("version").and_then(|v| v.as_str()) {
                    crate::diagnostics::record_info(&format!(
                        "Bundled uBOL extension version: {version}"
                    ));
                }
            }
        }
    }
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
                    let Some(extension) = extension else {
                        log_error!("Unable to load cosmetic/scriptlet blocker: missing extension");
                        return Ok(());
                    };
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
                        let applied_enabled = DESIRED_ENABLED.load(Ordering::Acquire);
                        extension.Enable(
                            applied_enabled,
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
                                    // Confirmed install-time state: the exact
                                    // bool this Enable applied (captured at
                                    // the call, not re-read — a toggle landing
                                    // during the flight must not rewrite what
                                    // the extension actually received).
                                    EXTENSION_ENABLED.store(applied_enabled, Ordering::Release);
                                    // Audit F3: a toggle landing during this
                                    // Enable's flight leaves the extension
                                    // physically at `applied_enabled` while
                                    // DESIRED_ENABLED already says otherwise —
                                    // the install path must converge like
                                    // the toggle path does ([`set_enabled`]),
                                    // or the cosmetic/scriptlet layer stays
                                    // enabled while the UI, native blocker,
                                    // and title all say "paused" for the
                                    // whole session. Convergence reports
                                    // failure through the current toggle's
                                    // sink (rolling DESIRED_ENABLED back to
                                    // the just-confirmed `applied_enabled`),
                                    // mirroring the stale toggle branch.
                                    // Fall through to the paused-connect /
                                    // handshake branch below, which re-reads
                                    // the intent (post-rollback if the
                                    // convergence call failed synchronously)
                                    // — the convergence follow-up only
                                    // reloads, it never connects, so
                                    // returning here could strand the
                                    // window on the startup screen.
                                    //
                                    // Audit D2: when convergence runs toward
                                    // enabled (resume during load), defer
                                    // the ready handshake until the converge
                                    // `Enable` settles — navigating to the
                                    // ready page while the extension is
                                    // still disabled can fail and disarm the
                                    // handler before protection lands. The
                                    // paused direction needs no deferral:
                                    // connecting while a converge-down is in
                                    // flight is safe (the native layer is
                                    // already paused, and the convergence
                                    // failure path rolls the intent back).
                                    let newest = DESIRED_ENABLED.load(Ordering::Acquire);
                                    if needs_convergence(applied_enabled, newest) {
                                        if install_handshake_defers(applied_enabled, newest) {
                                            let deferred_core = core.clone();
                                            let deferred_extension =
                                                ready_extension.clone();
                                            let deferred_window =
                                                enable_window.clone();
                                            converge_enable(
                                                ready_extension.clone(),
                                                enable_window.clone(),
                                                newest,
                                                TOGGLE_GENERATION
                                                    .load(Ordering::Acquire),
                                                Some(Box::new(move || {
                                                    // Startup continuation: the
                                                    // extension has physically
                                                    // settled (or the intent
                                                    // rolled back). Re-read the
                                                    // intent instead of trusting
                                                    // the values captured when
                                                    // convergence was issued.
                                                    if !DESIRED_ENABLED
                                                        .load(Ordering::Acquire)
                                                    {
                                                        if let Err(err) =
                                                            crate::startup::connect(
                                                                &deferred_window,
                                                            )
                                                        {
                                                            log_error!("Open Everglow (extension paused after convergence): {err}");
                                                            crate::startup::fail(
                                                                deferred_window
                                                                    .app_handle(),
                                                                "Could not connect to Everglow. Please retry.",
                                                            );
                                                        }
                                                        return;
                                                    }
                                                    if let Err(error) = wait_for_protection(
                                                        deferred_core,
                                                        deferred_extension,
                                                        deferred_window.clone(),
                                                    ) {
                                                        log_error!("Wait for protection: {error}");
                                                        if DESIRED_ENABLED
                                                            .load(Ordering::Acquire)
                                                        {
                                                            crate::startup::fail(
                                                                deferred_window
                                                                    .app_handle(),
                                                                "Could not start protection. Please retry.",
                                                            );
                                                        } else if let Err(err) =
                                                            crate::startup::connect(
                                                                &deferred_window,
                                                            )
                                                        {
                                                            log_error!("Open Everglow (extension paused, wait failed): {err}");
                                                            crate::startup::fail(
                                                                deferred_window
                                                                    .app_handle(),
                                                                "Could not connect to Everglow. Please retry.",
                                                            );
                                                        }
                                                    }
                                                })),
                                            );
                                            return Ok(());
                                        }
                                        converge_enable(
                                            ready_extension.clone(),
                                            enable_window.clone(),
                                            newest,
                                            TOGGLE_GENERATION.load(Ordering::Acquire),
                                            None,
                                        );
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

/// Whether an `Enable` completion must converge the physical extension
/// state onto the newest intent. Two rapid toggles put two Enables in
/// flight with no completion order (audit follow-up F2): when the older
/// completion lands last it is generation-stale, and until it lands the
/// physical state is whatever WebView2 applied last — which need not be
/// the newest `DESIRED_ENABLED`. Convergence is needed exactly when the
/// value this completion physically applied differs from the intent,
/// i.e. `applied != desired`. Pure so the decision is unit-testable
/// without COM.
fn needs_convergence(applied: bool, desired: bool) -> bool {
    applied != desired
}

/// Whether the install path must defer its protection-ready handshake
/// until a convergence `Enable` settles (audit D2): exactly when
/// convergence runs toward enabled — the ready page cannot load while
/// the extension is still disabled, and a failed early navigation would
/// disarm the handler before protection lands. The paused direction
/// never defers: the native layer is already paused, so connecting
/// while the converge-down is in flight is safe. Pure so the decision
/// is unit-testable without COM.
fn install_handshake_defers(applied: bool, desired: bool) -> bool {
    needs_convergence(applied, desired) && desired
}

/// Issue one follow-up `Enable(desired)` from a stale completion whose
/// applied value disagrees with the newest intent (audit follow-up F2).
/// Runs on the UI thread inside the stale completion handler, with the
/// `ICoreWebView2BrowserExtension` already in hand. Completion handling
/// mirrors the toggle path: success records the confirmed state,
/// reloads, and — if a toggle landed during the flight (generation
/// moved again, intent changed again) — converges once more; failure
/// rolls DESIRED_ENABLED back to the confirmed state and reports
/// through the *current* generation's error sink, so the UI still lands
/// on reality instead of the newest toggle's optimistic layers.
/// The error sink is read fresh per attempt (see
/// [`CURRENT_TOGGLE_ERROR`]), never captured from the stale toggle.
///
/// `on_settled` (audit D2) runs exactly once when this convergence chain
/// reaches a terminal state — success (after the reload decision),
/// async failure (after the rollback), or a synchronous `Enable` call
/// failure (after the rollback). The install path uses it to defer the
/// protection-ready handshake until convergence has physically landed
/// instead of navigating to the ready page while the extension is still
/// disabled. `None` for the toggle path, which needs no continuation.
/// The callback must stay a plain continuation: it re-reads the intent
/// atomics itself rather than trusting this call's captured values. It
/// is deliberately not `Send`: the continuation captures the `!Send`
/// `ICoreWebView2` core, and it only ever runs on the UI thread inside
/// a convergence completion, so the cell is an `Rc<RefCell<…>>` — the
/// same UI-thread-only primitive `wait_for_protection` uses for its
/// handler token.
///
/// [`CURRENT_TOGGLE_ERROR`]
fn converge_enable(
    extension: ICoreWebView2BrowserExtension,
    window: WebviewWindow,
    desired: bool,
    generation: u64,
    on_settled: Option<Box<dyn FnOnce()>>,
) {
    // Exactly-once settlement cell: every terminal branch drains it via
    // `.take()` under the borrow, so success, failure, and synchronous-
    // call failure each fire the continuation at most once across the
    // chain (a re-convergence hands the cell to the next attempt instead
    // of firing it here).
    type SettledCell = std::rc::Rc<std::cell::RefCell<Option<Box<dyn FnOnce()>>>>;
    let settled: SettledCell = std::rc::Rc::new(std::cell::RefCell::new(on_settled));
    let settled_on_success = std::rc::Rc::clone(&settled);
    let settled_on_failure = std::rc::Rc::clone(&settled);
    let fire_settled = |cell: &SettledCell| {
        if let Some(callback) = cell.borrow_mut().take() {
            callback();
        }
    };
    // Convergence watchdog (audit follow-up): a dropped convergence
    // completion would otherwise leave the physical extension at the
    // stale value while DESIRED_ENABLED and the UI claim the newest
    // intent — the same dropped-completion case the toggle watchdog
    // covers. On timeout, restore DESIRED_ENABLED from the confirmed
    // state, report through the current generation's sink, and fire
    // `on_settled` exactly once. The watchdog thread only claims the
    // generation and hops; the `Rc` settlement cell stays on the main
    // thread, where the hop's `on_timeout` drains it (see
    // `spawn_converge_watchdog`).
    {
        let settled_for_watchdog = std::rc::Rc::clone(&settled);
        let () = spawn_converge_watchdog(window.clone(), generation, move || {
            if let Some(callback) = settled_for_watchdog.borrow_mut().take() {
                callback();
            }
        });
    }
    let converge_window = window.clone();
    let converge_extension = extension.clone();
    if let Err(err) = unsafe {
        extension.Enable(
            desired,
            &BrowserExtensionEnableCompletedHandler::create(Box::new(move |result| {
                if let Err(error) = result {
                    log_error!(
                        "Toggle extension blocker: convergence Enable failed: {error} (reverting adblock state)"
                    );
                    // Claim settlement (audit follow-up): a terminal
                    // convergence failure disarms its watchdog; a failed
                    // claim means the watchdog already owns the restore.
                    if TOGGLE_GENERATION.load(Ordering::Acquire) == generation
                        && claim_toggle_settlement(generation)
                    {
                        DESIRED_ENABLED.store(
                            EXTENSION_ENABLED.load(Ordering::Acquire),
                            Ordering::Release,
                        );
                        invoke_current_toggle_error();
                    }
                    fire_settled(&settled_on_failure);
                    return Ok(());
                }
                // This convergence Enable physically applied `desired`
                // (the intent at its issue), whether or not it is still
                // the newest toggle — record it like the toggle path
                // does for its newest completion, so a later failed
                // toggle reconciles to reality.
                // Audit follow-up: settle the generation it converged for
                // (identity through the current-generation gate below)
                // so the toggle watchdog cannot roll a completed
                // convergence back. A failed claim means the watchdog
                // (or a newer toggle) already settled it — the physical
                // value is still recorded, but no reload follows.
                let settled = claim_toggle_settlement(generation);
                EXTENSION_ENABLED.store(desired, Ordering::Release);
                let newest = DESIRED_ENABLED.load(Ordering::Acquire);
                if needs_convergence(desired, newest) {
                    // A toggle landed during the flight changed the
                    // intent again: converge once more onto it rather
                    // than leaving the stale value in place. Hand the
                    // settlement cell to the next attempt — the chain
                    // has not settled yet.
                    let next_cell = settled_on_success.borrow_mut().take();
                    converge_enable(
                        converge_extension,
                        converge_window,
                        newest,
                        TOGGLE_GENERATION.load(Ordering::Acquire),
                        next_cell,
                    );
                    return Ok(());
                }
                // `settled` implies the claim found this generation current
                // (the claim itself advanced it), so it replaces the old
                // `TOGGLE_GENERATION == generation` reload gate.
                if settled {
                    if let Err(err) = window.reload() {
                        log_error!("Reload after adblock toggle: {err}");
                    }
                }
                fire_settled(&settled_on_success);
                Ok(())
            })),
        )
    } {
        log_error!(
            "Toggle extension blocker: convergence Enable call failed: {err} (reverting adblock state)"
        );
        // Claim settlement (audit follow-up): the call itself failed, so
        // no completion will ever arrive — disarm the convergence watchdog
        // this attempt just spawned.
        if TOGGLE_GENERATION.load(Ordering::Acquire) == generation
            && claim_toggle_settlement(generation)
        {
            DESIRED_ENABLED.store(EXTENSION_ENABLED.load(Ordering::Acquire), Ordering::Release);
            invoke_current_toggle_error();
        }
        fire_settled(&settled);
    }
}

/// Registry of the newest toggle's once-only error sink (audit
/// follow-up F2): a stale completion that must converge reports failure
/// through the *current* generation's callback, never its own — the
/// stale toggle's `actions::run` layers already moved on, and its cell
/// firing would roll the UI back to a state the newest toggle has since
/// superseded. `.take()` under the lock keeps it exactly-once; a sink
/// is replaced (not merged) on every `set_enabled` call.
static CURRENT_TOGGLE_ERROR: Mutex<Option<ToggleErrorSink>> = Mutex::new(None);

fn register_current_toggle_error(sink: ToggleErrorSink) {
    *CURRENT_TOGGLE_ERROR
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = Some(sink);
}

/// Retire this generation's sink without firing it (audit follow-up
/// D4): the newest generation succeeded, so no late convergence failure
/// for it may report through its callback. Identity-checked against
/// the toggle's own cell Arc — if a newer toggle already replaced the
/// registry entry, its sink is left untouched (cell Arcs are unique per
/// toggle; a cleared-or-replaced entry simply no-ops).
/// How long a toggle's WebView2 completions may stay unsurfaced before the
/// watchdog rolls the toggle back (audit follow-up). Mirrors the 15 s
/// protection-handshake timeout: generous for in-process COM completion.
const TOGGLE_WATCHDOG: std::time::Duration = std::time::Duration::from_secs(15);

/// Settlement claim for one toggle generation, shared by every terminal
/// path (success, failure, pending-install handoff) and the watchdog:
/// whichever caller wins the generation `compare_exchange` (generation ->
/// generation + 1, the `release_cache_latch` pattern) is the only one
/// allowed to act on the outcome; the others stand down. The claim is
/// atomic with the generation check, so a just-in-time terminal branch
/// is never rolled back by a racing watchdog, and vice versa.
fn claim_toggle_settlement(generation: u64) -> bool {
    TOGGLE_GENERATION
        .compare_exchange(
            generation,
            generation + 1,
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .is_ok()
}

/// One-shot deadline job handed to the shared watchdog dispatcher
/// ([`watchdog_sender`]).
type WatchdogJob = Box<dyn FnOnce() + Send + 'static>;

/// Shared watchdog dispatcher (audit M-5): a single lazily-spawned thread
/// drains a channel of `(deadline, job)` entries and runs each job at its
/// deadline, instead of every toggle/convergence spawning its own sleeping
/// OS thread. Rapid toggling therefore costs O(1) threads regardless of
/// click rate. The thread lives for the process; the channel is unbounded
/// but entries are removed as they fire, and a settled job's body still
/// runs (harmless — the settlement claim has already moved on, exactly as
/// the per-toggle threads behaved). A refused spawn degrades to dropping
/// the job (the pre-watchdog behavior) rather than panicking the caller,
/// and leaves the slot empty so the next call retries the spawn (audit
/// P2 follow-up: the old `OnceLock<Option<_>>` cached a `None` forever,
/// silently losing every watchdog for the session after one refused
/// spawn). The spawn itself runs under the mutex, so concurrent first
/// callers cannot race into two dispatchers.
static WATCHDOG_SENDER: Mutex<Option<std::sync::mpsc::Sender<(std::time::Instant, WatchdogJob)>>> =
    Mutex::new(None);

fn watchdog_sender() -> Option<std::sync::mpsc::Sender<(std::time::Instant, WatchdogJob)>> {
    let mut slot = WATCHDOG_SENDER
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if let Some(tx) = slot.as_ref() {
        return Some(tx.clone());
    }
    let (tx, rx) = std::sync::mpsc::channel::<(std::time::Instant, WatchdogJob)>();
    let spawn = std::thread::Builder::new()
        .name("everglow-watchdog".into())
        .spawn(move || {
            let mut pending: Vec<(std::time::Instant, WatchdogJob)> = Vec::new();
            loop {
                // Block until the next entry arrives (or a deadline
                // comes due, whichever is sooner).
                let next_deadline = pending.iter().map(|(at, _)| *at).min();
                let entry = match next_deadline {
                    None => rx.recv().ok(),
                    Some(deadline) => {
                        let wait = deadline.saturating_duration_since(std::time::Instant::now());
                        match rx.recv_timeout(wait) {
                            Ok(entry) => Some(entry),
                            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
                            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                                break;
                            }
                        }
                    }
                };
                if let Some(entry) = entry {
                    pending.push(entry);
                }
                if pending.is_empty() {
                    continue;
                }
                let now = std::time::Instant::now();
                let mut i = 0;
                while i < pending.len() {
                    if pending[i].0 <= now {
                        let (_, job) = pending.swap_remove(i);
                        // Audit (bugs/perf/reliability) F5: a panicking
                        // job used to unwind this dispatcher thread in
                        // debug, dropping every queued watchdog (their
                        // toggles then had no dropped-completion
                        // coverage until the next schedule respawned).
                        // Contain it: log and keep draining. In release
                        // `panic = "abort"` makes `catch_unwind` inert
                        // (documented in Cargo.toml) — the real fix
                        // there is keeping job bodies panic-free, which
                        // holds by inspection (CAS + main-thread hop).
                        if let Err(payload) =
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(job))
                        {
                            let detail = payload
                                .downcast_ref::<&str>()
                                .map(|s| (*s).to_owned())
                                .or_else(|| payload.downcast_ref::<String>().cloned())
                                .unwrap_or_else(|| "unknown payload".to_owned());
                            log_error!("Watchdog job panicked; dispatcher continues: {detail}");
                        }
                    } else {
                        i += 1;
                    }
                }
            }
        });
    match spawn {
        Ok(_) => {
            *slot = Some(tx.clone());
            Some(tx)
        }
        Err(err) => {
            // Slot stays `None`: the next schedule retries the spawn
            // instead of degrading for the rest of the session.
            log_error!("Spawn watchdog dispatcher thread: {err}");
            None
        }
    }
}

/// Drop the cached dispatcher sender when its thread has exited (every
/// `send` now returns `Disconnected`), so the next schedule respawns the
/// dispatcher instead of silently losing every watchdog for the session.
/// Only called from [`schedule_watchdog`] on a failed send; the spawn in
/// [`watchdog_sender`] runs under the same mutex, so this cannot race a
/// replacement spawn into two dispatchers.
fn clear_dead_watchdog_sender() {
    let mut slot = WATCHDOG_SENDER
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    *slot = None;
}

/// Schedule `job_raw` to run after `delay` via the shared dispatcher;
/// returns the job on failure so callers owning `!Send` continuations
/// can drain it inline (see [`spawn_converge_watchdog`]) instead of
/// dropping it unseen. The common case keeps [`TOGGLE_WATCHDOG`]; the
/// cache-clear watchdog passes its own documented bound.
fn schedule_watchdog_inner(
    job_raw: WatchdogJob,
    delay: std::time::Duration,
) -> Result<(), WatchdogJob> {
    match watchdog_sender() {
        Some(tx) => {
            match tx.send((std::time::Instant::now() + delay, job_raw)) {
                Ok(()) => Ok(()),
                Err(std::sync::mpsc::SendError((_, job))) => {
                    // The dispatcher thread is gone (release uses
                    // `panic = "abort"`, so in practice this is a
                    // debug-build unwind or a future non-panicking
                    // exit). Clearing the cached sender lets the next
                    // schedule respawn instead of losing every watchdog
                    // for the session.
                    clear_dead_watchdog_sender();
                    Err(job)
                }
            }
        }
        None => Err(job_raw),
    }
}

/// Schedule `job` to run after [`TOGGLE_WATCHDOG`] via the shared
/// dispatcher; returns `false` when no dispatcher could be spawned (the
/// caller degrades to no watchdog, the pre-watchdog behavior).
fn schedule_watchdog(job: WatchdogJob) -> bool {
    matches!(schedule_watchdog_inner(job, TOGGLE_WATCHDOG), Ok(()))
}

/// Schedule a job on the shared dispatcher after `delay` for callers
/// outside this module (the desktop cache-clear watchdog, audit): each
/// watchdog keeps its own documented bound (the cache clear's 30 s)
/// instead of inheriting the toggle dispatcher's 15 s. Returns whether
/// the job was accepted; a refused schedule drops the job (the
/// pre-dispatcher behavior) and leaves the slot empty so the next call
/// retries the spawn.
pub(crate) fn schedule_cache_watchdog(job: WatchdogJob, delay: std::time::Duration) -> bool {
    matches!(schedule_watchdog_inner(job, delay), Ok(()))
}

/// Completion watchdog for `set_enabled` (audit follow-up): if WebView2
/// drops the `GetBrowserExtensions`/`Enable` completion without the
/// browser process dying (`ProcessFailed` covers only full death), the
/// toggle would otherwise stay unsettled forever — `DESIRED_ENABLED` and
/// the UI claiming the new state while the physical extension keeps the
/// old one until the next toggle. After [`TOGGLE_WATCHDOG`], if the
/// generation is still current and this toggle has not settled, restore
/// `DESIRED_ENABLED` from the confirmed state and fire the once-only
/// error cell (which rolls the blocker/checkmark/title back to the
/// confirmed state via the `actions::run` callback). Settlement is
/// claimed through the same generation CAS the success path uses, so a
/// completion landing at the same instant as the watchdog wins exactly
/// once. Scheduled on the shared dispatcher ([`watchdog_sender`]); a
/// refused schedule degrades to no watchdog (the pre-watchdog behavior)
/// rather than rolling back before the toggle even dispatches.
fn spawn_toggle_watchdog(window: WebviewWindow, generation: u64, error_cell: ToggleErrorSink) {
    let watchdog_cell = Arc::clone(&error_cell);
    let watchdog_window = window.clone();
    let scheduled = schedule_watchdog(Box::new(move || {
        if claim_toggle_settlement(generation) {
            log_error!("Toggle extension blocker: timed out (reverting adblock state)");
            DESIRED_ENABLED.store(EXTENSION_ENABLED.load(Ordering::Acquire), Ordering::Release);
            // Hop to the UI thread before invoking (audit follow-up):
            // the callback drives menu/title/window proxies, and every
            // sibling invokes it from a UI-thread completion handler.
            // If the hop fails the window is gone and the callback is
            // moot — log it rather than firing off-thread. Re-check the
            // generation inside the hop (audit follow-up N1): the claim
            // landed at `generation + 1`, so if a newer toggle has since
            // turned the generation, stand down — firing the stale cell
            // would roll the newer toggle's optimistic UI back to the
            // old confirmed state with no re-assert on its success path.
            if let Err(error) = watchdog_window.run_on_main_thread(move || {
                if TOGGLE_GENERATION.load(Ordering::Acquire) != generation + 1 {
                    return;
                }
                let callback = watchdog_cell
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .take();
                if let Some(callback) = callback {
                    callback();
                }
            }) {
                crate::diagnostics::log_eval_failure("toggle watchdog callback hop", &error);
            }
        }
    }));
    if !scheduled {
        // No dispatcher (audit M-5): fallible spawn — a refused thread must
        // not panic the caller. Degrade to no watchdog and let the toggle
        // proceed optimistically (the pre-watchdog behavior) rather than
        // rolling back here, which would fire `actions::run`'s rollback
        // before `with_webview` even dispatches the toggle.
        log_error!("Schedule toggle watchdog: dispatcher unavailable");
    }
}

/// Completion watchdog for a convergence `Enable` (audit follow-up): the
/// same dropped-completion case as the toggle watchdog, but there is no
/// toggle-local error cell to fire — convergence reports failure through
/// the *current* generation's sink ([`invoke_current_toggle_error`]), and
/// the restore is identical. Claims settlement through the same
/// generation CAS, so a just-in-time convergence completion (which claims
/// on success) is never rolled back. Scheduled on the shared dispatcher
/// ([`watchdog_sender`]) like the toggle watchdog; a refused schedule
/// degrades to no watchdog.
///
/// `on_timeout` (audit D2 merge) runs on the UI thread inside the hop,
/// before the sink fires, and drains the convergence chain's settlement
/// cell exactly once, so the install-path continuation is not stranded
/// by a dropped completion. The callback itself is `!Send` (`Rc` cell
/// capturing the `!Send` continuation): only a plain `FnOnce()` *trigger*
/// crosses to the watchdog thread, and the hop closure — built on the
/// main thread — captures `on_timeout` directly. `run_on_main_thread`
/// requires the closure `Send`, so the raw pointer travels in a `Send`
/// wrapper and is reconstructed on the main thread; the trigger is only
/// ever invoked from there.
///
/// The hop happens regardless of the settlement claim (audit
/// follow-up): a convergence whose completion was dropped must still
/// drain its `Rc` settlement cell even when the toggle watchdog wins
/// the claim first — otherwise the deferred install handshake hangs
/// until the generic startup watchdog errors.
/// [`converge_timeout_fires_sink`] decides whether the hop may also
/// fire the current generation's error sink (the DESIRED restore is
/// done claim-gated on the watchdog thread before the hop).
fn spawn_converge_watchdog(
    window: WebviewWindow,
    generation: u64,
    on_timeout: impl FnOnce() + 'static,
) {
    let boxed: Box<Box<dyn FnOnce()>> = Box::new(Box::new(on_timeout) as Box<dyn FnOnce()>);
    let trigger = converge_trigger::TimeoutTrigger::new(boxed);
    let watchdog_window = window.clone();
    let trigger = Arc::new(Mutex::new(Some(trigger)));
    let deadline_trigger = Arc::clone(&trigger);
    let deadline_window = watchdog_window.clone();
    let job: WatchdogJob = Box::new(move || {
        let claimed = claim_toggle_settlement(generation);
        if claimed {
            log_error!("Toggle extension blocker: convergence timed out (reverting adblock state)");
            DESIRED_ENABLED.store(EXTENSION_ENABLED.load(Ordering::Acquire), Ordering::Release);
        }
        // Hop to the UI thread regardless of the claim outcome:
        // losing the claim must still reclaim the trigger and drain
        // the settlement cell, or a dropped convergence completion
        // strands the deferred install handshake (and leaks the
        // boxed callback). [`converge_timeout_fires_sink`] gates the
        // sink fire on a claim win (the restore above is already
        // claim-gated), so a normally settled convergence is a
        // no-op (the cell is already drained — `.take()`).
        if let Err(error) = deadline_window.run_on_main_thread(move || {
            invoke_converge_timeout(deadline_trigger, generation, claimed);
        }) {
            crate::diagnostics::log_eval_failure("convergence watchdog callback hop", &error);
        }
    });
    match schedule_watchdog_inner(job, TOGGLE_WATCHDOG) {
        Ok(()) => {}
        Err(_) => {
            // Audit (review D1, round 2): scheduling failed (dispatcher
            // spawn refused or send to a dead dispatcher). This runs on
            // the UI thread *before* `converge_enable` has issued its
            // `Enable`, so neither claim now (round 1's error: steals
            // settlement/reload from the not-yet-issued Enable) nor drain
            // now (round 2's error: fires the deferred install
            // continuation before the Enable settles, violating its
            // defer-until-settled contract) is safe. Arm the same
            // deadline on Tauri's async runtime instead: after
            // `TOGGLE_WATCHDOG`, claim + DESIRED-restore + hop exactly as
            // the dispatcher job does. The `!Send` settlement cell is
            // only ever touched inside the hop. The Enable completion
            // still owns its exactly-once settlement; a dropped
            // completion with no fallback deadline is covered by the
            // generic 30 s startup watchdog (install path) and the
            // toggle watchdog for the next toggle.
            log_error!(
                "Schedule convergence watchdog: dispatcher unavailable; arming fallback deadline"
            );
            let fallback_window = watchdog_window.clone();
            let fallback_trigger = Arc::clone(&trigger);
            // `async_runtime::spawn` is infallible (unlike `spawn_blocking`):
            // same treatment as the startup `watch_timeout` task.
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(TOGGLE_WATCHDOG).await;
                let claimed = claim_toggle_settlement(generation);
                if claimed {
                    log_error!(
                        "Toggle extension blocker: convergence timed out (reverting adblock state)"
                    );
                    DESIRED_ENABLED
                        .store(EXTENSION_ENABLED.load(Ordering::Acquire), Ordering::Release);
                }
                if let Err(error) = fallback_window.run_on_main_thread(move || {
                    invoke_converge_timeout(fallback_trigger, generation, claimed);
                }) {
                    crate::diagnostics::log_eval_failure(
                        "convergence watchdog fallback callback hop",
                        &error,
                    );
                }
            });
        }
    }
}

/// Whether a convergence-timeout hop fires the current generation's
/// error sink, decided by the settlement claim and the generation
/// re-check (audit follow-up): only the claim winner owns the sink, and
/// only while its claimed generation is still current — a newer toggle
/// landing between the claim and the hop means the sink now belongs to
/// the newer toggle, whose optimistic UI a stale fire would roll back
/// (N1). The settlement-cell drain is *not* gated by this: it fires
/// unconditionally (exactly-once via `.take()`, so a normally settled
/// convergence is a no-op), matching the sibling completion branches,
/// so a claim loser or a late-claimed hop never strands the deferred
/// install handshake. Pure so the decision is unit-testable without COM.
fn converge_timeout_fires_sink(claimed: bool, generation_now: u64, generation: u64) -> bool {
    // A claim win advanced the generation to `generation + 1`; any
    // other value means a newer toggle has since turned it.
    claimed && generation_now == generation + 1
}

/// Main-thread half of the convergence watchdog hop: take the trigger
/// out of the shared cell (exactly once), reclaim the boxed callback,
/// always drain the settlement cell, and fire the current generation's
/// error sink only when [`converge_timeout_fires_sink`] allows. (The
/// DESIRED restore already happened on the watchdog thread, claim-gated
/// there.) See [`converge_timeout_fires_sink`] for the N1 rationale.
fn invoke_converge_timeout(
    trigger: Arc<Mutex<Option<converge_trigger::TimeoutTrigger>>>,
    generation: u64,
    claimed: bool,
) {
    let Some(handle) = trigger
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .take()
    else {
        return;
    };
    let boxed = converge_trigger::TimeoutTrigger::take_box(handle);
    (*boxed)();
    if converge_timeout_fires_sink(
        claimed,
        TOGGLE_GENERATION.load(Ordering::Acquire),
        generation,
    ) {
        invoke_current_toggle_error();
    }
}

fn clear_current_toggle_error(own: &ToggleErrorSink) {
    let mut current = CURRENT_TOGGLE_ERROR
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if current.as_ref().is_some_and(|sink| Arc::ptr_eq(sink, own)) {
        *current = None;
    }
}

fn invoke_current_toggle_error() {
    let sink = CURRENT_TOGGLE_ERROR
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .take();
    if let Some(cell) = sink {
        let callback = cell
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        if let Some(callback) = callback {
            callback();
        }
    }
}

/// Toggles the extension layer. When the newest toggle cannot reach the
/// extension (COM failure, `GetBrowserExtensions` error, `Enable` error),
/// restores DESIRED_ENABLED to the extension's last known state
/// ([`EXTENSION_ENABLED`]) and invokes `on_error` exactly once on the UI
/// thread so the caller can roll back its own layers (see `actions::run`).
/// A newer toggle supersedes an in-flight failure: the generation check
/// turns the stale callback into a no-op. "Extension not loaded yet" is
/// deliberately NOT an error: the install completion path re-reads
/// DESIRED_ENABLED, so the intent still lands.
pub fn set_enabled<F>(window: WebviewWindow, enabled: bool, on_error: F) -> tauri::Result<()>
where
    F: FnOnce() + Send + 'static,
{
    DESIRED_ENABLED.store(enabled, Ordering::Release);
    let generation = TOGGLE_GENERATION.fetch_add(1, Ordering::AcqRel) + 1;
    let reload_window = window.clone();
    // Invoked at most once across every failure branch (Enable completion,
    // GetBrowserExtensions completion, synchronous COM failure). Arc<Mutex>
    // because with_webview requires Send; `.take()` under the lock makes the
    // callback exactly-once even if two failure branches race.
    let on_error = Arc::new(std::sync::Mutex::new(Some(
        Box::new(on_error) as Box<dyn FnOnce() + Send>
    )));
    // Clone kept outside the with_webview closure for its synchronous
    // failure path (the closure moves the original Arc by value).
    let sync_error_cell = Arc::clone(&on_error);
    // Publish as the current generation's sink so a stale completion's
    // convergence follow-up can report failure through this toggle's
    // callback (audit follow-up F2). Replaced, not merged, per toggle.
    register_current_toggle_error(Arc::clone(&on_error));
    spawn_toggle_watchdog(window.clone(), generation, Arc::clone(&sync_error_cell));
    // Synchronous-completion failure sink: runs when the casts or the
    // GetBrowserExtensions call itself fails, before any async completion
    // exists. Owns its copies so it can join the 'static with_webview
    // closure; generation check keeps a superseded toggle from reverting.
    // (Inline helper rather than a closure capturing the cell: the
    // with_webview closure owns the Arc by move, so borrowing it after the
    // closure would be a use-after-move.)
    fn report_sync_failure(generation: u64, _enabled: bool, cell: &ToggleErrorSink) {
        // Claim settlement first (audit follow-up): a terminal failure
        // must disarm the watchdog, or it would later claim the generation,
        // restore DESIRED_ENABLED a second time, and log a bogus timeout.
        // A failed claim means the watchdog (or a newer toggle) already
        // settled this generation — stand down.
        if !claim_toggle_settlement(generation) {
            return;
        }
        // Roll back to the extension's last confirmed state, not !target:
        // a superseded earlier toggle may have failed silently, and
        // restoring the intermediate intent would desync DESIRED_ENABLED
        // from the layer that never actually changed.
        DESIRED_ENABLED.store(EXTENSION_ENABLED.load(Ordering::Acquire), Ordering::Release);
        let callback = cell
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        if let Some(callback) = callback {
            callback();
        }
    }
    // The closure moves `sync_error_cell` for its synchronous-failure path;
    // keep a separate clone for the `with_webview`-failure tail below.
    let tail_error_cell = Arc::clone(&sync_error_cell);
    let result = window.with_webview(move |view| unsafe {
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
                                let enable_error_cell = Arc::clone(&on_error);
                                let enable_generation = generation;
                                let converge_extension = extension.clone();
                                let converge_window = reload_window.clone();
                                extension.Enable(
                                    target_enabled,
                                    &BrowserExtensionEnableCompletedHandler::create(Box::new(
                                        move |result| {
                                            if let Err(err) = result {
                                                log_error!(
                                                    "Toggle extension blocker: Enable failed: {err} (reverting adblock state)"
                                                );
                                                // Claim settlement (audit
                                                // follow-up): a terminal failure
                                                // must disarm the watchdog; a
                                                // failed claim means the watchdog
                                                // already owns the restore+callback.
                                                if TOGGLE_GENERATION.load(Ordering::Acquire)
                                                    == enable_generation
                                                    && claim_toggle_settlement(
                                                        enable_generation,
                                                    )
                                                {
                                                    DESIRED_ENABLED.store(
                                                        EXTENSION_ENABLED
                                                            .load(Ordering::Acquire),
                                                        Ordering::Release,
                                                    );
                                                    let callback = enable_error_cell
                                                        .lock()
                                                        .unwrap_or_else(|error| error.into_inner())
                                                        .take();
                                                    if let Some(callback) = callback {
                                                        callback();
                                                    }
                                                }
                                                return Ok(());
                                            }
                                            // The physical extension state just
                                            // changed to target_enabled whether
                                            // or not this toggle is still the
                                            // newest — record it unconditionally
                                            // so a later failed toggle reconciles
                                            // to reality. Only the reload stays
                                            // generation-gated (a stale success
                                            // must not reload over a newer toggle).
                                            // Audit L-1: two in-flight Enables
                                            // have no completion order, so an
                                            // older toggle landing last recorded
                                            // a stale confirmed state and left
                                            // blocker/checkmark desynced from
                                            // the extension. If this completion
                                            // is not the newest toggle, do not
                                            // let its (possibly stale) state
                                            // become the confirmed state — the
                                            // newest toggle's Enable result is
                                            // the truth. Its unconditional-store
                                            // reasoning is preserved for the
                                            // newest completion.
                                            //
                                            // Audit follow-up F2: dropping the
                                            // stale result without converging
                                            // left the physical extension state
                                            // at whatever WebView2 applied
                                            // last, while DESIRED_ENABLED and
                                            // the checkmark/title claimed the
                                            // newest intent. When the value
                                            // this completion physically
                                            // applied differs from the newest
                                            // intent, issue one follow-up
                                            // Enable(newest intent) instead of
                                            // returning — convergence, not
                                            // abandonment. The follow-up
                                            // reports failure through the
                                            // current generation's sink (see
                                            // `converge_enable`).
                                            //
                                            // Audit follow-up D2: record this
                                            // completion's physically applied
                                            // value as the confirmed state
                                            // unconditionally, even stale —
                                            // if the convergence follow-up then
                                            // fails, the rollback below (and
                                            // `actions::run` via
                                            // `desired_enabled_confirmed()`)
                                            // must reconcile to physical
                                            // reality (this value), not to the
                                            // pre-stale confirmed value while
                                            // the extension holds `target`. The
                                            // L-1 concern (a stale landing
                                            // becoming "the truth") is now
                                            // handled by convergence itself,
                                            // which re-applies the newest
                                            // intent whenever they differ, so
                                            // storing the applied value here
                                            // can only be overwritten by the
                                            // newest intent's own Enable.
                                            if TOGGLE_GENERATION.load(Ordering::Acquire)
                                                != generation
                                            {
                                                EXTENSION_ENABLED.store(
                                                    target_enabled,
                                                    Ordering::Release,
                                                );
                                                let newest = DESIRED_ENABLED
                                                    .load(Ordering::Acquire);
                                                if needs_convergence(
                                                    target_enabled,
                                                    newest,
                                                ) {
                                                    converge_enable(
                                                        converge_extension,
                                                        converge_window,
                                                        newest,
                                                        TOGGLE_GENERATION
                                                            .load(Ordering::Acquire),
                                                        None,
                                                    );
                                                }
                                                return Ok(());
                                            }
                                            // Audit follow-up: claim settlement
                                            // before recording success so the
                                            // toggle watchdog can never roll back
                                            // a completed toggle. A failed claim
                                            // means the watchdog (or a newer
                                            // toggle) already settled this
                                            // generation — stand down without
                                            // touching the error sink or reload.
                                            if !claim_toggle_settlement(generation) {
                                                // Superseded between the generation
                                                // check above and here (a toggle
                                                // landed in that window), or the
                                                // watchdog already settled this
                                                // generation. Still record the
                                                // physically applied value so a
                                                // later failed toggle reconciles
                                                // to reality (the stale-branch D2
                                                // invariant); skip only the sink
                                                // retirement and reload, which the
                                                // newest toggle (or the watchdog's
                                                // rollback) now owns. Converge back
                                                // onto DESIRED_ENABLED (audit
                                                // follow-up): the newest intent now
                                                // lives there, and leaving the
                                                // physically applied value in place
                                                // would desync all three layers.
                                                EXTENSION_ENABLED.store(
                                                    target_enabled,
                                                    Ordering::Release,
                                                );
                                                let newest = DESIRED_ENABLED
                                                    .load(Ordering::Acquire);
                                                if needs_convergence(
                                                    target_enabled,
                                                    newest,
                                                ) {
                                                    converge_enable(
                                                        converge_extension,
                                                        converge_window,
                                                        newest,
                                                        TOGGLE_GENERATION
                                                            .load(Ordering::Acquire),
                                                        None,
                                                    );
                                                }
                                                return Ok(());
                                            }
                                            EXTENSION_ENABLED
                                                .store(target_enabled, Ordering::Release);
                                            // Audit follow-up D4: the newest
                                            // toggle succeeded — retire its
                                            // error sink (identity-checked
                                            // against this toggle's cell, so
                                            // a newer toggle's sink is never
                                            // dropped) so a late convergence
                                            // failure for this same generation
                                            // cannot fire a spurious "Could
                                            // not update" rollback after
                                            // success.
                                            clear_current_toggle_error(
                                                &enable_error_cell,
                                            );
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
                            if !found && EXTENSION_ID.get().is_some() {
                                // ID known means install completed, so a
                                // missing entry is a genuinely gone extension,
                                // not the still-loading race: roll back like
                                // every other toggle failure instead of
                                // leaving the UI claiming a state the
                                // extension layer doesn't have.
                                log_error!(
                                    "Toggle extension blocker: extension not found (reverting adblock state)"
                                );
                                // Claim settlement (audit follow-up): terminal
                                // failure disarms the watchdog; a failed claim
                                // means the watchdog (or a newer toggle) owns it.
                                if !claim_toggle_settlement(generation) {
                                    return Ok(());
                                }
                                DESIRED_ENABLED.store(
                                    EXTENSION_ENABLED.load(Ordering::Acquire),
                                    Ordering::Release,
                                );
                                let callback = on_error
                                    .lock()
                                    .unwrap_or_else(|error| error.into_inner())
                                    .take();
                                if let Some(callback) = callback {
                                    callback();
                                }
                                // Generation was already checked on entry to
                                // this completion; the cell is once-only, so a
                                // newer toggle keeps its own rollback intact.
                            } else if !found {
                                // Extension still loading: the ID is set at
                                // install before Enable and the install
                                // completion path re-reads DESIRED_ENABLED,
                                // so the intent lands then. Claim settlement
                                // (audit follow-up) so the watchdog does not
                                // fire a spurious rollback at +15 s — the
                                // intent stays in DESIRED_ENABLED for install
                                // to apply; only the watchdog is disarmed.
                                let _ = claim_toggle_settlement(generation);
                                log_error!("Toggle extension blocker: extension is not loaded yet");
                            }
                        }
                        Ok(())
                    })();
                    if let Err(err) = step {
                        log_error!("Toggle extension blocker: {err} (reverting adblock state)");
                        // Claim settlement (audit follow-up): terminal
                        // failure disarms the watchdog; a failed claim
                        // means the watchdog already owns the restore.
                        if TOGGLE_GENERATION.load(Ordering::Acquire) == generation
                            && claim_toggle_settlement(generation)
                        {
                            DESIRED_ENABLED.store(
                                EXTENSION_ENABLED.load(Ordering::Acquire),
                                Ordering::Release,
                            );
                            let callback = on_error
                                .lock()
                                .unwrap_or_else(|error| error.into_inner())
                                .take();
                            if let Some(callback) = callback {
                                callback();
                            }
                        }
                    }
                    Ok(())
                }),
            ))?;
            Ok(())
        })();
        if let Err(err) = result {
            log_error!("Toggle extension blocker: {err} (reverting adblock state)");
            // Synchronous COM failure (cast/GetBrowserExtensions call): the
            // async completion never runs, so revert here as well. Guarded
            // by the same once-only cell. `on_error` was moved into the
            // inner closure above, so report through the outer clone kept
            // for this path.
            report_sync_failure(generation, enabled, &sync_error_cell);
        }
    });
    // Audit follow-up: `with_webview` itself can fail without running the
    // closure (webview tearing down under a toggle click) — without this
    // the DESIRED_ENABLED intent and the registered error sink would stay
    // desynced for the rest of the session. Fire the sync-failure rollback
    // (which restores the confirmed state and fires the once-only callback)
    // and report Ok so `actions::run` does not double-roll-back to its
    // cruder `!enabled` target.
    if let Err(error) = result {
        log_error!("Toggle extension blocker: dispatch failed: {error} (reverting adblock state)");
        report_sync_failure(generation, enabled, &tail_error_cell);
        return Ok(());
    }
    result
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
    fn claim_toggle_settlement_is_exactly_once() {
        // Audit follow-up: the settlement CAS is the single-winner claim
        // shared by every terminal branch and the watchdog. Claiming the
        // current generation succeeds exactly once (and advances it);
        // re-claiming the same generation and claiming a stale one fail.
        use std::sync::atomic::Ordering;
        let generation = super::TOGGLE_GENERATION.load(Ordering::Acquire);
        assert!(
            super::claim_toggle_settlement(generation),
            "first claim wins"
        );
        assert!(
            !super::claim_toggle_settlement(generation),
            "second claim on the same generation loses"
        );
        assert!(
            !super::claim_toggle_settlement(generation + 7),
            "stale-generation claim loses"
        );
        // Restore-adjacent cleanup: leave the generation advanced (a later
        // test fetching the current value claims from the new base), and
        // bump once more so no other test can accidentally claim this slot.
        super::claim_toggle_settlement(super::TOGGLE_GENERATION.load(Ordering::Acquire));
    }

    #[test]
    fn extension_matches_only_own_origin() {
        // Regression guard for the toggle-handshake gate: the ready page
        // must be the exact bundled extension origin, never a lookalike.
        let id = "cccccccccccccccccccccccccccccccc";
        let ready = Url::parse(&format!("chrome-extension://{id}/desktop-ready.html")).unwrap();
        assert!(super::extension_matches(&ready, Some(id)));
        let lookalike = Url::parse(&format!(
            "chrome-extension://{id}.evil.test/desktop-ready.html"
        ))
        .unwrap();
        assert!(!super::extension_matches(&lookalike, Some(id)));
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

    #[test]
    fn convergence_decision_is_applied_neq_desired() {
        // Audit follow-up F2/D2: the stale-completion convergence decision
        // is exactly `applied != desired` — a stale Enable that physically
        // applied the newest intent needs no follow-up (the newest layers
        // already agree with reality), and any disagreement must converge.
        use super::needs_convergence;
        assert!(!needs_convergence(true, true));
        assert!(!needs_convergence(false, false));
        assert!(needs_convergence(true, false));
        assert!(needs_convergence(false, true));
    }

    #[test]
    fn install_handshake_defers_only_toward_enabled() {
        // Audit D2: on the install-completion path, convergence toward
        // enabled (resume during load) must defer the ready handshake
        // until the converge `Enable` settles — navigating while the
        // extension is still disabled can fail and disarm the handler
        // before protection lands. Convergence toward paused never
        // defers: connecting while the converge-down is in flight is
        // safe. Pins the deferral predicate itself (the COM plumbing
        // around it is not unit-testable).
        use super::install_handshake_defers;
        assert!(install_handshake_defers(false, true));
        assert!(!install_handshake_defers(true, false));
        assert!(!install_handshake_defers(true, true));
        assert!(!install_handshake_defers(false, false));
    }

    #[test]
    fn converge_timeout_fires_sink_gates_on_claim_and_generation() {
        // Audit follow-up: only the settlement-claim winner fires the
        // current generation's sink, and only while its claimed
        // generation is still current — a claim loser must not consume
        // the (newer) toggle's callback, and a newer toggle landing
        // between the claim and the hop stands the stale fire down
        // (N1). The cell drain itself is unconditional, so neither
        // case can strand the deferred install handshake.
        use super::converge_timeout_fires_sink;
        assert!(
            converge_timeout_fires_sink(true, 8, 7),
            "claim winner, current"
        );
        assert!(
            !converge_timeout_fires_sink(false, 8, 7),
            "claim loser never fires"
        );
        assert!(
            !converge_timeout_fires_sink(true, 9, 7),
            "newer toggle turned the generation"
        );
        assert!(
            !converge_timeout_fires_sink(true, 7, 7),
            "generation not yet advanced"
        );
        assert!(
            !converge_timeout_fires_sink(false, 9, 7),
            "claim loser, newer generation"
        );
    }

    #[test]
    fn converge_timeout_drains_the_settlement_cell_exactly_once() {
        // Audit follow-up (stranded handshake): drive the real hop
        // (`invoke_converge_timeout`) with a real `TimeoutTrigger` cell,
        // mirroring `converge_enable`'s watchdog closure (an `Rc`
        // settlement cell drained via `.take()`). The boxed callback
        // must fire exactly once whether this watchdog claimed the
        // settlement or the toggle watchdog won it first; a second hop
        // on the drained cell is a no-op. The sink side is gated by the
        // claim+generation (see
        // `converge_timeout_fires_sink_gates_on_claim_and_generation`),
        // so neither case touches the current error sink. The +1000
        // generation also keeps the winner case below from ever
        // matching `generation + 1`, so it cannot fire a sibling test's
        // registered sink under parallel execution.
        use std::cell::RefCell;
        use std::rc::Rc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};

        type SettledCell = Rc<RefCell<Option<Box<dyn FnOnce()>>>>;
        let make_trigger = |cell: SettledCell| {
            let boxed: Box<Box<dyn FnOnce()>> = Box::new(Box::new(move || {
                if let Some(callback) = cell.borrow_mut().take() {
                    callback();
                }
            }) as Box<dyn FnOnce()>);
            Arc::new(Mutex::new(Some(
                super::converge_trigger::TimeoutTrigger::new(boxed),
            )))
        };
        let generation = super::TOGGLE_GENERATION.load(Ordering::Acquire) + 1000;

        // Claim loser (toggle watchdog won): the deferred continuation
        // still fires exactly once.
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_cb = Arc::clone(&hits);
        let cell: SettledCell = Rc::new(RefCell::new(Some(Box::new(move || {
            hits_cb.fetch_add(1, Ordering::SeqCst);
        }) as Box<dyn FnOnce()>)));
        let trigger = make_trigger(Rc::clone(&cell));
        super::invoke_converge_timeout(Arc::clone(&trigger), generation, false);
        super::invoke_converge_timeout(trigger, generation, false);
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "claim loser still drains exactly once"
        );

        // Claim winner: same drain (the sink fire is gated separately
        // and is a no-op with an empty registry).
        let hits2 = Arc::new(AtomicUsize::new(0));
        let hits2_cb = Arc::clone(&hits2);
        let cell2: SettledCell = Rc::new(RefCell::new(Some(Box::new(move || {
            hits2_cb.fetch_add(1, Ordering::SeqCst);
        }) as Box<dyn FnOnce()>)));
        let trigger2 = make_trigger(cell2);
        super::invoke_converge_timeout(trigger2, generation, true);
        assert_eq!(
            hits2.load(Ordering::SeqCst),
            1,
            "claim winner drains exactly once"
        );

        // Normally settled: the completion branch already drained the
        // cell, so the hop drain is a no-op.
        let hits3 = Arc::new(AtomicUsize::new(0));
        let hits3_cb = Arc::clone(&hits3);
        let cell3: SettledCell = Rc::new(RefCell::new(Some(Box::new(move || {
            hits3_cb.fetch_add(1, Ordering::SeqCst);
        }) as Box<dyn FnOnce()>)));
        if let Some(callback) = cell3.borrow_mut().take() {
            callback();
        } // completion branch settles first
        let trigger3 = make_trigger(cell3);
        super::invoke_converge_timeout(trigger3, generation, true);
        assert_eq!(
            hits3.load(Ordering::SeqCst),
            1,
            "settled cell: no double-fire"
        );
    }

    #[test]
    fn current_toggle_error_sink_is_latest_and_exactly_once() {
        // Audit follow-up F2: registration replaces (never merges), and
        // invocation drains the cell exactly once — a stale convergence
        // failure reports through the newest toggle's callback, and a
        // second invoke is a no-op. The registry is process-global, so
        // this test serializes on the same cells it drains.
        use super::CURRENT_TOGGLE_ERROR;
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc, Mutex,
        };
        let hits = Arc::new(AtomicUsize::new(0));
        let make_sink = |hits: &Arc<AtomicUsize>| {
            let hits = Arc::clone(hits);
            Arc::new(Mutex::new(Some(Box::new(move || {
                hits.fetch_add(1, Ordering::SeqCst);
            }) as Box<dyn FnOnce() + Send>)))
        };
        super::register_current_toggle_error(make_sink(&hits));
        super::invoke_current_toggle_error();
        super::invoke_current_toggle_error();
        assert_eq!(hits.load(Ordering::SeqCst), 1, "exactly once");
        // Replacement: a newer registration supersedes an un-invoked one.
        let hits2 = Arc::new(AtomicUsize::new(0));
        super::register_current_toggle_error(make_sink(&hits));
        super::register_current_toggle_error(make_sink(&hits2));
        super::invoke_current_toggle_error();
        assert_eq!(hits.load(Ordering::SeqCst), 1, "superseded sink dropped");
        assert_eq!(hits2.load(Ordering::SeqCst), 1, "newest sink fires");
        // Identity-checked clear (audit follow-up D4): clearing with a
        // superseded generation's cell must not drop the newest sink;
        // clearing with the registered cell retires it silently.
        let hits3 = Arc::new(AtomicUsize::new(0));
        let sink3 = make_sink(&hits3);
        super::register_current_toggle_error(Arc::clone(&sink3));
        let stale = make_sink(&hits2);
        super::clear_current_toggle_error(&stale);
        super::invoke_current_toggle_error();
        assert_eq!(
            hits3.load(Ordering::SeqCst),
            1,
            "newest sink survived stale clear"
        );
        let hits4 = Arc::new(AtomicUsize::new(0));
        let sink4 = make_sink(&hits4);
        super::register_current_toggle_error(Arc::clone(&sink4));
        super::clear_current_toggle_error(&sink4);
        super::invoke_current_toggle_error();
        assert_eq!(hits4.load(Ordering::SeqCst), 0, "cleared sink stays silent");
        // Leave the registry empty for other tests.
        *CURRENT_TOGGLE_ERROR
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
    }
}
