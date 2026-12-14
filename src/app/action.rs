//! Action half of `App`: menu ids, hotkeys and control taps turned into state
//! changes.
//!
//! Each method takes `&mut self` and owns exactly one user-visible action. The
//! per-frame pumps that call them live in `super::poll`; the loop itself lives in
//! `super::run`.

use std::time::{Duration, Instant};

use crate::app::handler::MenuAction;
use crate::audio::AudioBackend;
use crate::config::{AppConfig, Lang};
use crate::platform::hotkey::HotkeyAction;
use crate::platform::osd::VISIBLE_MS;
use crate::platform::{AutostartMode, autostart_state, pump, refresh_admin_task_cache};
use crate::ui::MenuState;
use crate::ui::i18n::tr;
use crate::ui::osd::format as format_osd;

use super::steps::{cycle_index, next_default_device, stepped_volume};
use super::{App, HOTKEY_VOLUME_STEP};

impl<B: AudioBackend> App<B> {
    pub(super) fn refresh_ui(&mut self) {
        // Use batch snapshot to avoid 3 separate COM round-trips.
        let snap = self.backend.fetch_snapshot_clamped(&self.cfg);
        // The snapshot is authoritative where it read — resyncing here is also
        // what keeps an external change from leaving the mirror stale — but a
        // failed read keeps the last known mirror (same rule as
        // `resync_volume_state`): a fabricated value would move the next wheel
        // step's origin away from the endpoint.
        if let Some(volume) = snap.volume {
            self.cached_volume = volume;
        }
        if let Some(mute) = snap.mute {
            self.cached_mute = mute;
        }
        // Both values must have been read before the mirror is trusted: a
        // guessed mute would make the next toggle write the state that is
        // already there (same rule as the startup snapshot).
        if snap.volume.is_some() && snap.mute.is_some() {
            self.volume_known = true;
        }
        // A failed snapshot keeps the last known device: the menu's default
        // check and the overlay name would otherwise vanish on a transient
        // AudioSrv failure, while the device list itself is retained. An empty
        // list is a real "no endpoints", which does clear it. Resolve both
        // mirrors before building the menu state so the check and the cached
        // device cannot disagree.
        self.cached_device = next_default_device(
            self.cached_device.take(),
            snap.default_device.clone(),
            &snap.devices,
        );
        self.cached_input_device = next_default_device(
            self.cached_input_device.take(),
            snap.default_input_device.clone(),
            &snap.input_devices,
        );
        let def_id = self.cached_device.as_ref().map(|d| d.id.as_str());
        let def_input_id = self.cached_input_device.as_ref().map(|d| d.id.as_str());
        let autostart = autostart_state();
        // In-place menu update; rebuilds only when the device list changed.
        self.tray.sync_menu(&MenuState {
            cfg: &self.cfg,
            devices: &snap.devices,
            default_id: def_id,
            inputs: &snap.input_devices,
            default_input_id: def_input_id,
            muted: self.cached_mute,
            autostart,
            ui_lang: self.ui_lang,
        });
        self.tray.update_icon_if_changed(self.cached_mute);
        self.refresh_osd_if_visible();
    }

    /// Re-render the card when it is already on screen.
    ///
    /// The mirror moves for reasons the card did not cause — an outside mute or
    /// volume change, a device switch from the menu or a hotkey — and a card
    /// showing the previous state for the rest of its two seconds contradicts
    /// the endpoint it is reporting on.
    fn refresh_osd_if_visible(&mut self) {
        if self.osd_deadline.is_some() {
            self.show_osd();
        }
    }

    /// Re-read volume/mute/device after an external change (media keys, other
    /// apps, the system mixer) and refresh the mirror, the menu's mute check and
    /// the tray icon.
    ///
    /// `volume_mute` supplies a pair the caller already read (the clamp's), so
    /// the endpoint is not queried twice; `None` reads here. A failed read
    /// keeps the last known mirror: there is no second query to fall back to,
    /// and reporting `0%`/unmuted would both mislead the next wheel step and
    /// paint a wrong check mark.
    pub(super) fn resync_volume_state(&mut self, volume_mute: Option<(u32, bool)>) {
        let read = match volume_mute {
            Some(pair) => Some(pair),
            None => match self.backend.get_volume_and_mute() {
                Ok(pair) => Some(pair),
                Err(e) => {
                    tracing::warn!(
                        "volume/mute refresh failed; keeping the last known values: {e}"
                    );
                    None
                }
            },
        };
        if let Some((volume, mute)) = read {
            self.cached_volume = volume;
            self.volume_known = true;
            self.cached_mute = mute;
        }
        // A failed read (`None`) keeps the last known device: the endpoint is
        // transiently unavailable, and `refresh_ui` corrects the mirror once the
        // device list is readable again.
        if let Some(device) = self.backend.get_default_device() {
            self.cached_device = Some(device);
        }
        // An external mute must move the menu's check mark too, or it disagrees
        // with the tray icon until some unrelated refresh corrects it.
        self.push_mute(self.cached_mute);
        self.refresh_osd_if_visible();
    }

    /// Push a mute state to both of its read-outs: the menu check mark and
    /// the tray icon. Every path that changes `cached_mute` for display goes
    /// through here, so the two can never disagree by a forgotten half.
    fn push_mute(&mut self, muted: bool) {
        self.tray.sync_mute(muted);
        self.tray.update_icon_if_changed(muted);
    }

    /// Show the volume overlay for the mirrored state and restart its deadline.
    ///
    /// The overlay is the feedback channel: the tray tooltip only paints after
    /// the system hover delay and does not repaint against wheel input, so the
    /// feedback has to be painted by this process.
    pub(super) fn show_osd(&mut self) {
        let content = format_osd(
            self.cached_device.as_ref(),
            self.cached_volume,
            self.cached_mute,
            self.ui_lang,
        );
        let anchor = self.tray.icon_rect();
        // No overlay (window creation failed): no deadline either, so the flag
        // that means "a card is on screen" stays honest and the click pump does
        // not dismiss a card that never appeared.
        let Some(osd) = &mut self.osd else {
            return;
        };
        osd.show(content, anchor);
        self.osd_deadline = Some(Instant::now() + Duration::from_millis(VISIBLE_MS));
    }

    pub(super) fn save_and_refresh(&mut self) {
        // Synchronous save for critical config — avoids loss on fast exit. The
        // hotkeys are hand-edited only, so adopt the on-disk copy first: a menu
        // save must not rewrite an edit made since startup.
        let path = AppConfig::config_path();
        if !self.cfg.merge_disk_hotkeys(&path) {
            // The on-disk file exists but could not be read back (editor
            // mid-write). Saving now would overwrite the edit the merge
            // exists to protect, so the menu change stays session-only.
            self.refresh_ui();
            return;
        }
        if let Err(e) = self.cfg.save_to(&path) {
            tracing::warn!("config save failed: {e}");
        }
        self.refresh_ui();
    }

    pub(super) fn lang(&self) -> Lang {
        self.ui_lang
    }

    pub(super) fn handle_menu(&mut self, id: &str) {
        let action = MenuAction::from_id(id);
        match action {
            MenuAction::Device(dev_id) => self.set_default_output(&dev_id),
            MenuAction::InputDevice(dev_id) => self.set_default_input(&dev_id),
            MenuAction::Mute => self.toggle_mute(),
            MenuAction::VolEnabled | MenuAction::VolLimit(_) => {
                // The new limit applies to the volume playing now.
                if apply_menu_config(&mut self.cfg, &mut self.ui_lang, &action) {
                    self.save_and_refresh();
                }
            }
            MenuAction::Refresh => {
                // Manual fallback for sleep-resume/callback loss: drop caches,
                // re-enumerate, and rebuild the UI from fresh state. The
                // autostart task cache is refreshed too — it is normally
                // populated only at startup, so without this the one
                // user-invoked recovery action could not correct a stale or
                // grayed autostart group (e.g. the task deleted by hand).
                self.backend.clear_cache();
                refresh_admin_task_cache();
                self.refresh_ui();
            }
            MenuAction::OpenMixer => {
                crate::platform::shell::open_volume_mixer(&tr("mixer_error", self.lang()));
            }
            MenuAction::OpenSound => {
                crate::platform::shell::open_sound_settings(&tr("sound_error", self.lang()));
            }
            MenuAction::OpenHotkeySettings => {
                // Manual-only hotkeys: ensure the commented config exists, then
                // open its folder so the user can edit `hotkeys` and restart.
                // Saving an existing file here would rewrite edits made since
                // startup before the restart that applies them.
                let path = AppConfig::config_path();
                if !path.exists()
                    && let Err(e) = self.cfg.save_to(&path)
                {
                    tracing::warn!("config save failed before opening folder: {e}");
                }
                crate::platform::shell::open_folder(
                    &AppConfig::config_dir(),
                    &tr("config_error", self.lang()),
                );
            }
            MenuAction::Autostart(mode) => self.apply_autostart_mode(mode),
            MenuAction::LangSystem | MenuAction::LangZh | MenuAction::LangEn => {
                if apply_menu_config(&mut self.cfg, &mut self.ui_lang, &action) {
                    self.save_and_refresh();
                }
            }
            MenuAction::About => {
                if let Ok(url) = crate::ABOUT_URL.parse::<crate::platform::shell::Url>() {
                    crate::platform::shell::open_url(
                        &url,
                        &crate::ui::i18n::tr("link_error", self.lang()),
                    );
                }
            }
            MenuAction::Exit => {
                self.should_exit = true;
                pump::quit();
            }
            MenuAction::Unknown(s) => {
                // Unknown ids are a menu/handler contract breach: loud in
                // debug, logged and ignored in release (never silent).
                debug_assert!(false, "unknown menu id: {s}");
                tracing::warn!("unknown menu id ignored: {s}");
            }
        }
    }

    // ---- shared actions: menu dispatch and global hotkeys both land here ----
    /// Switch the default output device, then re-apply the volume limit.
    pub(super) fn set_default_output(&mut self, id: &str) {
        match self.backend.set_default_device(id) {
            // `refresh_ui` reads the new endpoint and applies the limit to it.
            Ok(()) => self.refresh_ui(),
            Err(e) => {
                tracing::warn!("set_default_device failed: {e}");
                crate::platform::dialog::show_msgbox(&format!(
                    "{}: {e}",
                    crate::ui::i18n::tr("device_error", self.lang())
                ));
            }
        }
    }

    /// Switch the default input (capture) device.
    pub(super) fn set_default_input(&mut self, id: &str) {
        match self.backend.set_default_input_device(id) {
            Ok(()) => self.refresh_ui(),
            Err(e) => {
                tracing::warn!("set_default_input_device failed: {e}");
                crate::platform::dialog::show_msgbox(&format!(
                    "{}: {e}",
                    crate::ui::i18n::tr("input_error", self.lang())
                ));
            }
        }
    }

    /// Switch the autostart mechanism and persist the choice.
    ///
    /// Runs on the UI thread: `schtasks` costs ~100 ms, and a short stall right
    /// after the click beats a state update the user cannot correlate with it.
    fn apply_autostart_mode(&mut self, mode: AutostartMode) {
        // Re-selecting the installed mode must not raise a consent prompt (or
        // rewrite the startup entry) just because the item stays clickable.
        if !autostart_change_needed(autostart_state(), mode) {
            if self.cfg.autostart_mode != mode {
                self.cfg.autostart_mode = mode;
                self.save_and_refresh();
            }
            return;
        }
        match crate::platform::set_autostart_mode(mode) {
            Ok(()) => {
                self.cfg.autostart_mode = mode;
                self.save_and_refresh();
            }
            Err(e) => {
                tracing::warn!("set_autostart_mode failed: {e}");
                // A partial change (task created, Run value not removed) must
                // show up in the menu; the cached task presence may be stale.
                crate::platform::refresh_admin_task_cache();
                self.refresh_ui();
                crate::platform::dialog::show_msgbox(&format!(
                    "{}: {e}",
                    crate::ui::i18n::tr("autostart_error", self.lang())
                ));
            }
        }
    }

    /// Toggle the default output device's mute.
    pub(super) fn toggle_mute(&mut self) {
        // Without a real read the mirror is a placeholder: toggling a guessed
        // mute could write the state that is already there and then show the
        // opposite state in the menu and tray icon.
        if !self.ensure_volume_known() {
            return;
        }
        let target = !self.cached_mute;
        if let Err(e) = self.backend.set_mute(target) {
            tracing::warn!("set_mute failed: {e}");
            return;
        }
        self.cached_mute = target;
        // The mute click keeps its side effect of applying the volume limit.
        // The mirror takes the endpoint level the clamp ensured — never
        // `clamp(mirror)`, which would step the next notch from a place the
        // endpoint has never been. A failed clamp leaves the mirror: the
        // endpoint may sit above the cap, but the next read corrects it.
        match self.backend.clamp_volume_if_needed(&self.cfg) {
            Ok(Some((level, _))) => {
                self.cached_volume = level;
                self.volume_known = true;
            }
            Ok(None) => {}
            Err(e) => tracing::warn!("volume clamp failed: {e}"),
        }
        // Only the mute read-outs move: a full `refresh_ui` would re-read the
        // whole snapshot and walk the menu for one check mark.
        self.push_mute(target);
        // A clamp that returned a pair read the endpoint even when the first
        // read failed; that reading is real enough to paint.
        if self.volume_known {
            self.show_osd();
        }
    }

    /// Nudge the master volume by `delta` percent and show feedback.
    ///
    /// Shared by the wheel (accelerated step) and the volume hotkeys (fixed
    /// [`HOTKEY_VOLUME_STEP`]); the configured limit clamps the result.
    ///
    /// Stepping from the mirror keeps one notch down to a single endpoint
    /// write: no read-back, no property-store lookup, no Shell round-trip.
    pub(super) fn nudge_volume(&mut self, delta: i32) {
        // A failed startup read leaves only the placeholder midpoint. Read the
        // endpoint once before stepping from it, or the first notch would jump
        // to `50 + delta` instead of moving from what is actually playing.
        if !self.ensure_volume_known() {
            return;
        }
        let target =
            crate::config::clamp_volume(stepped_volume(self.cached_volume, delta), &self.cfg);
        match self.backend.set_volume(target) {
            // Only a confirmed write updates the mirror, so a failed write
            // cannot leave the step origin ahead of the endpoint.
            Ok(()) => self.cached_volume = target,
            Err(e) => {
                tracing::warn!(error = %e, "set_volume failed");
                return;
            }
        }
        // Without this the gesture is silent feedback: the card moves and
        // nothing is audible, because the endpoint is still muted. Zero is the
        // other edge: it must raise the same muted state as the middle-click
        // toggle, or the icon, menu check and card disagree with a silent
        // endpoint.
        match mute_change_for_step(target, delta, self.cached_mute) {
            Some(MuteChange::Mute) => self.mute_at_zero(),
            Some(MuteChange::Unmute) => self.lift_mute(),
            None => {}
        }
        self.show_osd();
    }

    /// Enter the mute state when a volume step reaches zero.
    ///
    /// The overlay, tray icon and menu check all read the mirror, so a failed
    /// write leaves them unmuted rather than showing a state the endpoint
    /// rejected.
    fn mute_at_zero(&mut self) {
        if let Err(e) = self.backend.set_mute(true) {
            tracing::warn!("set_mute failed when the volume reached zero: {e}");
            return;
        }
        self.cached_mute = true;
        self.push_mute(true);
    }

    /// Read the endpoint once after a failed startup snapshot.
    ///
    /// The midpoint seeded at startup keeps the UI usable, but it must never
    /// become a step origin or the OSD's reading. Mute is read with it: a
    /// toggle from a guessed `false` would write the state that is already
    /// there. A failed read leaves both mirrors unknown and the caller decides
    /// whether the gesture can proceed.
    fn ensure_volume_known(&mut self) -> bool {
        if self.volume_known {
            return true;
        }
        match self.backend.get_volume_and_mute() {
            Ok((volume, mute)) => {
                self.cached_volume = volume;
                self.cached_mute = mute;
                self.volume_known = true;
                true
            }
            Err(e) => {
                tracing::warn!("volume/mute read failed; keeping the placeholder: {e}");
                false
            }
        }
    }

    /// Clear mute for a volume-up gesture.
    ///
    /// A failure leaves the mirror alone: the icon and the menu check keep
    /// showing muted, which is then still true.
    fn lift_mute(&mut self) {
        if let Err(e) = self.backend.set_mute(false) {
            tracing::warn!("set_mute failed while raising the volume: {e}");
            return;
        }
        self.cached_mute = false;
        self.push_mute(false);
    }

    /// Switch to the default output `step` positions away, wrapping at both
    /// ends (the device list order is the Windows enumeration order).
    pub(super) fn cycle_device(&mut self, step: i32) {
        let devices = match self.backend.enumerate_devices() {
            Ok(devices) => devices,
            Err(e) => {
                tracing::warn!("enumerate_devices failed: {e}");
                return;
            }
        };
        let current = self
            .backend
            .get_default_device()
            .and_then(|default| devices.iter().position(|dev| dev.id == default.id));
        let Some(index) = cycle_index(devices.len(), current, step) else {
            tracing::warn!("no output device to cycle through");
            return;
        };
        let id = devices[index].id.clone();
        self.set_default_output(&id);
    }

    /// Dispatch one global hotkey through the same paths as the menu items.
    pub(super) fn handle_hotkey(&mut self, action: HotkeyAction) {
        tracing::debug!("hotkey pressed: {}", action.config_key());
        match action {
            HotkeyAction::Mute => self.toggle_mute(),
            HotkeyAction::VolumeUp => self.nudge_volume(HOTKEY_VOLUME_STEP),
            HotkeyAction::VolumeDown => self.nudge_volume(-HOTKEY_VOLUME_STEP),
            HotkeyAction::NextDevice => self.cycle_device(1),
            HotkeyAction::PrevDevice => self.cycle_device(-1),
        }
    }
}

/// Whether selecting `mode` has to touch the installed startup mechanism.
///
/// An unreadable installed state (`None`) still attempts the change: the
/// platform layer reports the failure instead of silently treating it as a
/// match.
fn autostart_change_needed(installed: Option<AutostartMode>, mode: AutostartMode) -> bool {
    installed != Some(mode)
}

/// Whether a volume gesture lifts mute.
///
/// Measured against the shell's own volume keys (which the tray wheel is the
/// same gesture as): volume-up clears mute, volume-down leaves it — asking for
/// less sound is not asking for sound.
fn lifts_mute(delta: i32, muted: bool) -> bool {
    delta > 0 && muted
}

/// Mute state a volume step implies beyond the write itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MuteChange {
    /// The step reached 0% and the endpoint is not already muted.
    Mute,
    /// A volume-up gesture from the muted state.
    Unmute,
}

/// Whether `target`/`delta` change mute, and in which direction.
///
/// Zero and the mute flag are two representations of "no sound": reaching 0%
/// enters the same state as the mute toggle so every read-out can render it
/// the same way. Anything above zero keeps the flag, except a volume-up
/// gesture, which lifts it.
fn mute_change_for_step(target: u32, delta: i32, muted: bool) -> Option<MuteChange> {
    if target == 0 {
        (!muted).then_some(MuteChange::Mute)
    } else if lifts_mute(delta, muted) {
        Some(MuteChange::Unmute)
    } else {
        None
    }
}

/// Apply a menu action whose whole effect is a config field.
///
/// Returns whether the config changed, so the caller knows to save and
/// re-render. Only the actions with no other effect are here — a device switch,
/// an autostart change, a shell call or the exit would each need more than the
/// caller's `save_and_refresh`.
fn apply_menu_config(cfg: &mut AppConfig, ui_lang: &mut Lang, action: &MenuAction) -> bool {
    match action {
        MenuAction::VolEnabled => {
            cfg.volume_limit_enabled = !cfg.volume_limit_enabled;
        }
        MenuAction::VolLimit(limit) => {
            cfg.volume_limit = *limit;
            // Choosing a preset is also how the cap is switched on: the menu has
            // no separate "on" entry beyond the checkbox, so a preset picked
            // while the cap is off must not look like it did nothing.
            cfg.volume_limit_enabled = true;
        }
        MenuAction::LangSystem | MenuAction::LangZh | MenuAction::LangEn => {
            cfg.lang = match action {
                MenuAction::LangZh => Lang::Zh,
                MenuAction::LangEn => Lang::En,
                _ => Lang::System,
            };
            // Resolved together with the mode so the two cannot disagree
            // (`System` follows the OS locale).
            *ui_lang = cfg.effective_lang();
        }
        _ => return false,
    }
    true
}

#[cfg(test)]
mod tests;
