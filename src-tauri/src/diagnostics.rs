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

struct Log {
    path: PathBuf,
    last: Option<String>,
    /// `true` once the current oversized-file rotation has been attempted and
    /// failed, so a locked log doesn't retry the rename on every record.
    rotation_failed: bool,
}

static LOG: OnceLock<Mutex<Log>> = OnceLock::new();

macro_rules! log_error {
    ($($arg:tt)*) => {
        $crate::diagnostics::record(&format!($($arg)*))
    };
}

pub fn init(path: PathBuf) {
    let _ = LOG.set(Mutex::new(Log {
        path,
        last: None,
        rotation_failed: false,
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
    let single_line: String = message
        .chars()
        .map(|c| if c == '\r' || c == '\n' { ' ' } else { c })
        .collect();
    log.last = Some(single_line.chars().take(MAX_DETAIL_CHARS).collect());
    if fs::metadata(&log.path).is_ok_and(|meta| meta.len() > MAX_LOG_BYTES) {
        match fs::rename(&log.path, log.path.with_extension("log.1")) {
            Ok(()) => log.rotation_failed = false,
            Err(err) => {
                // The rename fails when the log is held open (editor/tail,
                // AV scanning). Previously the error was swallowed and every
                // later record re-failed the rename and kept appending past
                // the cap. Fall back to truncating in place once; if the
                // file is genuinely unwritable that fails too, so remember
                // the attempt and stop retrying until a record fits again.
                if !log.rotation_failed {
                    log.rotation_failed = true;
                    eprintln!("Log rotation failed ({err}); truncating in place");
                    let _ = OpenOptions::new()
                        .write(true)
                        .truncate(true)
                        .open(&log.path);
                }
            }
        }
    } else {
        log.rotation_failed = false;
    }
    let _ = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log.path)
        .and_then(|mut file| writeln!(file, "{stamp} {single_line}"));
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
    use super::{format_timestamp, record_into, Log, MAX_LOG_BYTES};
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
            rotation_failed: false,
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
            rotation_failed: false,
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
        let contents = std::fs::read_to_string(&path).unwrap();
        assert!(
            contents.contains("survived poison"),
            "log contents: {contents}"
        );
        let _ = std::fs::remove_file(&path);
    }
}
