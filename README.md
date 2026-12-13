# Everglow Desktop

Windows Tauri 2 app loading https://everglow-1c6db.web.app/ in its own window. See `package.json` for the current version.

## Use
Open **Everglow Desktop** on the desktop or Start menu. Sign in normally; this app has its own persistent browser profile and does not borrow browser cookies.

The desktop title bar and Everglow menu hide automatically. Move the pointer to the top edge to reveal a dark bar with minimize, maximize/restore, close, and a draggable area (double-click to maximize). It slides and fades in over 220 ms without shifting the page, then slides away after a short delay when you leave. Menus keep it open while in use. Reduced-motion preferences replace the slide with a short fade. **Ctrl+Shift+M** reveals and focuses the menu; **Escape** dismisses the bar. **Ctrl/Cmd+F** opens a find bar; **Ctrl/Cmd** with **+**, **−**, or **0** zooms the page (also in the Everglow menu). Video and F11 fullscreen keep it hidden; leaving fullscreen restores hover reveal.

Menu: **Everglow â†’ Block ads and trackers** pauses/resumes both blocking layers (and reloads the page). The pause is remembered across restarts — the app relaunches paused (window title and menu checkmark say so) until you resume. Popups and external top-level redirects remain denied even when ad blocking is paused. A left-click (or middle-click) on a link to another site opens in your default browser. Downloads ask where to save and report completion in the title bar. **F11** toggles fullscreen; **Refresh Everglow** reloads the site.

## Desktop preferences and recovery

**Everglow > Desktop settings** contains **Always show title bar**, **Remember window layout**, **Always on top**, **Hardware acceleration**, live cumulative blocked/popup counts (kept across launches), **Clear cached files**, and **Open log folder**. Preferences apply immediately (except hardware acceleration, which takes effect after restart) and survive restarts. The adblock pause (toggled from the Everglow menu) is one of those persisted preferences: it survives restarts until resumed. The pinned title bar stays over the page and still hides in fullscreen. Cache clearing removes only WebView2's disk cache; cookies, local storage, and sign-in data remain intact.

Window layout is remembered by default, including the normal window bounds behind a maximized window. Saved bounds are fitted into an available monitor's work area if a display was disconnected or resized. Fullscreen is not restored. Turning off remembered layout returns future launches to the default window size.

Opening the shortcut again restores and focuses the existing window. During startup or a connection failure, it brings the recovery window forward instead. A visible local startup screen appears while protection initializes; failed initialization, unsuccessful navigation, HTTP errors, and a 30-second startup timeout offer **Retry** and **Close Everglow**. Retry reconnects after protection is ready, or restarts initialization if it failed. Remote pages still cannot load before protection is installed. Failures are also appended to `%LOCALAPPDATA%\com.everglow.desktop\desktop.log`, and the recovery screen shows the latest one.

## Blocking
- Brave's open-source `adblock-rust` matcher with a build-time precompiled EasyList and EasyPrivacy snapshot.
- The native lists refresh over HTTPS at most once every 24 hours using conditional `ETag`/`Last-Modified` requests; unchanged lists skip downloading, and failed downloads retain the last usable rules. Stale versioned snapshots are pruned automatically.
- uBlock Origin Lite **Complete** mode adds generic/site-specific cosmetic filtering, procedural filtering, scriptlets and resource replacements.
- Native interception covers document/iframe/service-worker/shared-worker request sources.
- Only our bundled extension is enabled/disabled by the menu, not WebView2's built-in PDF extension.
- The app waits for the extension's initial filter/script registration before opening Everglow.
- Remote pages receive no Tauri capabilities. The main-document WebView2 bridges accept a fixed update-check message from the production Everglow origin and fixed window-control actions from the exact Everglow website/login origins. Window controls accept no URLs, scripts, paths, or arbitrary commands. Frames cannot send these main-document messages. Navigation remains limited to Everglow and installed extension pages; the extension startup handshake is unchanged.

**This is strong layered ad blocking, not an identical implementation of Brave Shields.** WebView2 is not Brave. Browser-level fingerprint protection, CNAME uncloaking, all Brave-specific heuristics and every streaming site's anti-adblock behavior are not guaranteed.

## Updates
Everglow loads from the live website, not a frozen bundled copy. Its existing update banner still works: restart/refresh when it offers a newer build; movies are not forcefully interrupted.

The desktop app itself updates natively since 0.2.0. Version 0.3.0 connects the website entrance and Dashboard to that same updater. It checks about 10 seconds after launch, again periodically during long sessions, or on demand through **Everglow > Check for Updates** and the website's **Check for desktop updates** button.

Automatic update checks are silent. An available update adds a small badge to the Everglow menu and opens an Everglow-styled update card showing the release notes when the feed provides them, with **Download update**, inline download progress, and then **Restart to update**. The card stays out of the way during fullscreen video and can be dismissed with **Later**; reopening the menu always shows the current action. A manual check opens the menu to show its result. Downloading never restarts the app, and no update dialogs interrupt playback. Only the explicit restart action installs the signature-verified download.

The verified download stays in memory until the app closes. Duplicate requests cannot start simultaneous operations. Failed downloads never become installable, and failed installation retains the verified download for another attempt. All update errors appear in the menu with a retry action.

Desktop and website versions are separate. The desktop bridge reports the native package version, not the live website version. Only the top-level production page gets the bridge; player frames, local verification pages and third-party origins cannot use it. Verification mode never checks the real update feed.

Releases build and sign in GitHub Actions on a `v*` tag. Keep `src-tauri/tauri.conf.json`, `src-tauri/Cargo.toml`, `package.json` and their lockfiles in sync; `node --test scripts/release-contract.test.mjs` checks this. Each version also needs a `CHANGELOG.md` section with user-facing `- ` bullets; the contract test fails without one, and `node scripts/release-notes.mjs` previews it. Push the reviewed release tag after merging. Before tagging, walk through [docs/release-checklist.md](docs/release-checklist.md) — including the manual sign-in/playback smoke that automation cannot cover. The workflow prepares a draft, adds `Everglow-Desktop-Setup.exe`, verifies required assets, then publishes. Updater packages keep their versioned filenames and signatures.

After publishing, the release workflow sets the GitHub release notes from `CHANGELOG.md` and posts the version, those notes and the Windows installer to Discord. The notification refuses to post when notes are missing or look like commit messages. Set the repository Actions secret `DISCORD_WEBHOOK_URL` to the channel's webhook URL; never commit it. Notifications disable mentions. If delivery fails, the workflow fails but the published release stays available. This runs in the tag-release workflow (including releases published with `GITHUB_TOKEN`), not on manual GitHub releases. To retry only the notification, rerun its script with the same release repository/tag and webhook environment variables; rerunning the entire workflow republishes and may send a duplicate.

Stable website download: https://github.com/khentmoba/Everglow-Desktop/releases/latest/download/Everglow-Desktop-Setup.exe

### Installer updates

Opening a newer Windows installer detects the existing installation and shows one **Update** button. It replaces the app files in the registered location without launching the old uninstaller or asking for the folder again. Sign-in data and existing shortcuts stay in place. The same version offers **Repair**; an older installer refuses to downgrade. In-app updates retain the existing passive progress flow and signature verification. Uninstall remains available through Windows Settings.

The custom NSIS template is based on `tauri-bundler 2.10.1`, shipped with the pinned Tauri CLI `2.12.1`. Changes are marked `EVERGLOW`. When upgrading the CLI, compare its bundled template with `src-tauri/windows/installer.nsi`; keep upstream fixes and re-run the installer checks. Tauri's MIT license is included beside the template.

Test the installer without touching the real installation:

```powershell
npm run build -- --config scripts/installer-test.json
./scripts/test-installer.ps1 -Installer 'src-tauri/target/release/bundle/nsis/Everglow Installer Test_0.3.1_x64-setup.exe'
```

This uses a separate product name, installation folder and fake data. It checks fresh install, passive upgrade without a usable old uninstaller, same-version repair, preserved data/shortcuts/location, and silent downgrade refusal. It never launches the installed app or reads a real session. Desktop PR CI builds and runs this fixture too.

**Upgrade paths:** releases from 0.2.0 onward update through the in-app menu or the startup check. Version 0.1.0 has no updater and needs one manual installation. The updater signature is separate from Windows Authenticode; this project does not claim a Windows-code-signed installer. Preserve the existing signing key in the repository secret; never rotate it as part of a feature change.

## Source/build
The desktop source is independent of the Everglow website; no live website files are changed here.

Prerequisites: Node.js, Rust MSVC toolchain, Visual Studio C++ build tools, current Microsoft Edge WebView2 Runtime.

```powershell
$env:Path = "$env:USERPROFILE\.cargo\bin;$env:Path"
npm ci
cd src-tauri
cargo test
cargo clippy -- -D warnings
cargo build
cd ..
npm test
npm run build
```

Installer: `src-tauri/target/release/bundle/nsis/*-setup.exe`; releases also include the stable download filename above.

The installer is a local unsigned build, not a public Windows-code-signed release.

## Verification
`npm test` launches fake pages in a new isolated WebView2 profile and checks native request blocking, cross-origin iframe cosmetic filtering, a real bundled filemoon.* anti-ad scriptlet, popup/redirect denial, unprivileged remote content, fullscreen, and the native menu's pause/resume behavior.

It also exercises real mouse dragging, second-launch activation, saved and disabled window layouts across relaunches, settings at normal and minimum window sizes, cache invalidation with preserved cookies/local storage, HTTP-error recovery and retry, synthetic update-menu states, hover reveal, animation progress, unchanged page size, reduced motion, keyboard access, and maximized/fullscreen behavior. If another local project uses the fixture port, set `EVERGLOW_VERIFY_PORT` to a free port before running the tests. This override applies only to explicit verification runs.

`npm test` runs in the Desktop checks workflow on every pull request, so blocking, recovery, window behavior, and update UI are verified before merge. A nightly workflow runs `node scripts/verify-live.mjs` against the live site, and `node scripts/audit-bundle.mjs` reports what the installer ships from `vendor/ubol` by area. Screenshots go to a temporary directory (override with `EVERGLOW_EVIDENCE_DIR`) instead of overwriting the tracked evidence files.

`node scripts/verify-live.mjs` checks the unauthenticated live Everglow startup and captures `evidence/live-login.png`. Both runners accept `DESKTOP_EXE` to test the installed release rather than the debug build. Debugging is exposed only with explicit verification flags, with isolated profiles; normal runs expose no debug port.

Evidence: `evidence/native-verification.json`, `evidence/live-startup.json`, `evidence/live-login.png`.
Authenticated movie playback and real streaming-site compatibility have not been verified. No login codes or private account data were read.

## Third-party sources and changes
- Tauri: https://github.com/tauri-apps/tauri (MIT/Apache-2.0).
- Brave adblock-rust: https://github.com/brave/adblock-rust (MPL-2.0).
- EasyList/EasyPrivacy: https://easylist.to/ ; bundled lists include their notices.
- uBlock Origin Lite **2026.930.1227**, Chromium release: https://github.com/uBlockOrigin/uBOL-home/releases/tag/2026.930.1227 (GPL-3.0; see `vendor/ubol/LICENSE.txt`).

The full bundled extension source is in `vendor/ubol`. Everglow-specific changes: initial Complete-mode default, a readiness message in the background worker, and two local readiness-page files. Generated indexed rulesets (`vendor/ubol/_metadata/generated_indexed_rulesets/`) are deliberately not vendored — WebView2 regenerates them on first run — and the directory is gitignored so runtime copies never get committed. All upstream notices are retained. This distribution is not endorsed by Brave or uBlock Origin.
