//! Audio Switcher — Windows tray audio switcher.
//!
//! Library crate holds all reusable logic; `main.rs` installs crash reporting
//! (file sink + panic hook) then runs guards → `App::run`.
//!
//! # Architecture
//! - `config` — strongly typed configuration and persistence
//! - `audio` — `AudioBackend` abstraction
//! - `platform` — Windows platform wrappers
//! - `ui` — tray UI
//! - `app` — runtime
//!
//! The crate is Windows-only: `platform` carries no `#[cfg(not(windows))]`
//! stubs, and the `windows` dependency is target-gated in `Cargo.toml`.
//!
//! `platform` and `audio::wasapi` own every Win32 call, `ui` turns state into
//! text and colour, `app` owns loop policy, and `platform` never invents UI
//! text a caller did not hand it. `tests/architecture.rs` enforces that instead
//! of trusting a reader.
//!
//! # Where to look
//!
//! Task → the files that decide it; everything else is context you can skip.
//! Unit tests live in a sibling `tests.rs` next to the module they test (an
//! inline `mod tests` is capped at 50 lines), so a production read never drags
//! them along.
//! - wheel volume, hover gate, click dismissal → `platform::mouse_hook`,
//!   `app::poll::{poll_wheel, poll_click}`, `app::action::show_osd`
//! - the runtime: `App` state and the loop → `app` (`mod.rs`), per-frame pumps
//!   → `app::poll`, user actions → `app::action`, startup wiring → `app::setup`
//! - overlay: does it appear, where → `platform::osd`; what it looks like →
//!   `platform::osd::win::{draw, layout}`, `ui::osd`, `platform::theme`
//! - tray icon, context menu, menu ids → `ui::tray`, `ui::menu`, `app::handler`
//! - audio IO: devices, volume, COM callbacks →
//!   `audio::wasapi::{default_device, notify}`
//! - config fields, migration, paths → `config`
//! - global hotkeys → `platform::hotkey`
//! - autostart (off / current-user `Run` value / elevated logon task),
//!   dialogs, single instance, logging → `platform`
//!
//! # Invariants
//!
//! Cheap to break and expensive to notice; each of these has already cost a bug:
//! - A window procedure handling `WM_PAINT` must pair `BeginPaint`/`EndPaint` on
//!   every path. Skipping them leaves the update region unvalidated, so Windows
//!   re-posts `WM_PAINT` forever and starves the entire message loop.
//! - The volume overlay must never activate and must stay click-through
//!   (`WS_EX_NOACTIVATE` / `WS_EX_TRANSPARENT`): activation steals the tray
//!   icon's hover state, and that hover is what gates wheel volume.
//! - The overlay mirrors the shell's own menu styling rather than the Windows 11
//!   XAML flyouts, and carries no tooltip — the shell would draw that tooltip
//!   exactly where the overlay appears. See `platform::osd`.
//! - The tray icon is never given a tooltip, and `TOOL_ID` is the single source
//!   for the mutex name, the config/log directories, and the autostart name.
//! - `app::App`'s volume/mute/device mirror is authoritative for our own writes
//!   and is resynced from the backend on every external change; a write that is
//!   read back instead would put an endpoint round-trip on the wheel's hot path.
//! - Encode Win32 strings through `platform::utf16`: the NUL terminator is a
//!   memory-safety detail, not a formatting one.
//!
//! # Comments
//!
//! Default to none. One test decides whether a comment survives: delete it —
//! would a competent reader then write a wrong change? Only what the code does
//! not contain passes: an external fact (Win32/COM behaviour, units, thread
//! affinity), a cross-file invariant, a measured result, or the cost a bug had.
//! `// SAFETY:` is the one mandatory comment, on every `unsafe` block.
//!
//! Everything else is noise: doc lines the signature already carries, `# Errors`
//! boilerplate, step narration, separators, restatements of what the code does.
//!
//! # Verification
//!
//! A green `cargo test` does not clear a UI change: the overlay's worst failures
//! are invisible to unit tests. Check that the message loop still runs (idle CPU
//! near zero, the tray menu opens) and prefer runtime evidence.
//!
//! The gate is `scripts/smoke.ps1`.
// Baseline-inherent duplicates in the graph this crate builds for Windows:
// `windows`' proc-macros are on syn 2 while serde_derive/thiserror-impl 2 are
// on syn 3, and windows-sys (via muda/tray-icon) carries windows-link 0.2
// beside windows-core's 0.101. The rest clippy reports (the GTK/glib stack
// under tray-icon/muda) is resolved for other targets and never compiled here.
// Locked: removing one is a dependency decision, not a code change. Re-check
// with `cargo tree -d` on every baseline bump; a new duplicate in the graph we
// build is a review failure, not a line to add here.
#![allow(clippy::multiple_crate_versions)]
// `pub` below is the minimum the `main` binary and doctests need; everything
// else defaults to `pub(crate)` (no `prelude` module: only two import sites
// ever used it, a glob re-export is not worth the indirection).
pub mod app;
pub(crate) mod audio;
pub mod config;
pub(crate) mod platform;
pub(crate) mod ui;
// Curated re-exports for the binary entry point (`main` is a separate crate,
// so what it names by hand is `pub` with this justification; the error types
// and `AppConfig`/`Lang` are reached through `config`/`platform` instead, and
// `main` renders errors through `Display`).
// `main` must handle the elevated autostart helper before the single-instance
// guard (the helper is a second process by design), so this one crosses the
// crate boundary too.
pub use platform::autostart::run_autostart_helper_if_requested;
pub use platform::dialog::show_critical;
pub use platform::logging::init as init_crash_reporting;
pub use platform::{ComGuard, SingleInstanceGuard};

/// Canonical tool id (kebab-case). Single source for the mutex name, the
/// config/log directory names, and the autostart display-name derivation.
pub const TOOL_ID: &str = "audio-switcher";

/// PascalCase display name, derived from [`TOOL_ID`]. Used for the autostart
/// registry value, dialog titles, and the menu title only.
pub const TOOL_DISPLAY_NAME: &str = "AudioSwitcher";

/// Tool release homepage. Single definition per crate; the About menu item
/// opens exactly this URL, after validating its scheme and host.
pub const ABOUT_URL: &str = "https://github.com/Wildfire2282/audio-switcher";

/// Canonical single-instance mutex id: `{kebab}-single-instance-v1`.
#[must_use]
pub fn single_instance_id() -> String {
    format!("{TOOL_ID}-single-instance-v1")
}

/// Derive the PascalCase display name from a kebab-case tool id
/// (`"audio-switcher"` → `"AudioSwitcher"`).
///
/// Test-only: [`TOOL_DISPLAY_NAME`] is the stored literal, and this is what
/// pins it to [`TOOL_ID`] so the autostart name cannot silently orphan.
#[cfg(test)]
#[must_use]
pub fn display_name_for(kebab: &str) -> String {
    kebab
        .split('-')
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                // Uppercase may expand (e.g. ligatures); lowercase the rest.
                Some(first) => {
                    let mut name: String = first.to_uppercase().collect();
                    name.push_str(&chars.as_str().to_lowercase());
                    name
                }
                None => String::new(),
            }
        })
        .collect()
}

/// Serialises the `#[ignore]` integration suite: those tests mutate
/// machine-global state (default devices, the master volume, HKCU, scheduled
/// tasks, real windows) and drive COM stacks this crate documents as
/// single-threaded, so two at once is unsound — parallel runs have died inside
/// MMDevApi and lost windows to each other's timing. The guard is taken first
/// and dropped last, so it holds through each test's teardown.
#[cfg(test)]
pub(crate) static INTEGRATION_GATE: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_id_mapping() {
        // Mutex, autostart display name, and config dir all derive from TOOL_ID.
        assert_eq!(TOOL_ID, "audio-switcher");
        assert_eq!(single_instance_id(), "audio-switcher-single-instance-v1");
        assert_eq!(display_name_for(TOOL_ID), TOOL_DISPLAY_NAME);
        assert_eq!(TOOL_DISPLAY_NAME, "AudioSwitcher");
    }

    #[test]
    fn about_url_single_const() {
        // Prefix locked: About always lands on the tool release homepage.
        assert!(ABOUT_URL.starts_with("https://github.com/Wildfire2282/"));
        // Scheme validated through the same gate the menu handler uses.
        let url: crate::platform::shell::Url = ABOUT_URL.parse().expect("ABOUT_URL valid");
        assert_eq!(url.as_str(), ABOUT_URL);
    }
}
