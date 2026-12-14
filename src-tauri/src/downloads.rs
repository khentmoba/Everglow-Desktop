//! Downloads get a save dialog and a completion event instead of WebView2's silent
//! default. Verification mode records the chosen destination and completion under the
//! isolated verify dir, mirroring the external-link record in `popups`.
use std::{
    fs::OpenOptions,
    io::Write,
    path::{Path, PathBuf},
    sync::{atomic::Ordering, Arc, Mutex},
};
use tauri::WebviewWindow;
use webview2_com::{
    take_pwstr, DownloadStartingEventHandler, Microsoft::Web::WebView2::Win32::*,
    StateChangedEventHandler,
};
use windows::{
    core::{Interface, HSTRING, PWSTR},
    Win32::{
        Foundation::HWND,
        System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER},
        UI::Shell::{
            FOLDERID_Downloads, FileSaveDialog, IFileSaveDialog, IShellItem, SHGetKnownFolderItem,
            FOS_OVERWRITEPROMPT, KF_FLAG_DEFAULT, SIGDN_FILESYSPATH,
        },
    },
};

/// Throttle for download-handler COM failure logs: first failure and every
/// 1,000th thereafter. Pure so the policy is unit-testable (the COM failure
/// itself is not), mirroring main.rs's request-inspection throttle.
fn should_log_download_failure(count: u64) -> bool {
    count == 1 || count.is_multiple_of(1_000)
}

const MAX_FILENAME_CHARS: usize = 200;
const RESERVED_STEMS: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

fn sanitize_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    let cleaned = cleaned.trim().trim_matches('.');
    let cleaned = if cleaned.is_empty() {
        "everglow-download".to_owned()
    } else {
        cleaned.to_owned()
    };
    // Windows device names (CON, NUL, COM1...) and near-MAX_PATH names make
    // SetFileName fail, which the caller then misreads as a user cancel.
    // Windows path normalization strips trailing spaces/dots from each
    // component, so `"CON .txt"` still resolves to the CON device: compare
    // the stem with trailing spaces trimmed, or the reserved check is
    // bypassed. (The stem is split at the first `.`, so no dot arm needed.)
    let stem = cleaned
        .split('.')
        .next()
        .unwrap_or(&cleaned)
        .trim_end_matches(' ');
    let mut result = if RESERVED_STEMS
        .iter()
        .any(|reserved| stem.eq_ignore_ascii_case(reserved))
    {
        format!("_{cleaned}")
    } else {
        cleaned
    };
    if result.chars().count() > MAX_FILENAME_CHARS {
        // Cap total length, truncating the extension first so an over-long
        // extension cannot leave a name that is only ".<ext>".
        let (stem, extension) = match result.rfind('.') {
            Some(dot) if dot > 0 => (result[..dot].to_owned(), result[dot + 1..].to_owned()),
            _ => (result.clone(), String::new()),
        };
        let ext_budget = (MAX_FILENAME_CHARS / 4).min(extension.chars().count());
        let extension: String = extension.chars().take(ext_budget).collect();
        let ext_len = if extension.is_empty() {
            0
        } else {
            extension.chars().count() + 1
        };
        let stem_budget = MAX_FILENAME_CHARS.saturating_sub(ext_len);
        let stem_part: String = stem.chars().take(stem_budget).collect();
        result = if extension.is_empty() {
            stem_part
        } else {
            format!("{stem_part}.{extension}")
        };
    }
    result
}

/// The filename WebView2 suggests, falling back to the URL's last segment.
fn download_filename(suggested: &str, uri: &str) -> String {
    if let Some(name) = Path::new(suggested).file_name().and_then(|n| n.to_str()) {
        if !name.is_empty() {
            return sanitize_filename(name);
        }
    }
    if let Ok(url) = url::Url::parse(uri) {
        if let Some(segment) = url.path_segments().and_then(|mut s| s.next_back()) {
            if !segment.is_empty() {
                let decoded = percent_decode(segment).unwrap_or_else(|| segment.to_owned());
                return sanitize_filename(&decoded);
            }
        }
    }
    "everglow-download".to_owned()
}

fn percent_decode(segment: &str) -> Option<String> {
    let bytes = segment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = segment.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// First free path for `filename` in `dir`, suffixing ` (1)`, ` (2)`, … on collisions.
/// `create` reserves the chosen path by creating it empty, so concurrent
/// same-name downloads cannot both pick it (the exists-check alone is a
/// TOCTOU race between the check and WebView2 creating the file). An
/// interrupted verify-mode download leaves the 0-byte placeholder behind
/// (test-dir litter only; production uses the save dialog). Non-collision
/// errors (e.g. unwritable dir) fall back to the first candidate so the
/// download still proceeds.
fn unique_path(dir: &Path, filename: &str) -> PathBuf {
    let stem = Path::new(filename)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("download");
    let extension = Path::new(filename)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    for n in 0..10_000u32 {
        let name = if n == 0 {
            filename.to_owned()
        } else if extension.is_empty() {
            format!("{stem} ({n})")
        } else {
            format!("{stem} ({n}).{extension}")
        };
        let candidate = dir.join(name);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(_) => return candidate,
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => {
                // Unwritable dir or other failure: fall back to the first
                // nonexistent candidate so the download still proceeds.
                return candidate;
            }
        }
    }
    // 10k collisions means the verify dir is pre-filled or wedged; rather
    // than spin (or overflow the counter), fall back to a timestamped name,
    // collision-checked with the same create_new reservation.
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let stamped = |suffix: u32| {
        if extension.is_empty() {
            format!("{stem} ({stamp}-{suffix})")
        } else {
            format!("{stem} ({stamp}-{suffix}).{extension}")
        }
    };
    for suffix in 0..10_000u32 {
        let candidate = dir.join(stamped(suffix));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(_) => return candidate,
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return candidate,
        }
    }
    dir.join(stamped(0))
}

fn verify_downloads_dir(fallback_dir: &Path) -> PathBuf {
    std::env::var_os("EVERGLOW_VERIFY_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| fallback_dir.to_path_buf())
        .join("downloads")
}

/// Outcome of the modal save dialog. A dialog-layer failure used to look
/// exactly like a user cancel, so the download died silently with no
/// feedback; the caller now reports `Failed` through the status line.
enum SavePath {
    Path(PathBuf),
    Cancelled,
    Failed,
}

/// Modal save dialog owned by the Everglow window.
fn prompt_save_path(owner: HWND, filename: &str) -> SavePath {
    unsafe {
        let dialog: IFileSaveDialog =
            match CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER) {
                Ok(dialog) => dialog,
                Err(err) => {
                    log_error!("Download save dialog: {err}");
                    return SavePath::Failed;
                }
            };
        if let Err(err) = dialog.SetFileName(&HSTRING::from(filename)) {
            log_error!("Download save dialog filename: {err}");
            return SavePath::Failed;
        }
        if let Err(err) = dialog.SetTitle(&HSTRING::from("Save download")) {
            log_error!("Download save dialog title: {err}");
            return SavePath::Failed;
        }
        // Without FOS_OVERWRITEPROMPT the default dialog silently confirms
        // overwriting an existing file the user picked.
        if let Err(err) = dialog.SetOptions(FOS_OVERWRITEPROMPT) {
            log_error!("Download save dialog options: {err}");
            return SavePath::Failed;
        }
        // Audit L-9: without a default folder the dialog opens wherever the
        // common-dialog default points (process cwd / install dir). Point it
        // at the user's Downloads folder; a lookup failure just keeps the
        // shell default instead of failing the download.
        match SHGetKnownFolderItem::<IShellItem>(&FOLDERID_Downloads, KF_FLAG_DEFAULT, None) {
            Ok(downloads_folder) => {
                if let Err(err) = dialog.SetDefaultFolder(&downloads_folder) {
                    log_error!("Download save dialog default folder: {err}");
                }
            }
            Err(err) => {
                log_error!("Download save dialog downloads folder: {err}");
            }
        }
        match dialog.Show(Some(owner)) {
            Ok(()) => {}
            Err(err) => {
                // 0x800704C7 is ERROR_OPERATION_ABORTED: the user pressed Cancel.
                if err.code().0 == 0x8007_04C7_u32 as i32 {
                    return SavePath::Cancelled;
                }
                log_error!("Download save dialog: {err}");
                return SavePath::Failed;
            }
        }
        let Some(item) = dialog.GetResult().ok() else {
            log_error!("Download save dialog: no result item");
            return SavePath::Failed;
        };
        let Some(path) = item.GetDisplayName(SIGDN_FILESYSPATH).ok() else {
            log_error!("Download save dialog: no file path in result");
            return SavePath::Failed;
        };
        SavePath::Path(PathBuf::from(take_pwstr(path)))
    }
}

fn record_download(dir: &Path, path: &Path) {
    // Audit (bugs/perf/reliability) F4 / review F7: a failed verify marker
    // used to vanish (`let _ = writeln!`, open via `if let Ok` with no
    // log), so a record failure surfaced only as a mystery E2E timeout.
    // Log both failure arms like the sibling verify markers
    // (`open_log_folder` does) — one line turns a timeout hunt into a log
    // grep.
    let record = OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("downloads.txt"))
        .and_then(|mut file| writeln!(file, "{}", path.display()));
    if let Err(err) = record {
        log_error!("Record download marker {path:?}: {err}");
    }
}

fn notify(window: &WebviewWindow, state: &str, filename: &str) {
    let detail = serde_json::json!({ "state": state, "filename": filename });
    // Audit L-3: log (throttled) instead of discarding a lost notification.
    if let Err(err) = window.eval(format!(
        "window.dispatchEvent(new CustomEvent('everglow-download-state', {{detail:{detail}}}))"
    )) {
        static NOTIFY_FAILURES: std::sync::OnceLock<std::sync::atomic::AtomicU64> =
            std::sync::OnceLock::new();
        let count = NOTIFY_FAILURES
            .get_or_init(|| std::sync::atomic::AtomicU64::new(0))
            .fetch_add(1, Ordering::Relaxed)
            + 1;
        if count == 1 || count.is_multiple_of(100) {
            log_error!("Download notification eval failed (#{count}): {err}");
        }
    }
}

static DOWNLOAD_FAILURES: std::sync::OnceLock<std::sync::atomic::AtomicU64> =
    std::sync::OnceLock::new();

/// Log a download-handler COM failure, throttled (first + every 1,000th).
fn log_download_failure(context: &str, err: &windows::core::Error) {
    use std::sync::atomic::Ordering;
    let counter = DOWNLOAD_FAILURES.get_or_init(|| std::sync::atomic::AtomicU64::new(0));
    let count = counter.fetch_add(1, Ordering::Relaxed) + 1;
    if should_log_download_failure(count) {
        log_error!("Download handler {context} failed (#{count}): {err}");
    }
}

/// Audit C2: cancel+handled is the fail-visibly contract for a broken
/// download handler. If either COM call fails, the download proceeds via
/// the browser default while the page was told it was interrupted —
/// contradictory UI. Log throttled (existing `log_download_failure`)
/// instead of discarding the results. When *both* fail the download
/// fails open to the unmanaged default path, so that double failure is
/// escalated unthrottled — it must be diagnosable on first occurrence,
/// not hidden behind the 1/1000 throttle. `unsafe` like the handler
/// body that calls it (the COM setters are unsafe fns in this crate).
unsafe fn cancel_download(args: &ICoreWebView2DownloadStartingEventArgs) {
    let cancel_err = args.SetCancel(true).err();
    let handled_err = args.SetHandled(true).err();
    if let Some(err) = &cancel_err {
        log_download_failure("SetCancel (deny)", err);
    }
    if let Some(err) = &handled_err {
        log_download_failure("SetHandled (deny)", err);
    }
    if let (Some(cancel_err), Some(handled_err)) = (&cancel_err, &handled_err) {
        log_error!(
            "Download handler failed open: SetCancel ({cancel_err}) and SetHandled ({handled_err}) both failed — download continuing unmanaged via the browser default"
        );
    }
}

pub fn install(
    view: &tauri::webview::PlatformWebview,
    window: WebviewWindow,
    verify: bool,
    fallback_dir: PathBuf,
) -> windows::core::Result<()> {
    unsafe {
        let core = view.controller().CoreWebView2()?;
        // DownloadStarting arrived in ICoreWebView2_4. On an older runtime
        // the cast fails: log and skip the handler instead of bricking
        // startup (unlike protection, downloads don't warrant a hard fail).
        // The runtime auto-updates, so this only bites transiently.
        let core = match core.cast::<ICoreWebView2_4>() {
            Ok(core) => core,
            Err(err) => {
                log_error!("Download handler unavailable on this WebView2 runtime ({err}); downloads use the browser default");
                return Ok(());
            }
        };
        let mut token = 0;
        core.add_DownloadStarting(
            &DownloadStartingEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else { return Ok(()) };
                // A COM failure here must not propagate: WebView2 treats the
                // event as unhandled and silently uses its browser default
                // (user's Downloads folder, no prompt, no page event). Fail
                // visibly instead: cancel the download and tell the page.
                let operation = match args.DownloadOperation() {
                    Ok(operation) => operation,
                    Err(err) => {
                        log_download_failure("DownloadOperation", &err);
                        cancel_download(&args);
                        notify(&window, "interrupted", "download");
                        return Ok(());
                    }
                };
                let mut suggested = PWSTR::null();
                if let Err(err) = args.ResultFilePath(&mut suggested) {
                    log_download_failure("ResultFilePath", &err);
                    cancel_download(&args);
                    notify(&window, "interrupted", "download");
                    return Ok(());
                }
                let suggested = take_pwstr(suggested);
                let mut uri = PWSTR::null();
                if let Err(err) = operation.Uri(&mut uri) {
                    log_download_failure("Uri", &err);
                    cancel_download(&args);
                    notify(&window, "interrupted", "download");
                    return Ok(());
                }
                let uri = take_pwstr(uri);
                let filename = download_filename(&suggested, &uri);
                let destination = if verify {
                    let dir = verify_downloads_dir(&fallback_dir);
                    // Audit F6: a failed directory creation used to be
                    // discarded, leaving `unique_path` to hand back an
                    // unwritable candidate and the download to fail
                    // invisibly (a generic E2E timeout). Fail visibly like
                    // the `SavePath::Failed` branch instead.
                    if let Err(err) = std::fs::create_dir_all(&dir) {
                        log_error!("Create verify downloads directory {dir:?}: {err}");
                        notify(&window, "interrupted", &filename);
                        cancel_download(&args);
                        return Ok(());
                    }
                    unique_path(&dir, &filename)
                } else {
                    // Audit L-5 (accepted tradeoff, documented): the COM
                    // save dialog runs synchronously on the WebView2 UI
                    // thread and blocks request inspection/UI events for
                    // its lifetime. It needs the STA/UI thread (the owner
                    // HWND lives there), so it cannot trivially move. A
                    // user who leaves the dialog open freezes the rest of
                    // the app — standard modal behavior, and the same
                    // contract every Win32 app makes. Audit
                    // (bugs/perf/reliability) F3: re-audited here; a
                    // dedicated-STA-thread refactor (dialog on its own
                    // STA thread, completion via `run_on_main_thread` to
                    // `SetResultFilePath`/`SetHandled`) remains the only
                    // fix and is deliberately NOT done in this change —
                    // it reworks the DownloadStarting handler's threading
                    // contract for a documented, standard modal tradeoff.
                    //
                    // No HWND, no dialog: an unowned modal can hide behind
                    // the main window and hang DownloadStarting invisibly.
                    // Fail visibly like a dialog-layer failure instead.
                    let Some(owner) = window.hwnd().ok() else {
                        log_error!("Download save dialog: window handle unavailable");
                        notify(&window, "interrupted", &filename);
                        cancel_download(&args);
                        return Ok(());
                    };
                    match prompt_save_path(owner, &filename) {
                        SavePath::Path(path) => path,
                        SavePath::Cancelled => {
                            // Deliberate user cancel: best-effort, no notify.
                            cancel_download(&args);
                            return Ok(());
                        }
                        SavePath::Failed => {
                            // The dialog itself broke: cancel the download but
                            // tell the user, or the click just vanishes.
                            notify(&window, "interrupted", &filename);
                            cancel_download(&args);
                            return Ok(());
                        }
                    }
                };
                if let Err(err) = args.SetResultFilePath(&HSTRING::from(destination.as_path())) {
                    log_download_failure("SetResultFilePath", &err);
                    cancel_download(&args);
                    notify(&window, "interrupted", &filename);
                    return Ok(());
                }
                if let Err(err) = args.SetHandled(true) {
                    log_download_failure("SetHandled", &err);
                    if let Err(cancel_err) = args.SetCancel(true) {
                        log_download_failure("SetCancel after SetHandled failure", &cancel_err);
                        // Both levers failed: the download continues via
                        // the unmanaged browser default while the page is
                        // told "interrupted". Escalate unthrottled so the
                        // fail-open is diagnosable on first occurrence.
                        log_error!("Download handler failed open: SetHandled ({err}) and SetCancel ({cancel_err}) both failed — download continuing unmanaged via the browser default");
                    }
                    notify(&window, "interrupted", &filename);
                    return Ok(());
                }
                let completed_window = window.clone();
                let completed_filename = filename.clone();
                let completed_destination = destination.clone();
                // Audit F15: the StateChanged token used to be discarded, so
                // each download's handler (capturing window + destination
                // clones) lived until WebView2 GC'd the operation object.
                // Keep the token in a shared cell; on a terminal state
                // remove the handler, mirroring the extension ready-handler
                // pattern. The closure must not deadlock on its own cell:
                // it takes the lock only briefly and registration assigns
                // the token after `add_StateChanged` returns.
                let state_token_cell: Arc<Mutex<Option<i64>>> = Arc::new(Mutex::new(None));
                let handler_token = Arc::clone(&state_token_cell);
                let mut state_token = 0;
                let result = operation.add_StateChanged(
                    &StateChangedEventHandler::create(Box::new(move |sender, _| {
                        let Some(operation) = sender else {
                            return Ok(());
                        };
                        let mut state = COREWEBVIEW2_DOWNLOAD_STATE_IN_PROGRESS;
                        if let Err(err) = operation.State(&mut state) {
                            log_download_failure("StateChanged State", &err);
                            return Ok(());
                        }
                        let terminal = state == COREWEBVIEW2_DOWNLOAD_STATE_COMPLETED
                            || state.0 != COREWEBVIEW2_DOWNLOAD_STATE_IN_PROGRESS.0;
                        if terminal {
                            // Review F5: poison-recovering lock like every
                            // sibling site — a poisoned cell previously
                            // skipped the removal and leaked this handler
                            // (capturing window/filename/destination clones)
                            // for the download's lifetime.
                            let slot = handler_token
                                .lock()
                                .unwrap_or_else(|error| error.into_inner());
                            if let Some(token_value) = *slot {
                                if let Err(err) = operation.remove_StateChanged(token_value) {
                                    log_download_failure("remove_StateChanged", &err);
                                }
                            }
                        }
                        if state == COREWEBVIEW2_DOWNLOAD_STATE_COMPLETED {
                            if verify {
                                let dir = completed_destination
                                    .parent()
                                    .unwrap_or_else(|| Path::new("."));
                                record_download(dir, &completed_destination);
                            }
                            notify(&completed_window, "completed", &completed_filename);
                        } else if state.0 != COREWEBVIEW2_DOWNLOAD_STATE_IN_PROGRESS.0 {
                            log_error!("Download interrupted: {completed_filename}");
                            notify(&completed_window, "interrupted", &completed_filename);
                        }
                        Ok(())
                    })),
                    &mut state_token,
                );
                if result.is_ok() {
                    // Review F5: poison-recovering lock (sibling of the
                    // terminal-state removal above).
                    *state_token_cell
                        .lock()
                        .unwrap_or_else(|error| error.into_inner()) = Some(state_token);
                }
                if let Err(err) = result {
                    // SetHandled already succeeded; the download proceeds but
                    // completion/interruption will never be reported. Log it
                    // (throttled) instead of propagating over the handler.
                    log_download_failure("add_StateChanged", &err);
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
    use super::{download_filename, sanitize_filename, should_log_download_failure, unique_path};

    #[test]
    fn filenames_are_sanitized_and_derived() {
        assert_eq!(sanitize_filename("a<b>c:d.txt"), "a_b_c_d.txt");
        assert_eq!(sanitize_filename("  ..  "), "everglow-download");
        // Windows reserved device names would make SetFileName fail (cancel).
        assert_eq!(sanitize_filename("CON"), "_CON");
        assert_eq!(sanitize_filename("nul.txt"), "_nul.txt");
        assert_eq!(sanitize_filename("COM1.log"), "_COM1.log");
        assert_eq!(sanitize_filename("concert.txt"), "concert.txt");
        // Windows strips trailing spaces from path components, so a stem of
        // "CON " still resolves to the device; the check must trim it.
        assert_eq!(sanitize_filename("CON .txt"), "_CON .txt");
        // Over-long names truncate while preserving the extension.
        let long = format!("{}.mp4", "a".repeat(300));
        let cleaned = sanitize_filename(&long);
        assert!(
            cleaned.chars().count() <= 200,
            "{}",
            cleaned.chars().count()
        );
        assert!(cleaned.ends_with(".mp4"));
        // An over-long extension is truncated too, never left alone.
        let long_ext = format!("file.{}", "x".repeat(300));
        let cleaned = sanitize_filename(&long_ext);
        assert!(
            cleaned.chars().count() <= 200,
            "{}",
            cleaned.chars().count()
        );
        assert!(cleaned.starts_with("file."), "{cleaned}");
        assert_eq!(
            download_filename(
                r"C:\Users\me\Downloads\movie file?.mp4",
                "https://example.test/x"
            ),
            "movie file_.mp4"
        );
        assert_eq!(
            download_filename("", "https://example.test/dir/my%20file.txt?dl=1"),
            "my file.txt"
        );
        assert_eq!(
            download_filename("", "https://example.test/"),
            "everglow-download"
        );
    }

    #[test]
    fn unique_paths_avoid_existing_files() {
        let dir =
            std::env::temp_dir().join(format!("everglow-download-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let first = dir.join("clip.mp4");
        std::fs::write(&first, b"x").unwrap();
        assert_eq!(unique_path(&dir, "clip.mp4"), dir.join("clip (1).mp4"));
        std::fs::write(dir.join("clip (1).mp4"), b"x").unwrap();
        assert_eq!(unique_path(&dir, "clip.mp4"), dir.join("clip (2).mp4"));
        assert_eq!(unique_path(&dir, "fresh"), dir.join("fresh"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn download_failure_log_is_throttled() {
        assert!(should_log_download_failure(1));
        for count in 2..1_000 {
            assert!(
                !should_log_download_failure(count),
                "count {count} must not log"
            );
        }
        assert!(should_log_download_failure(1_000));
    }
}
