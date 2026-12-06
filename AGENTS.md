# Everglow Desktop

Desktop companion app for Everglow built with Tauri v2, Rust, Microsoft Edge WebView2, and embedded ad blocking.

## Shipping & Pull Requests

Follow the local PR skill at `.agents/skills/everglow-desktop-pr/SKILL.md` for all commits and pull requests.
Always verify locally with headless checks only:
- `cargo test --manifest-path src-tauri/Cargo.toml`
- `cargo clippy --manifest-path src-tauri/Cargo.toml -- -D warnings`
- `cargo fmt --manifest-path src-tauri/Cargo.toml -- --check`
- `node --test scripts/release-contract.test.mjs`

Do not run `npm test` (`scripts/test-desktop.mjs`) locally unless the user explicitly asks: it launches visible desktop windows and steals focus/cursor with Win32 input (`SetForegroundWindow`, `SetCursorPos`, `mouse_event`). Rely on GitHub Actions (`desktop-checks.yml`) to run `npm test`.
