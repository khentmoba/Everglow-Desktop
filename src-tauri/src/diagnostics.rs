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
}

static LOG: OnceLock<Mutex<Log>> = OnceLock::new();

macro_rules! log_error {
    ($($arg:tt)*) => {
        $crate::diagnostics::record(&format!($($arg)*))
    };
}

pub fn init(path: PathBuf) {
    let _ = LOG.set(Mutex::new(Log { path, last: None }));
}

pub fn record(message: &str) {
    eprintln!("{message}");
    let Some(log) = LOG.get() else { return };
    let Ok(mut log) = log.lock() else { return };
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
        let _ = fs::rename(&log.path, log.path.with_extension("log.1"));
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
    LOG.get()?.lock().ok()?.last.clone()
}

pub fn log_dir() -> Option<PathBuf> {
    LOG.get()?
        .lock()
        .ok()?
        .path
        .parent()
        .map(std::path::Path::to_path_buf)
}

#[cfg(test)]
mod tests {
    use super::format_timestamp;

    #[test]
    fn timestamps_are_utc_iso8601_including_leap_day() {
        assert_eq!(format_timestamp(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_timestamp(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(format_timestamp(951_825_600), "2000-02-29T12:00:00Z");
        // 2100 is not a leap year.
        assert_eq!(format_timestamp(4_102_444_800), "2100-01-01T00:00:00Z");
    }
}
