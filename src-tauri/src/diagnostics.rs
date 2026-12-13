//! Release builds have no console, so failures are also appended to a log beside the app data.
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::PathBuf,
    sync::{Mutex, OnceLock},
    time::{SystemTime, UNIX_EPOCH},
};

const MAX_LOG_BYTES: u64 = 512 * 1024;
const MAX_DETAIL_CHARS: usize = 240;
/// Records between rotation retries while the file stays over the cap.
const ROTATION_RETRY_RECORDS: u32 = 100;

struct Log {
    path: PathBuf,
    last: Option<String>,
    /// Lazily opened append handle kept for the process lifetime (audit
    /// M-3): `record` runs on caller threads including the UI thread, so
    /// per-record `metadata` + `open` syscalls stall it. Dropped and
    /// reopened on rotation so the rename/truncate sees the new file.
    file: Option<std::fs::File>,
    /// Bytes believed on disk via `file`; rotation is decided by this
    /// counter instead of a `metadata` syscall per record.
    bytes_written: u64,
    /// Records since the last failed rotation attempt. Audit L-8: a failed
    /// rename is retried every [`ROTATION_RETRY_RECORDS`] records while over
    /// the cap instead of giving up for the session (which grew unbounded).
    rotation_failed_records: u32,
    /// Audit F18: lines whose write failed (disk full, AV lock, …). The
    /// counter is surfaced in `last_error` details and the handle is
    /// dropped after a failure so the next record retries the open —
    /// a dead handle must not swallow lines silently for the session.
    write_failures: u64,
}

static LOG: OnceLock<Mutex<Log>> = OnceLock::new();

macro_rules! log_error {
    ($($arg:tt)*) => {
        $crate::diagnostics::record(&format!($($arg)*))
    };
}

/// Throttle policy for best-effort UI/event eval failures (audit L-2):
/// first failure and then every 100th — a failed settings/status event
/// must leave a trace in desktop.log, but a broken page must not spam the
/// log on every interaction. Pure so the policy is unit-testable.
fn should_log_eval_failure(count: u64) -> bool {
    count == 1 || count.is_multiple_of(100)
}

/// Shared throttled counter for `window.eval` / menu-item failures that
/// previously used `let _ =` (audit L-2). Each distinct site passes its own
/// context label; `count` advances across all sites so a persistently
/// broken page cannot spam, while the first failure still logs.
static EVAL_FAILURES: OnceLock<std::sync::atomic::AtomicU64> = OnceLock::new();

pub fn log_eval_failure(context: &str, error: &(dyn std::fmt::Display + Send + Sync)) {
    let counter = EVAL_FAILURES.get_or_init(|| std::sync::atomic::AtomicU64::new(0));
    let count = counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    if should_log_eval_failure(count) {
        record(&format!(
            "UI event eval failed ({context}, #{count}): {error}"
        ));
    }
}

/// Throttled counter for cooldown-dropped window-control messages
/// (audit D3): a dropped `close`/`menu:adblock`/`open-logs` used to
/// vanish silently, so a spam loop — or a legitimately fast second
/// click — left no trace. Same policy as `log_eval_failure` (first,
/// then every 100th), informational channel so a drop never
/// masquerades as `last_error` on the recovery screen. One counter
/// across all message kinds: the point is a bounded, diagnosable
/// trace, not per-kind analytics.
static COOLDOWN_DROPS: OnceLock<std::sync::atomic::AtomicU64> = OnceLock::new();

pub fn log_cooldown_drop(msg: &str) {
    let counter = COOLDOWN_DROPS.get_or_init(|| std::sync::atomic::AtomicU64::new(0));
    let count = counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    if should_log_eval_failure(count) {
        record_info(&format!("cooldown drop {msg} (#{count})"));
    }
}

pub fn init(path: PathBuf) {
    let bytes_written = std::fs::metadata(&path).map_or(0, |meta| meta.len());
    let _ = LOG.set(Mutex::new(Log {
        path,
        last: None,
        file: None,
        bytes_written,
        rotation_failed_records: 0,
        write_failures: 0,
    }));
}

/// Audit F2: install a panic hook that records the panic payload and
/// location to the diagnostic log. Release builds run without a console
/// (`windows_subsystem = "windows"`), so a panic otherwise vanishes: in a
/// COM callback it risks being an unwind across an `extern "system"` FFI
/// boundary, and in a detached thread (stats saver, list refresh, top-edge
/// watcher) it silently kills that thread with no trace in `desktop.log`.
/// The hook uses `try_lock` on the log mutex: `record` itself takes the
/// same mutex, so a panic while holding it would otherwise deadlock the
/// hook. A lost record is still echoed to stderr (debug builds). Audit D6:
/// a poisoned mutex (panic inside `record`) returns `Err(Poisoned)` from
/// `try_lock` — recover via `into_inner()` like `record()` does, so the
/// panic-during-logging case is exactly the one that still records.
/// Best-effort stderr echo for the logging paths (audit follow-up F4):
/// `eprintln!` *panics* when the write to stderr fails (std's `_eprint`
/// expects success), so a closed terminal / broken pipe in a debug build
/// would unwind — or, inside the panic hook itself, abort before the file
/// record is written. Logging must never panic: ignore the result.
/// (No console in release builds — this is still a no-op there.)
fn echo_stderr(message: &str) {
    use std::io::Write as _;
    let _ = writeln!(std::io::stderr(), "{message}");
}

pub fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let location = info
            .location()
            .map(|loc| format!("{}:{}:{}", loc.file(), loc.line(), loc.column()))
            .unwrap_or_else(|| "<unknown location>".to_owned());
        let payload = panic_payload_string(info.payload());
        let message = format!("panic at {location}: {payload}");
        echo_stderr(&message);
        if let Some(log) = LOG.get() {
            // Never block (or deadlock) from inside a panic: try once,
            // non-blocking. Poisoned is recoverable (into_inner); only a
            // live holder (WouldBlock) drops the record.
            match log.try_lock() {
                Ok(mut guard) => record_into(&mut guard, &message),
                Err(error) => {
                    if let std::sync::TryLockError::Poisoned(poisoned) = error {
                        record_into(&mut poisoned.into_inner(), &message);
                    }
                }
            }
        }
    }));
}

/// Render a panic payload. Split over `&dyn Any` (audit D4) so the hook's
/// branches are unit-testable without constructing a `PanicHookInfo`.
fn panic_payload_string(payload: &dyn std::any::Any) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_owned()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "<non-string panic payload>".to_owned()
    }
}

pub fn record(message: &str) {
    echo_stderr(message);
    let Some(log) = LOG.get() else { return };
    // Recover from poisoning like every other module: diagnostics must keep
    // working precisely when something else panicked while holding the lock.
    let mut log = log.lock().unwrap_or_else(|error| error.into_inner());
    record_into(&mut log, message);
}

/// Informational log line (audit N2): appended to `desktop.log` but never
/// stored as `last_error`, so a startup diagnostic line (e.g. the bundled
/// uBOL version) cannot masquerade as the failure detail shown on the
/// recovery screen. Use only for non-error notices.
pub fn record_info(message: &str) {
    echo_stderr(message);
    let Some(log) = LOG.get() else { return };
    let mut log = log.lock().unwrap_or_else(|error| error.into_inner());
    record_into_info(&mut log, message);
}

/// Write one message into `log`, rotating to `.log.1` once the file exceeds
/// [`MAX_LOG_BYTES`]. Split out so tests can drive it against a temp path.
fn record_into(log: &mut Log, message: &str) {
    record_into_inner(log, message, true);
}

/// Informational variant (audit N2): same write path, but `last` (the
/// `last_error` detail) is left untouched.
fn record_into_info(log: &mut Log, message: &str) {
    record_into_inner(log, message, false);
}

fn record_into_inner(log: &mut Log, message: &str, is_error: bool) {
    // Local-time conversion needs a tz database; UTC ISO-8601 stays readable and dependency-free.
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    let stamp = format_timestamp(seconds);
    // Audit M-3: avoid the fresh allocation when the message is already a
    // single line (the common case) — one `contains` scan instead of a
    // per-record `chars().map().collect()`.
    let single_line: std::borrow::Cow<'_, str> = if message.contains(['\r', '\n']) {
        std::borrow::Cow::Owned(
            message
                .chars()
                .map(|c| if c == '\r' || c == '\n' { ' ' } else { c })
                .collect(),
        )
    } else {
        std::borrow::Cow::Borrowed(message)
    };
    if is_error {
        log.last = Some(single_line.chars().take(MAX_DETAIL_CHARS).collect());
    }

    // Rotation is decided by the in-memory byte counter (M-3), and a failed
    // rename is retried every ROTATION_RETRY_RECORDS records while over the
    // cap (L-8) instead of once ever — a locked log then recovers when the
    // holder lets go instead of growing unbounded for the session.
    let over_cap = log.bytes_written > MAX_LOG_BYTES;
    let due_retry = log.rotation_failed_records >= ROTATION_RETRY_RECORDS;
    if over_cap && (log.rotation_failed_records == 0 || due_retry) {
        // Close our append handle first so the rename (and the truncate
        // fallback) operates on the file we are about to reopen.
        log.file = None;
        match fs::rename(&log.path, log.path.with_extension("log.1")) {
            Ok(()) => {
                log.bytes_written = 0;
                log.rotation_failed_records = 0;
            }
            Err(err) => {
                log.rotation_failed_records = 1;
                echo_stderr(&format!("Log rotation failed ({err}); truncating in place"));
                match OpenOptions::new()
                    .write(true)
                    .truncate(true)
                    .open(&log.path)
                {
                    Ok(_) => log.bytes_written = 0,
                    Err(_) => log.bytes_written = MAX_LOG_BYTES + 1,
                }
            }
        }
    } else if over_cap {
        log.rotation_failed_records = log.rotation_failed_records.saturating_add(1);
    } else {
        log.rotation_failed_records = 0;
    }

    // Keep one append handle open (M-3) instead of metadata+open per record.
    if log.file.is_none() {
        log.file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log.path)
            .ok();
    }
    // Audit F18: a failed write used to be invisible — `bytes_written`
    // never advanced, so rotation never triggered, and `last` still showed
    // the line, masking the loss in the recovery UI. Count the failure,
    // drop the handle so the next record retries a fresh open, and fold
    // the count into `last_error` below.
    if let Some(file) = log.file.as_mut() {
        if writeln!(file, "{stamp} {single_line}").is_ok() {
            log.bytes_written = log
                .bytes_written
                .saturating_add((stamp.len() + 1 + single_line.len() + 1) as u64);
            // Audit N2: a successful write clears the failure streak, so the
            // "[N log write(s) failed]" suffix never pins to later details.
            log.write_failures = 0;
        } else {
            log.write_failures = log.write_failures.saturating_add(1);
            log.file = None;
        }
    } else {
        log.write_failures = log.write_failures.saturating_add(1);
    }
    if is_error && log.write_failures > 0 {
        if let Some(last) = log.last.as_mut() {
            *last = format!(
                "{} [{} log write(s) failed]",
                last.chars().take(MAX_DETAIL_CHARS).collect::<String>(),
                log.write_failures
            );
        }
    }
}

/// Format Unix seconds as UTC ISO-8601 (`YYYY-MM-DDTHH:MM:SSZ`) with no date crate.
fn format_timestamp(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// Days since 1970-01-01 to a proleptic Gregorian date (Howard Hinnant's algorithm).
fn civil_from_days(z_in: i64) -> (i64, u32, u32) {
    let z = z_in + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

pub fn last_error() -> Option<String> {
    LOG.get()?
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .last
        .clone()
}

pub fn log_dir() -> Option<PathBuf> {
    LOG.get()?
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .path
        .parent()
        .map(std::path::Path::to_path_buf)
}

#[cfg(test)]
mod tests {
    use super::{
        format_timestamp, record_into, should_log_eval_failure, Log, MAX_LOG_BYTES,
        ROTATION_RETRY_RECORDS,
    };
    use std::path::PathBuf;

    fn test_log(path: PathBuf, bytes_written: u64) -> Log {
        Log {
            path,
            last: None,
            file: None,
            bytes_written,
            rotation_failed_records: 0,
            write_failures: 0,
        }
    }

    #[test]
    fn eval_failure_logging_is_throttled_but_not_once_ever() {
        // Audit L-2: first failure always logs; then only every 100th.
        assert!(should_log_eval_failure(1));
        for count in [2, 3, 99, 101, 199] {
            assert!(
                !should_log_eval_failure(count),
                "count {count} must stay silent"
            );
        }
        for count in [100, 200, 10_000] {
            assert!(should_log_eval_failure(count), "count {count} must log");
        }
    }

    #[test]
    fn timestamps_are_utc_iso8601_including_leap_day() {
        assert_eq!(format_timestamp(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_timestamp(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(format_timestamp(951_825_600), "2000-02-29T12:00:00Z");
        // 2100 is not a leap year.
        assert_eq!(format_timestamp(4_102_444_800), "2100-01-01T00:00:00Z");
    }

    #[test]
    fn log_rotates_once_past_the_size_cap() {
        let dir = std::env::temp_dir().join(format!("everglow-log-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("desktop.log");
        let rotated = path.with_extension("log.1");
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&rotated);
        // Pre-fill just past the cap, then record one line: the oversized file
        // must land at .log.1 and the new line starts a fresh desktop.log.
        std::fs::write(&path, vec![b'x'; (MAX_LOG_BYTES + 1) as usize]).unwrap();
        let mut log = test_log(path.clone(), MAX_LOG_BYTES + 1);
        record_into(&mut log, "after rotation");
        assert!(rotated.exists(), "oversized log rotated to .log.1");
        assert_eq!(
            std::fs::metadata(&rotated).unwrap().len(),
            MAX_LOG_BYTES + 1
        );
        let fresh = std::fs::read_to_string(&path).unwrap();
        assert!(
            fresh.contains("after rotation"),
            "new line in fresh log: {fresh}"
        );
        assert_eq!(log.last.as_deref(), Some("after rotation"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn poisoned_lock_still_records() {
        use std::sync::Mutex;
        let path: PathBuf =
            std::env::temp_dir().join(format!("everglow-log-poison-{}.log", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mutex = Mutex::new(test_log(path.clone(), 0));
        // Poison the mutex: panic while holding it.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = mutex.lock().unwrap();
            panic!("intentional poison for test");
        }));
        assert!(mutex.is_poisoned());
        // House-style recovery must still write the line.
        {
            let mut log = mutex.lock().unwrap_or_else(|e| e.into_inner());
            record_into(&mut log, "survived poison");
        }
        // The block above dropped the guard (closing the kept handle), so
        // the file can be read back without a sharing violation.
        let contents = std::fs::read_to_string(&path).unwrap();
        assert!(
            contents.contains("survived poison"),
            "log contents: {contents}"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn failed_rotation_retries_instead_of_giving_up() {
        // Audit L-8: rotation must not give up for the session after one
        // failed rename. Force one by occupying the .log.1 target with a
        // directory (Windows rename onto a directory fails), then free it
        // and confirm the retry (now due) rotates successfully.
        let dir = std::env::temp_dir().join(format!("everglow-log-retry-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("desktop.log");
        let rotated = path.with_extension("log.1");
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir_all(&rotated);
        std::fs::write(&path, vec![b'x'; (MAX_LOG_BYTES + 1) as usize]).unwrap();
        std::fs::create_dir_all(&rotated).unwrap();
        let mut log = test_log(path.clone(), MAX_LOG_BYTES + 1);
        record_into(&mut log, "while locked");
        assert!(
            log.rotation_failed_records >= 1,
            "failed rotation must be remembered, not cleared"
        );
        // Free the target: after the retry interval the rotation succeeds.
        std::fs::remove_dir(&rotated).unwrap();
        log.bytes_written = MAX_LOG_BYTES + 1;
        log.rotation_failed_records = ROTATION_RETRY_RECORDS;
        record_into(&mut log, "after unlock");
        assert!(rotated.exists(), "retry must rotate once the lock clears");
        assert_eq!(log.rotation_failed_records, 0);
        drop(log);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn write_failures_are_counted_and_surfaced() {
        // Audit F18: a log path that cannot be opened (parent blocked by a
        // regular file) must count failures and surface the count in
        // `last`, instead of silently swallowing lines.
        let dir = std::env::temp_dir().join(format!("everglow-log-fail-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let blocker_file = dir.join("blocking-file");
        std::fs::write(&blocker_file, b"x").unwrap();
        let path = blocker_file.join("desktop.log");
        let mut log = test_log(path, 0);
        record_into(&mut log, "first lost line");
        assert_eq!(log.write_failures, 1);
        assert!(
            log.last
                .as_deref()
                .is_some_and(|last| last.contains("1 log write(s) failed")),
            "failure count must surface in last: {:?}",
            log.last
        );
        record_into(&mut log, "second lost line");
        assert_eq!(log.write_failures, 2);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn info_lines_never_become_last_error_and_failures_reset() {
        // Audit N2: informational lines (bundled-version notice) must not
        // pollute `last_error`, and a successful write clears the failure
        // streak so the suffix never pins to later details.
        use super::record_into_info;
        let dir = std::env::temp_dir().join(format!("everglow-log-info-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("desktop.log");
        let _ = std::fs::remove_file(&path);
        let mut log = test_log(path.clone(), 0);
        record_into(&mut log, "real error detail");
        assert_eq!(log.last.as_deref(), Some("real error detail"));
        record_into_info(&mut log, "Bundled uBOL extension version: 1.2.3");
        assert_eq!(
            log.last.as_deref(),
            Some("real error detail"),
            "info line must not replace last_error"
        );
        // Failure streak resets on success.
        log.write_failures = 3;
        record_into(&mut log, "recovered line");
        assert_eq!(log.write_failures, 0);
        assert_eq!(log.last.as_deref(), Some("recovered line"));
        drop(log);
        let contents = std::fs::read_to_string(&path).unwrap();
        assert!(contents.contains("Bundled uBOL extension version: 1.2.3"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn panic_payloads_are_rendered_for_the_hook() {
        // Audit F2/D4: drive the hook's own renderer over `&dyn Any` —
        // &str and String payloads round-trip; anything else must not
        // panic the hook itself.
        use super::panic_payload_string;
        assert_eq!(
            panic_payload_string(&"hook payload test"),
            "hook payload test"
        );
        assert_eq!(
            panic_payload_string(&"formatted 42".to_owned()),
            "formatted 42"
        );
        assert_eq!(panic_payload_string(&42u32), "<non-string panic payload>");
    }
}
