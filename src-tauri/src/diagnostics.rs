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
}

static LOG: OnceLock<Mutex<Log>> = OnceLock::new();

macro_rules! log_error {
    ($($arg:tt)*) => {
        $crate::diagnostics::record(&format!($($arg)*))
    };
}

pub fn init(path: PathBuf) {
    let bytes_written = std::fs::metadata(&path).map_or(0, |meta| meta.len());
    let _ = LOG.set(Mutex::new(Log {
        path,
        last: None,
        file: None,
        bytes_written,
        rotation_failed_records: 0,
    }));
}

pub fn record(message: &str) {
    eprintln!("{message}");
    let Some(log) = LOG.get() else { return };
    // Recover from poisoning like every other module: diagnostics must keep
    // working precisely when something else panicked while holding the lock.
    let mut log = log.lock().unwrap_or_else(|error| error.into_inner());
    record_into(&mut log, message);
}

/// Write one message into `log`, rotating to `.log.1` once the file exceeds
/// [`MAX_LOG_BYTES`]. Split out so tests can drive it against a temp path.
fn record_into(log: &mut Log, message: &str) {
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
    log.last = Some(single_line.chars().take(MAX_DETAIL_CHARS).collect());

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
                eprintln!("Log rotation failed ({err}); truncating in place");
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
    if let Some(file) = log.file.as_mut() {
        if writeln!(file, "{stamp} {single_line}").is_ok() {
            log.bytes_written = log
                .bytes_written
                .saturating_add((stamp.len() + 1 + single_line.len() + 1) as u64);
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
    use super::{format_timestamp, record_into, Log, MAX_LOG_BYTES, ROTATION_RETRY_RECORDS};
    use std::path::PathBuf;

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
        let mut log = Log {
            path: path.clone(),
            last: None,
            file: None,
            bytes_written: MAX_LOG_BYTES + 1,
            rotation_failed_records: 0,
        };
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
        let mutex = Mutex::new(Log {
            path: path.clone(),
            last: None,
            file: None,
            bytes_written: 0,
            rotation_failed_records: 0,
        });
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
        let mut log = Log {
            path: path.clone(),
            last: None,
            file: None,
            bytes_written: MAX_LOG_BYTES + 1,
            rotation_failed_records: 0,
        };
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
}
