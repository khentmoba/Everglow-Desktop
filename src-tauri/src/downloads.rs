//! Downloads get a save dialog and a completion event instead of WebView2's silent
//! default. Verification mode records the chosen destination and completion under the
//! isolated verify dir, mirroring the external-link record in `popups`.
use std::{
    fs::OpenOptions,
    io::Write,
    path::{Path, PathBuf},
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
        UI::Shell::{FileSaveDialog, IFileSaveDialog, SIGDN_FILESYSPATH},
    },
};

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
    if cleaned.is_empty() {
        "everglow-download".to_owned()
    } else {
        cleaned.to_owned()
    }
}

/// The filename WebView2 suggests, falling back to the URL's last segment.
fn download_filename(suggested: &str, uri: &str) -> String {
    if let Some(name) = Path::new(suggested).file_name().and_then(|n| n.to_str()) {
        if !name.is_empty() {
            return sanitize_filename(name);
        }
    }
    if let Ok(url) = url::Url::parse(uri) {
        if let Some(segment) = url.path_segments().and_then(|s| s.last()) {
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
fn unique_path(dir: &Path, filename: &str) -> PathBuf {
    let candidate = dir.join(filename);
    if !candidate.exists() {
        return candidate;
    }
    let stem = Path::new(filename)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("download");
    let extension = Path::new(filename)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    for n in 1.. {
        let name = if extension.is_empty() {
            format!("{stem} ({n})")
        } else {
            format!("{stem} ({n}).{extension}")
        };
        let candidate = dir.join(name);
        if !candidate.exists() {
            return candidate;
        }
    }
    unreachable!("counter overflows only after 2^64 collisions")
}

fn verify_downloads_dir(fallback_dir: &Path) -> PathBuf {
    std::env::var_os("EVERGLOW_VERIFY_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| fallback_dir.to_path_buf())
        .join("downloads")
}

/// Modal save dialog owned by the Everglow window. `None` means the user cancelled
/// (or the dialog could not be shown, which is logged).
fn prompt_save_path(owner: HWND, filename: &str) -> Option<PathBuf> {
    unsafe {
        let dialog: IFileSaveDialog =
            match CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER) {
                Ok(dialog) => dialog,
                Err(err) => {
                    log_error!("Download save dialog: {err}");
                    return None;
                }
            };
        if let Err(err) = dialog.SetFileName(&HSTRING::from(filename)) {
            log_error!("Download save dialog filename: {err}");
            return None;
        }
        if let Err(err) = dialog.SetTitle(&HSTRING::from("Save download")) {
            log_error!("Download save dialog title: {err}");
            return None;
        }
        match dialog.Show(Some(owner)) {
            Ok(()) => {}
            Err(err) => {
                // 0x800704C7 is ERROR_OPERATION_ABORTED: the user pressed Cancel.
                if err.code().0 != 0x8007_04C7_u32 as i32 {
                    log_error!("Download save dialog: {err}");
                }
                return None;
            }
        }
        let item = dialog.GetResult().ok()?;
        let path = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        Some(PathBuf::from(take_pwstr(path)))
    }
}

fn record_download(dir: &Path, path: &Path) {
    if let Ok(mut file) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("downloads.txt"))
    {
        let _ = writeln!(file, "{}", path.display());
    }
}

fn notify(window: &WebviewWindow, state: &str, filename: &str) {
    let detail = serde_json::json!({ "state": state, "filename": filename });
    let _ = window.eval(format!(
        "window.dispatchEvent(new CustomEvent('everglow-download-state', {{detail:{detail}}}))"
    ));
}

pub fn install(
    view: &tauri::webview::PlatformWebview,
    window: WebviewWindow,
    verify: bool,
    fallback_dir: PathBuf,
) -> windows::core::Result<()> {
    unsafe {
        let core = view.controller().CoreWebView2()?;
        // DownloadStarting arrived in ICoreWebView2_4; older runtimes fail the cast and
        // the caller reports that startup::fail with a WebView2 update hint.
        let core = core.cast::<ICoreWebView2_4>()?;
        let mut token = 0;
        core.add_DownloadStarting(
            &DownloadStartingEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else { return Ok(()) };
                let operation = args.DownloadOperation()?;
                let mut suggested = PWSTR::null();
                args.ResultFilePath(&mut suggested)?;
                let suggested = take_pwstr(suggested);
                let mut uri = PWSTR::null();
                operation.Uri(&mut uri)?;
                let uri = take_pwstr(uri);
                let filename = download_filename(&suggested, &uri);
                let destination = if verify {
                    let dir = verify_downloads_dir(&fallback_dir);
                    let _ = std::fs::create_dir_all(&dir);
                    unique_path(&dir, &filename)
                } else {
                    let owner = window.hwnd().unwrap_or(HWND(std::ptr::null_mut()));
                    match prompt_save_path(owner, &filename) {
                        Some(path) => path,
                        None => {
                            args.SetCancel(true)?;
                            args.SetHandled(true)?;
                            return Ok(());
                        }
                    }
                };
                args.SetResultFilePath(&HSTRING::from(destination.as_path()))?;
                args.SetHandled(true)?;
                let completed_window = window.clone();
                let completed_filename = filename.clone();
                let completed_destination = destination.clone();
                let mut state_token = 0;
                operation.add_StateChanged(
                    &StateChangedEventHandler::create(Box::new(move |sender, _| {
                        let Some(operation) = sender else {
                            return Ok(());
                        };
                        let mut state = COREWEBVIEW2_DOWNLOAD_STATE_IN_PROGRESS;
                        operation.State(&mut state)?;
                        if state == COREWEBVIEW2_DOWNLOAD_STATE_COMPLETED {
                            if verify {
                                record_download(
                                    &completed_destination
                                        .parent()
                                        .unwrap_or_else(|| Path::new(".")),
                                    &completed_destination,
                                );
                            }
                            notify(&completed_window, "completed", &completed_filename);
                        } else if state.0 != COREWEBVIEW2_DOWNLOAD_STATE_IN_PROGRESS.0 {
                            log_error!("Download interrupted: {completed_filename}");
                            notify(&completed_window, "interrupted", &completed_filename);
                        }
                        Ok(())
                    })),
                    &mut state_token,
                )?;
                Ok(())
            })),
            &mut token,
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{download_filename, sanitize_filename, unique_path};

    #[test]
    fn filenames_are_sanitized_and_derived() {
        assert_eq!(sanitize_filename("a<b>c:d.txt"), "a_b_c_d.txt");
        assert_eq!(sanitize_filename("  ..  "), "everglow-download");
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
}
