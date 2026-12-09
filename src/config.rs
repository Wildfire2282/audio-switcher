//! Application configuration persistence.
//!
//! `AppConfig` is stored as JSON at `%APPDATA%\audio-switcher\config.json`
//! (kebab-case dir from `TOOL_ID`). Lookup chain: `%APPDATA%` → then
//! `%LOCALAPPDATA%` → then temp (degraded: in-memory load still works, and
//! startup logs a warning because the temp directory is cleanup-prone). The
//! `./config.json` fallback is banned (`Program Files` is not writable).
//! Unknown fields are rejected so config typos fail
//! loudly (backup + reset to defaults). If backup fails, defaults remain
//! in memory and the session refuses saves to preserve the original file.

use serde::{Deserialize, Deserializer, Serialize};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use crate::platform::autostart::AutostartMode;
use crate::platform::hotkey::{Hotkey, HotkeyAction};

/// Current config schema version. v2 migrates the v1 `Zh` default to `System`
/// (v1 could not distinguish an explicit `zh` choice from the old default, so
/// explicit `zh` users re-pick once). v3 adds the opt-in `hotkeys` object (absent
/// in older files → every hotkey off). v4 replaces the `autostart` boolean with
/// the three-way `autostart_mode`.
const CURRENT_VERSION: u32 = 4;

/// Legacy (v1, PascalCase) config filename for one-time import.
const LEGACY_DIR_NAME: &str = "AudioSwitcher";

/// Cached config path plus its degraded flag — computed once per process.
/// The flag is kept, not discarded: a session living in the shared temp
/// directory must say so at startup.
static CONFIG_PATH_CACHE: LazyLock<(PathBuf, bool)> = LazyLock::new(resolve_config_path);

/// UI language. `System` (the default) follows the OS locale once at startup;
/// live re-resolution is deferred (no locale listener is installed).
///
/// Variant names are the documentation; `Zh` is Simplified only.
#[allow(missing_docs)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum Lang {
    #[default]
    System,
    Zh,
    En,
}

impl Lang {
    /// Whether this is Chinese.
    #[must_use]
    pub fn is_zh(self) -> bool {
        self == Self::Zh
    }

    /// Map a locale name (`"zh-CN"`, `"en-US"`) to a language. Pure and
    /// branch-tested. Traditional-Chinese locales fall back to English
    /// (untranslated); every other Chinese locale is Simplified.
    #[must_use]
    pub fn for_locale_name(name: &str) -> Self {
        let lower = name.to_ascii_lowercase();
        if lower.starts_with("zh") {
            // An explicit script tag overrides the region: even where
            // Traditional is the regional default, `zh-Hans-HK` asked for
            // Simplified.
            if lower.contains("hant") {
                return Self::En;
            }
            if lower.contains("hans") {
                return Self::Zh;
            }
            let traditional = ["-hk", "-tw", "-mo", "_hk", "_tw", "_mo"]
                .iter()
                .any(|s| lower.contains(s));
            if traditional {
                return Self::En;
            }
            return Self::Zh;
        }
        Self::En
    }

    /// Resolve the system locale once. Read failure falls back to English
    /// with a warning (never "failure means Chinese").
    #[must_use]
    pub fn system() -> Self {
        let name = crate::platform::locale::system_locale_name();
        if name.is_empty() {
            tracing::warn!("system locale unreadable, falling back to English");
            return Self::En;
        }
        Self::for_locale_name(&name)
    }
}

/// An integral `f64` in `u32` range as `u32`; anything else is `None`.
/// `50.0` is a hand-editing accident (an editor or a script rewriting the
/// JSON), not a different setting, so it reads as `50`.
fn integral_u32(value: f64) -> Option<u32> {
    if value.is_finite() && value.fract() == 0.0 && (0.0..=f64::from(u32::MAX)).contains(&value) {
        Some(value as u32)
    } else {
        None
    }
}

/// Tolerant reader for the one hand-edited numeric field.
///
/// Every other field fails the whole parse on a bad value (backup + reset),
/// but `volume_limit` has always been the tolerant legacy field (aliases,
/// string form): an unreadable value degrades to the default with a warning
/// and the rest of the file survives — the same field-level rule the hotkey
/// normalizer applies to a bad combo. An out-of-range *integer* still parses
/// here and is reset (now loudly) by [`AppConfig::migrate`].
fn deserialize_volume_limit<'de, D>(de: D) -> Result<u32, D::Error>
where
    D: Deserializer<'de>,
{
    let v = serde_json::Value::deserialize(de)?;
    let parsed = match &v {
        serde_json::Value::Number(n) => n
            .as_u64()
            .and_then(|x| u32::try_from(x).ok())
            .or_else(|| n.as_f64().and_then(integral_u32)),
        serde_json::Value::String(s) => s
            .trim()
            .parse::<u32>()
            .ok()
            .or_else(|| s.trim().parse::<f64>().ok().and_then(integral_u32)),
        _ => None,
    };
    match parsed {
        Some(limit) => Ok(limit),
        None => {
            tracing::warn!(
                "volume_limit {v} is not a readable number; using the default {}",
                default_volume_limit()
            );
            Ok(default_volume_limit())
        }
    }
}

/// Global-hotkey opt-ins, one combination string per hotkey action.
///
/// Combinations are stored in canonical form (`"Ctrl+Alt+M"`) so `config.json`
/// stays human-editable; `null`/absent means "no hotkey". Migration
/// canonicalizes what it can read and drops an unparsable value with a warning
/// (a bad combo never reaches `RegisterHotKey`).
///
/// # Examples
///
/// ```
/// use audio_switcher::config::Hotkeys;
/// assert_eq!(Hotkeys::default().mute, None);
/// ```
// Field names are the documentation; `get`/`set` map them to actions.
#[allow(missing_docs)]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Hotkeys {
    pub mute: Option<String>,
    pub volume_up: Option<String>,
    pub volume_down: Option<String>,
    pub next_device: Option<String>,
    pub prev_device: Option<String>,
}

impl Hotkeys {
    /// Combination bound to `action`, if the action is switched on.
    #[must_use]
    pub fn get(&self, action: HotkeyAction) -> Option<&str> {
        match action {
            HotkeyAction::Mute => self.mute.as_deref(),
            HotkeyAction::VolumeUp => self.volume_up.as_deref(),
            HotkeyAction::VolumeDown => self.volume_down.as_deref(),
            HotkeyAction::NextDevice => self.next_device.as_deref(),
            HotkeyAction::PrevDevice => self.prev_device.as_deref(),
        }
    }

    /// Bind (`Some`) or clear (`None`) `action`'s combination.
    pub fn set(&mut self, action: HotkeyAction, combo: Option<String>) {
        let slot = match action {
            HotkeyAction::Mute => &mut self.mute,
            HotkeyAction::VolumeUp => &mut self.volume_up,
            HotkeyAction::VolumeDown => &mut self.volume_down,
            HotkeyAction::NextDevice => &mut self.next_device,
            HotkeyAction::PrevDevice => &mut self.prev_device,
        };
        *slot = combo;
    }

    /// Canonicalize every slot: trim, drop empties, reject unparsable combos.
    fn normalize(&mut self) {
        for action in HotkeyAction::ALL {
            let Some(raw) = self.get(action).map(str::to_owned) else {
                continue;
            };
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                self.set(action, None);
                continue;
            }
            match trimmed.parse::<Hotkey>() {
                Ok(hotkey) => self.set(action, Some(hotkey.to_string())),
                Err(e) => {
                    tracing::warn!(
                        "hotkey for {} ignored ({e}); value {raw:?} is not a supported combination",
                        action.config_key()
                    );
                    self.set(action, None);
                }
            }
        }
    }
}

/// Persisted application configuration.
///
/// Unknown fields are rejected (`deny_unknown_fields`): a typo must reset
/// loudly (backup + defaults), never be silently ignored.
///
/// # Examples
///
/// ```
/// use audio_switcher::config::{AppConfig, Lang};
/// let cfg = AppConfig::default();
/// assert_eq!(cfg.lang, Lang::System);
/// assert_eq!(cfg.volume_limit, 25);
/// ```
// Only fields whose meaning is not already in their name carry a doc line.
#[allow(missing_docs)]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AppConfig {
    /// Schema version driving `migrate`.
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default = "default_lang")]
    pub lang: Lang,
    #[serde(default = "default_volume_limit_enabled")]
    pub volume_limit_enabled: bool,
    /// `1..=100`.
    #[serde(
        default = "default_volume_limit",
        deserialize_with = "deserialize_volume_limit",
        alias = "volumeLimit",
        alias = "VolumeLimit"
    )]
    pub volume_limit: u32,
    #[serde(default = "default_autostart_mode")]
    pub autostart_mode: AutostartMode,
    /// Read only to migrate a v3 file into [`Self::autostart_mode`]; never
    /// written back.
    #[serde(default, skip_serializing, rename = "autostart")]
    pub legacy_autostart: Option<bool>,
    /// One combination per action; all off unless set.
    #[serde(default)]
    pub hotkeys: Hotkeys,
    /// Set when defaults replace a file that could not be read or safely backed
    /// up. [`Self::save_to`] refuses for the session to preserve the original.
    ///
    /// Crate-visible, not `pub`: it is session state, never a persisted field.
    #[serde(skip)]
    pub(crate) load_failed: bool,
}

fn default_version() -> u32 {
    CURRENT_VERSION
}
fn default_lang() -> Lang {
    Lang::System
}
fn default_volume_limit_enabled() -> bool {
    true
}
fn default_volume_limit() -> u32 {
    25
}
fn default_autostart_mode() -> AutostartMode {
    AutostartMode::User
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            version: CURRENT_VERSION,
            lang: default_lang(),
            volume_limit_enabled: default_volume_limit_enabled(),
            volume_limit: default_volume_limit(),
            autostart_mode: default_autostart_mode(),
            legacy_autostart: None,
            hotkeys: Hotkeys::default(),
            load_failed: false,
        }
    }
}

/// Bilingual header written above the JSON body on every save.
///
/// `config.json` is JSONC: `//` line comments and `/* */` blocks are stripped
/// on load, so users can keep notes. All hotkeys are unbound by default;
/// editing is manual only (no menu toggles).
///
/// Takes the path this file is actually being written to: the lookup chain
/// falls back to `%LOCALAPPDATA%` and then to temp, and the Location line used
/// to name `%APPDATA%` unconditionally — pointing the user at a file that does
/// not exist on exactly the machines where they need to find it.
#[must_use]
pub fn config_comment_header(path: &Path) -> String {
    // A newline in the path would end the `//` comment early and leave the rest
    // of the line as bare JSON: every load then fails and resets the file.
    let location = path.display().to_string().replace(['\n', '\r'], " ");
    format!(
        "// AudioSwitcher config — edit, save, then restart the app to apply.\n\
    // 配置文件 — 改完保存后重启生效。\n\
    // Location / 位置: {}\n\
    // Language / 语言: \"system\" (follow OS / 跟随系统), \"zh\", \"en\".\n\
    // Volume limit / 音量上限: \"volume_limit_enabled\" true/false, \"volume_limit\" 1-100.\n\
    // Autostart / 开机自启: \"autostart_mode\" = \"off\" | \"user\" (Run value / 注册表启动) | \"admin\" (elevated logon task / 管理员权限登录任务).\n\
    //\n\
    // Hotkeys / 快捷键 (all unbound by default / 默认无绑定):\n\
    //   Each action takes a combination string; null disables it.\n\
    //   每个动作填组合字符串，null 表示关闭。\n\
    //   Format / 格式: modifiers + key, e.g. \"Ctrl+Alt+M\".\n\
    //   Modifiers / 修饰键 (at least one / 至少一个): Ctrl, Alt, Shift, Win (case-insensitive, any order / 不区分大小写，顺序不限).\n\
    //   Key / 按键: A-Z, 0-9, F1-F24, Up/Down/Left/Right, Space, Enter, etc.\n\
    //   Actions / 动作:\n\
    //     \"mute\"         Toggle mute / 静音切换\n\
    //     \"volume_up\"    Volume up 2% per press / 音量加（每次 2%）\n\
    //     \"volume_down\"  Volume down 2% per press / 音量减（每次 2%）\n\
    //     \"next_device\"  Next output device / 下一个输出设备\n\
    //     \"prev_device\"  Previous output device / 上一个输出设备\n\
    //   Example / 示例:\n\
    //     \"hotkeys\": {{ \"mute\": \"Ctrl+Alt+M\", \"volume_up\": \"Ctrl+Alt+Up\", \"volume_down\": \"Ctrl+Alt+Down\", \"next_device\": null, \"prev_device\": null }}\n\
    //   A combination another program owns is reported and left unbound for the session; the setting stays here.\n\
    //   被其他程序占用的组合会弹窗并本次运行不生效；该设置仍留在此文件中。\n",
        location
    )
}

/// Strip `//` line comments and `/* */` blocks outside strings (JSONC).
///
/// `//` inside a string (e.g. a value) is preserved. A leading UTF-8 BOM is
/// skipped: Notepad and other editors can save one, and serde would otherwise
/// reject an otherwise valid hand-edited file. Invalid UTF-8 is returned
/// unchanged so the caller still fails loudly with backup+reset.
fn strip_json_comments(bytes: &[u8]) -> Vec<u8> {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return bytes.to_vec();
    };
    // An editor-added BOM is encoding noise, not a JSON token.
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut in_string = false;
    let mut escaped = false;
    while let Some(c) = chars.next() {
        if in_string {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        if c == '"' {
            in_string = true;
            out.push(c);
        } else if c == '/' && chars.peek() == Some(&'/') {
            for c2 in chars.by_ref() {
                if c2 == '\n' {
                    out.push('\n');
                    break;
                }
            }
        } else if c == '/' && chars.peek() == Some(&'*') {
            chars.next();
            let mut prev_star = false;
            for c2 in chars.by_ref() {
                if c2 == '\n' {
                    out.push('\n');
                } else if prev_star && c2 == '/' {
                    break;
                }
                prev_star = c2 == '*';
            }
        } else {
            out.push(c);
        }
    }
    out.into_bytes()
}

/// Resolve `(path, degraded)` from explicit roots. Pure for tests; the live
/// [`resolve_config_path`] reads the environment.
fn resolve_for(appdata: Option<&str>, localappdata: Option<&str>, tmp: &Path) -> (PathBuf, bool) {
    let under = |root: &str| {
        let dir = PathBuf::from(root);
        if dir.is_absolute() {
            Some(dir.join(crate::TOOL_ID).join("config.json"))
        } else {
            None
        }
    };
    if let Some(path) = appdata.and_then(under) {
        return (path, false);
    }
    if let Some(path) = localappdata.and_then(under) {
        return (path, false);
    }
    (tmp.join(crate::TOOL_ID).join("config.json"), true)
}

fn resolve_config_path() -> (PathBuf, bool) {
    resolve_for(
        std::env::var("APPDATA").ok().as_deref(),
        std::env::var("LOCALAPPDATA").ok().as_deref(),
        &std::env::temp_dir(),
    )
}

/// A per-call token for a sibling file name: process id, then nanoseconds, then
/// a per-process sequence.
///
/// The sequence covers two calls in the same clock tick; without it the corrupt
/// backup name was the one place two failures could collide and overwrite the
/// first copy. Not a security boundary — the config folder is the user's own —
/// but it keeps two writers from choosing the same name.
fn unique_token() -> String {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let seq = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{}-{nanos}-{seq}", std::process::id())
}

/// Legacy v1 path (`%APPDATA%\AudioSwitcher\config.json`) for one-time import.
fn legacy_config_path() -> Option<PathBuf> {
    let appdata = std::env::var("APPDATA").ok()?;
    let dir = PathBuf::from(appdata);
    if !dir.is_absolute() {
        return None;
    }
    Some(dir.join(LEGACY_DIR_NAME).join("config.json"))
}

/// Copy the legacy file to `new_path` when `new_path` is missing, returning the
/// migrated settings whenever they parsed. Pure over explicit paths so tests
/// can isolate it from the real `%APPDATA%`.
///
/// A legacy file the current schema cannot parse is reported and skipped, not
/// replaced by defaults: `deny_unknown_fields` makes one removed key fail the
/// whole parse, and silently overwriting the user's settings as "imported" is
/// the opposite of the loud reset `AppConfig::load_from_bytes` performs. A file
/// that parses but cannot be copied still runs the session on it: dropping the
/// settings over a disk error would lose them a second time.
fn import_legacy_file(new_path: &Path, legacy_path: &Path) -> Option<AppConfig> {
    if new_path.exists() || !legacy_path.exists() {
        return None;
    }
    let bytes = match std::fs::read(legacy_path) {
        Ok(bytes) => bytes,
        Err(e) => {
            // Logged, not silent: a transient read failure here ends the
            // one-shot import (the defaults `load_from` writes make the new
            // path exist), so the trace is the only record of the lost file.
            tracing::warn!(
                "legacy config {} unreadable ({e}); starting from defaults",
                legacy_path.display()
            );
            return None;
        }
    };
    let cfg = match serde_json::from_slice::<AppConfig>(&strip_json_comments(&bytes)) {
        Ok(cfg) if cfg.version > CURRENT_VERSION => {
            tracing::warn!(
                "legacy config {} is schema {} (newer than supported {CURRENT_VERSION}); ignored, starting from defaults",
                legacy_path.display(),
                cfg.version
            );
            return None;
        }
        Ok(cfg) => AppConfig::migrate(cfg),
        Err(e) => {
            tracing::warn!(
                "legacy config {} ignored ({e}); starting from defaults",
                legacy_path.display()
            );
            return None;
        }
    };
    match cfg.save_to(new_path) {
        Ok(()) => tracing::debug!("imported legacy config"),
        Err(e) => tracing::warn!("legacy config import write failed ({e}); using it in memory"),
    }
    Some(cfg)
}

/// Write `bytes` to a freshly staged file and flush them to stable storage
/// before returning. Shared by the atomic save (staged sibling + rename) and
/// the corrupt-config backup: a backup that is not durable is no backup at
/// all — a crash after the reset lands can lose the only copy of the file
/// being replaced.
fn stage_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut file = std::fs::File::create(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

impl AppConfig {
    /// Returns the cached config file path.
    #[must_use]
    pub fn config_path() -> PathBuf {
        CONFIG_PATH_CACHE.0.clone()
    }

    /// Returns the cached config folder (parent of [`Self::config_path`]).
    /// Created on demand by [`Self::save_to`] and the open-folder menu action.
    #[must_use]
    pub fn config_dir() -> PathBuf {
        Self::config_path().parent().map_or_else(
            || std::env::temp_dir().join(crate::TOOL_ID),
            Path::to_path_buf,
        )
    }

    /// Effective UI language: `System` resolves the OS locale once.
    #[must_use]
    pub fn effective_lang(&self) -> Lang {
        match self.lang {
            Lang::System => Lang::system(),
            other => other,
        }
    }

    /// Adopt the hotkey combinations currently on disk.
    ///
    /// Hotkeys are hand-edited only, so a menu-driven save must not overwrite an
    /// edit made since startup: the setting applies on restart, and rewriting
    /// the in-memory copy would discard it before that restart. A missing or
    /// unparsable file leaves the in-memory value alone; the caller's save then
    /// still writes a usable file.
    pub(crate) fn merge_disk_hotkeys(&mut self, path: &Path) {
        let Ok(bytes) = std::fs::read(path) else {
            return;
        };
        let Ok(disk) = serde_json::from_slice::<Self>(&strip_json_comments(&bytes)) else {
            return;
        };
        self.hotkeys = disk.hotkeys;
        self.hotkeys.normalize();
    }

    /// Test helper: config path inside a temp dir.
    #[cfg(test)]
    #[must_use]
    pub fn config_path_for(dir: &Path) -> PathBuf {
        dir.join("config.json")
    }

    /// Load config from the standard location, falling back to defaults.
    /// Imports the legacy PascalCase file once when the new path is missing.
    #[must_use]
    pub fn load() -> Self {
        if CONFIG_PATH_CACHE.1 {
            tracing::warn!(
                "no absolute APPDATA or LOCALAPPDATA; config lives in the shared temp directory ({}) and may be cleaned up",
                Self::config_path().display()
            );
        }
        let path = Self::config_path();
        if !path.exists()
            && let Some(legacy) = legacy_config_path()
            && let Some(cfg) = import_legacy_file(&path, &legacy)
        {
            return cfg;
        }
        Self::load_from(&path)
    }

    /// Load config from an explicit path with validation and migration.
    #[must_use]
    pub fn load_from(path: &Path) -> Self {
        match std::fs::read(path) {
            Ok(bytes) => Self::load_from_bytes(&bytes, path),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let def = Self::default();
                // Not fatal: the in-memory defaults run this session either way.
                if let Err(e) = def.save_to(path) {
                    tracing::warn!("first config write failed: {e}");
                }
                def
            }
            Err(e) => {
                // Transient IO error (e.g. permission) — don't clobber file, return in-memory default.
                // Named, because otherwise the user's edits appear to be applied
                // and are silently discarded at exit. `load_failed` also stops a
                // later menu action from renaming defaults over the unread file.
                tracing::warn!("config read failed ({e}); using in-memory defaults");
                Self {
                    load_failed: true,
                    ..Self::default()
                }
            }
        }
    }

    /// Parse `bytes` read from `path`, migrating and validating. Unknown
    /// fields or corrupt JSON back the file up and reset to defaults (loud,
    /// never silent). Leading `//` / `/* */` comments are stripped first
    /// (see [`config_comment_header`]).
    fn load_from_bytes(bytes: &[u8], path: &Path) -> Self {
        let stripped = strip_json_comments(bytes);
        match serde_json::from_slice::<Self>(&stripped) {
            Ok(cfg) if cfg.version > CURRENT_VERSION => {
                // A newer build wrote this file. Renumbering it to the current
                // schema would destroy fields whose meaning this build cannot
                // know, so it takes the same loud path as a corrupt file:
                // backup first, then defaults.
                tracing::warn!(
                    "config schema {} is newer than supported {CURRENT_VERSION}; backing up and resetting",
                    cfg.version
                );
                Self::backup_and_reset(bytes, path)
            }
            Ok(cfg) => Self::migrate(cfg),
            Err(e) => {
                tracing::warn!("config parse failed ({e}); backing up and resetting");
                Self::backup_and_reset(bytes, path)
            }
        }
    }

    /// Migrate older schemas: bump the version, reset an out-of-range limit,
    /// move the v1 `Zh` default to `System`, fold the v3 autostart boolean into
    /// `autostart_mode`, and canonicalize the hotkey combos.
    ///
    /// The limit is *reset* to the default, never clamped to the nearest bound:
    /// a value outside `1..=100` is only reachable by hand-editing, so it says
    /// nothing about which limit the user meant, and picking one for them would
    /// silently move their volume ceiling. `default_version` makes the same
    /// choice in the other direction: a file with no `version` field is parsed
    /// as the current schema and left unmigrated, because there is no older
    /// schema it can be shown to belong to.
    fn migrate(mut cfg: Self) -> Self {
        // Scope to v1: that schema could not tell an explicit `zh` choice
        // apart from its own default, so its `zh` re-picks once. From v2 on,
        // `zh` is an explicit choice and must survive migration.
        if cfg.version < 2 && cfg.lang == Lang::Zh {
            cfg.lang = Lang::System;
        }
        // v3 had a bare boolean whose default was `true`; it wins over the new
        // field's default for any file older than v4.
        if cfg.version < 4
            && let Some(enabled) = cfg.legacy_autostart
        {
            cfg.autostart_mode = if enabled {
                AutostartMode::User
            } else {
                AutostartMode::Off
            };
        }
        cfg.legacy_autostart = None;
        cfg.version = CURRENT_VERSION;
        if !(1..=100).contains(&cfg.volume_limit) {
            // Reset, never clamped: the doc comment above says why.
            tracing::warn!(
                "volume_limit {} is outside 1..=100; resetting to the default {}",
                cfg.volume_limit,
                default_volume_limit()
            );
            cfg.volume_limit = default_volume_limit();
        }
        cfg.hotkeys.normalize();
        cfg
    }

    /// Back up offending bytes before resetting; failed backups write-protect the session.
    fn backup_and_reset(bytes: &[u8], path: &Path) -> Self {
        let file_name = path
            .file_name()
            .map_or_else(|| "config.json".into(), |n| n.to_string_lossy().to_string());
        let backup = path.with_file_name(format!("{file_name}.bak.{}", unique_token()));
        let mut def = Self::default();
        match stage_file(&backup, bytes) {
            Ok(()) => {
                // Reset only once the offending bytes are safe elsewhere: this
                // rewrite destroys them, and the warning above promised a backup.
                if let Err(e) = def.save_to(path) {
                    tracing::warn!("config reset write failed: {e}");
                }
            }
            Err(e) => {
                def.load_failed = true;
                tracing::warn!(
                    "config backup failed ({e}); leaving the file in place and disabling saves for this session"
                );
            }
        }
        def
    }

    /// Synchronous atomic save: write to a unique temporary file alongside the
    /// target then rename. The unique suffix avoids races between concurrent
    /// callers. A degraded temp-fallback config warns once at startup (see
    /// [`Self::load`]), not on every save.
    /// The file is JSONC: [`config_comment_header`] is written above the JSON
    /// body so users learn the manual hotkey format in place.
    ///
    /// # Errors
    ///
    /// Returns `io::Error` if the file could not be read or safely backed up at
    /// startup, or if directory creation, write, or rename fails.
    ///
    /// # Panics
    ///
    /// If the config cannot be serialized. `AppConfig` holds only strings,
    /// numbers and bools, so serializing a value built by this crate cannot
    /// fail; the panic marks that invariant rather than a user error.
    pub fn save_to(&self, path: &Path) -> std::io::Result<()> {
        if self.load_failed {
            return Err(std::io::Error::other(
                "config could not be read or safely backed up at startup; refusing to overwrite it",
            ));
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(self).expect("AppConfig serialization never fails");
        let body = format!("{}\n{json}\n", config_comment_header(path));
        let tmp_path = {
            let file_name = path
                .file_name()
                .map_or_else(|| "config.json".into(), |n| n.to_string_lossy().to_string());
            path.with_file_name(format!("{file_name}.tmp.{}", unique_token()))
        };
        // Flushed before the rename: the rename is atomic for readers, but on
        // its own it can land with the new name and old or empty contents after
        // a power loss — the one way a settings file loses everything. Small
        // and rare (user actions only), so the fsync is worth it here.
        let staged = stage_file(&tmp_path, body.as_bytes());
        // On Windows rename uses MoveFileExW(REPLACE_EXISTING) and atomically replaces.
        // Any failure removes the staged copy: the token is unique per call, so
        // a leftover is never reclaimed and one accumulates per failed save.
        match staged.and_then(|()| std::fs::rename(&tmp_path, path)) {
            Ok(()) => Ok(()),
            Err(e) => {
                let _ = std::fs::remove_file(&tmp_path);
                Err(e)
            }
        }
    }
}

/// Clamp `volume` according to `cfg`.
/// Output is always capped to 100 to preserve invariant,
/// even if `volume_limit` is out of range via direct construction.
#[must_use]
pub fn clamp_volume(volume: u32, cfg: &AppConfig) -> u32 {
    if cfg.volume_limit_enabled {
        volume.min(cfg.volume_limit.min(100))
    } else {
        volume.min(100)
    }
}

#[cfg(test)]
mod tests;
