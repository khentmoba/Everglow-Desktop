# Release checklist

Walk through this before pushing a `v*` release tag. Automated checks live in
`.github/workflows/desktop-checks.yml`; this list covers what automation cannot
see (sign-in and real playback).

## Before tagging

- [ ] `cargo test`, `cargo clippy -- -D warnings`, and `cargo fmt --check` pass locally.
- [ ] `node --test scripts/release-contract.test.mjs` passes (all five version sources in sync).
- [ ] `CHANGELOG.md` has a `## [X.Y.Z]` section with plain-English `- ` bullets.
- [ ] `node scripts/release-notes.mjs` previews the section that will be published.
- [ ] Pull request CI is green, including the native WebView2 suite and installer fixture.
- [ ] Nightly live smoke (`.github/workflows/desktop-live.yml`) passed recently, or run `node scripts/verify-live.mjs` now.

## Manual smoke on the release candidate

Install the candidate (or run the debug build) and, with a test account:

- [ ] Sign-in completes and the library loads (backend hosts in `src-tauri/src/origins.rs` still cover the live site).
- [ ] A title plays for at least 30 seconds, including pausing/resuming and exiting fullscreen.
- [ ] **Block ads and trackers** toggles both layers off and back on from the native menu.
- [ ] A clicked external link opens in the default browser; a middle-click does too.
- [ ] A download prompts for a location (or lands in Downloads) and reports completion.
- [ ] Ctrl/Cmd + `+`/`-`/`0` zoom and Ctrl/Cmd+F find behave; Escape dismisses them.
- [ ] **Clear cached files** in Desktop settings keeps the session signed in.
- [ ] Upgrading over the previous installed version preserves sign-in and shortcuts (CI fixture covers the mechanics; eyeball the result once).

## After publishing

- [ ] Release assets include `Everglow-Desktop-Setup.exe`, the versioned installer + `.sig`, and `latest.json` whose `notes` match the changelog section.
- [ ] The Discord announcement posted once with the changelog and installer attached.
- [ ] In-app **Check for Updates** on the previous version offers the new release.
