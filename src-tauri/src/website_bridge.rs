//! One main-document message, no Tauri permissions for remote content.
use std::{
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};
use tauri::{Manager, WebviewWindow};
use webview2_com::{take_pwstr, WebMessageReceivedEventHandler};
use windows::core::PWSTR;

const SCRIPT: &str = r#"
// Match the Rust origin gate (origins::allows_origin): protocol + dot-stripped
// hostname + port, so a trailing FQDN dot the Rust gate accepts also mounts here.
const __everglowOriginAllowed = __EVERGLOW_ORIGINS__.some(origin => {
  const trusted = new URL(origin);
  return location.protocol === trusted.protocol
    && location.hostname.replace(/\.+$/, '') === trusted.hostname.replace(/\.+$/, '')
    && location.port === trusted.port;
});
if (window === window.top && __everglowOriginAllowed) {
  Object.defineProperty(window, '__everglowDesktopVersion', { value: '__VERSION__' });
  Object.defineProperty(window, '__everglowCheckForUpdates', {
    value: () => window.chrome.webview.postMessage('everglow-desktop-check-updates')
  });
}
"#;

pub fn script() -> String {
    let origins = serde_json::to_string(&crate::origins::ORIGINS).unwrap_or_else(|_| "[]".into());
    SCRIPT
        .replace("__EVERGLOW_ORIGINS__", &origins)
        .replace("__VERSION__", env!("CARGO_PKG_VERSION"))
}

fn accepts(source: &str, message: &str) -> bool {
    let Ok(url) = url::Url::parse(source) else {
        return false;
    };
    crate::origins::allows_origin(&url) && message == "everglow-desktop-check-updates"
}

/// Audit (bugs/perf/reliability) F1: the bridge is reachable by any script
/// on the trusted origin (see the `chrome` threat model), so an accepted
/// message must not trigger a fresh ≤30 s GitHub check cycle per post —
/// spam loops settle to no work between checks, then another cycle.
/// 5 s bounds the churn without touching a human-paced settings-page
/// action (which re-enters only after the previous check settles and the
/// user visibly interacts again). Same `claim_*_slot_at` pattern as
/// `chrome.rs`; drops are throttled-logged like the siblings.
const UPDATE_CHECK_COOLDOWN: Duration = Duration::from_secs(5);
static LAST_UPDATE_CHECK: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();

fn claim_update_check_slot() -> bool {
    claim_cooldown_slot_at(
        LAST_UPDATE_CHECK.get_or_init(|| Mutex::new(None)),
        Instant::now(),
        UPDATE_CHECK_COOLDOWN,
    )
}

fn claim_cooldown_slot_at(last: &Mutex<Option<Instant>>, now: Instant, cooldown: Duration) -> bool {
    let mut last = last.lock().unwrap_or_else(|error| error.into_inner());
    if last.is_some_and(|t| now.duration_since(t) < cooldown) {
        return false;
    }
    *last = Some(now);
    true
}

pub fn install(
    view: &tauri::webview::PlatformWebview,
    window: WebviewWindow,
    verify: bool,
) -> windows::core::Result<()> {
    unsafe {
        let core = view.controller().CoreWebView2()?;
        let mut token = 0;
        // WebView2's main-document event does not subscribe to frame messages.
        core.add_WebMessageReceived(
            &WebMessageReceivedEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else { return Ok(()) };
                let mut source = PWSTR::null();
                // Audit L-4: log and drop instead of propagating the COM error.
                if let Err(err) = args.Source(&mut source) {
                    log_error!("Website bridge message source: {err}");
                    return Ok(());
                }
                let source = take_pwstr(source);
                let mut message = PWSTR::null();
                match args.TryGetWebMessageAsString(&mut message) {
                    Ok(()) => {
                        if accepts(&source, &take_pwstr(message)) && !verify {
                            if claim_update_check_slot() {
                                crate::updater::check_for_updates(window.app_handle(), true);
                            } else {
                                crate::diagnostics::log_cooldown_drop(
                                    "everglow-desktop-check-updates",
                                );
                            }
                        }
                    }
                    Err(err) => {
                        // String-only protocol (see chrome.rs): log
                        // throttled instead of dropping non-string
                        // messages invisibly.
                        crate::diagnostics::log_eval_failure(
                            "website bridge non-string message",
                            &err,
                        );
                    }
                }
                Ok(())
            })),
            &mut token,
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{accepts, claim_cooldown_slot_at, UPDATE_CHECK_COOLDOWN};
    use std::{
        sync::Mutex,
        time::{Duration, Instant},
    };

    #[test]
    fn update_check_claims_are_cooldown_bounded() {
        // Audit F1: first claim wins, a second inside the window drops,
        // the boundary is allowed again — mirrors the chrome.rs tests.
        let last = Mutex::new(None);
        let now = Instant::now();
        assert!(claim_cooldown_slot_at(&last, now, UPDATE_CHECK_COOLDOWN));
        assert!(!claim_cooldown_slot_at(&last, now, UPDATE_CHECK_COOLDOWN));
        assert!(!claim_cooldown_slot_at(
            &last,
            now + Duration::from_millis(500),
            UPDATE_CHECK_COOLDOWN
        ));
        assert!(!claim_cooldown_slot_at(
            &last,
            now + UPDATE_CHECK_COOLDOWN - Duration::from_millis(1),
            UPDATE_CHECK_COOLDOWN
        ));
        assert!(claim_cooldown_slot_at(
            &last,
            now + UPDATE_CHECK_COOLDOWN,
            UPDATE_CHECK_COOLDOWN
        ));
    }

    #[test]
    fn only_exact_production_origin_and_fixed_action() {
        assert!(accepts(
            "https://everglow-1c6db.web.app/?agent=1",
            "everglow-desktop-check-updates"
        ));
        assert!(accepts(
            "https://everglow-1c6db.firebaseapp.com/?agent=1",
            "everglow-desktop-check-updates"
        ));
        for source in [
            "https://everglow-1c6db.web.app.evil.test/",
            "https://everglow-1c6db.web.app@evil.test/",
            "http://everglow-1c6db.web.app/",
            "https://everglow-1c6db.web.app:444/",
            "http://127.0.0.1:18765/",
            "chrome-extension://example/desktop-ready.html",
            "not a URL",
        ] {
            assert!(
                !accepts(source, "everglow-desktop-check-updates"),
                "{source}"
            );
        }
        assert!(!accepts(
            "https://everglow-1c6db.web.app/",
            "https://evil.test/setup.exe"
        ));
        // The in-page script gate must apply the same normalization, or the
        // dotted spelling Rust trusts never mounts the bridge.
        assert!(accepts(
            "https://everglow-1c6db.web.app./",
            "everglow-desktop-check-updates"
        ));
        assert!(!accepts(
            "https://everglow-1c6db.web.app.evil.test/.",
            "everglow-desktop-check-updates"
        ));
        let script = super::script();
        assert!(
            script.contains("replace(/\\.+$/, '')"),
            "script must strip trailing FQDN dots like the Rust gate"
        );
    }
}
