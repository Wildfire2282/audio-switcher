//! Unit tests for the sibling module.
//!
//! Kept in its own file so a production read does not drag the tests along:
//! an agent changing this module reads the module, and one changing the
//! behaviour reads this file. `use super::*` still reaches every private item.

use super::*;
use tempfile::tempdir;

#[test]
fn default_values() {
    let c = AppConfig::default();
    assert_eq!(c.lang, Lang::System);
    assert_eq!(serde_json::to_string(&c.lang).unwrap(), "\"system\"");
    assert!(c.volume_limit_enabled);
    assert_eq!(c.volume_limit, 25);
    assert_eq!(c.autostart_mode, AutostartMode::User);
    assert_eq!(c.version, CURRENT_VERSION);
}

/// The stored spelling is the contract `config.json` and older files are read
/// back through, so it is asserted through serde rather than a hand-written
/// mapping that could drift from the `rename_all` attribute.
#[test]
fn lang_round_trips_through_the_storage_format() {
    for (lang, stored) in [
        (Lang::System, "\"system\""),
        (Lang::Zh, "\"zh\""),
        (Lang::En, "\"en\""),
    ] {
        assert_eq!(serde_json::to_string(&lang).unwrap(), stored);
        assert_eq!(serde_json::from_str::<Lang>(stored).unwrap(), lang);
    }
}

#[test]
fn path_chain_prefers_appdata_then_localappdata_then_temp() {
    // Absolute roots built from the real temp dir: portable across OSes.
    let base = tempdir().unwrap().keep();
    let roaming = base.join("Roaming");
    let local = base.join("Local");
    let tmp = base.join("Tmp");
    let (appdata_path, degraded) = resolve_for(
        Some(roaming.to_string_lossy().as_ref()),
        Some(local.to_string_lossy().as_ref()),
        &tmp,
    );
    assert!(!degraded);
    assert_eq!(
        appdata_path,
        roaming.join("audio-switcher").join("config.json")
    );
    let (local_path, degraded) = resolve_for(None, Some(local.to_string_lossy().as_ref()), &tmp);
    assert!(!degraded);
    assert_eq!(local_path, local.join("audio-switcher").join("config.json"));
    let (temp_path, degraded) = resolve_for(None, None, &tmp);
    assert!(degraded);
    assert_eq!(temp_path, tmp.join("audio-switcher").join("config.json"));
    // No ./config.json fallback anywhere in the chain.
    assert!(temp_path.is_absolute());
}

/// The only thing that turns an OS locale into a language, and the
/// traditional-Chinese branch has no other coverage: it must fall back to
/// English rather than to Simplified.
#[test]
fn locale_names_resolve_to_a_language() {
    for (locale, expected) in [
        ("zh-CN", Lang::Zh),
        ("zh", Lang::Zh),
        ("ZH-cn", Lang::Zh),
        ("zh-TW", Lang::En),
        ("zh-Hant-TW", Lang::En),
        ("zh_HK", Lang::En),
        // An explicit script tag wins over the region's Traditional default.
        ("zh-Hans-HK", Lang::Zh),
        ("zh-Hans-TW", Lang::Zh),
        ("en-US", Lang::En),
        ("de-DE", Lang::En),
        ("", Lang::En),
    ] {
        assert_eq!(Lang::for_locale_name(locale), expected, "{locale}");
    }
}

#[test]
fn explicit_modes_survive_effective() {
    let zh = AppConfig {
        lang: Lang::Zh,
        ..Default::default()
    };
    let en = AppConfig {
        lang: Lang::En,
        ..Default::default()
    };
    assert_eq!(zh.effective_lang(), Lang::Zh);
    assert_eq!(en.effective_lang(), Lang::En);
    // System resolves through the OS locale and nowhere else; the enumeration
    // this replaced accepted every variant, so it asserted nothing.
    let sys = AppConfig::default();
    assert_eq!(sys.effective_lang(), Lang::system());
}

#[test]
fn clamp_enabled() {
    let cfg = AppConfig {
        volume_limit_enabled: true,
        volume_limit: 25,
        ..Default::default()
    };
    assert_eq!(clamp_volume(30, &cfg), 25);
    assert_eq!(clamp_volume(20, &cfg), 20);
}

#[test]
fn clamp_disabled() {
    let cfg = AppConfig {
        volume_limit_enabled: false,
        ..Default::default()
    };
    assert_eq!(clamp_volume(80, &cfg), 80);
    assert_eq!(clamp_volume(100, &cfg), 100);
    // Disabled still preserves the 0..=100 invariant.
    assert_eq!(clamp_volume(120, &cfg), 100);
}

#[test]
fn clamp_enabled_out_of_range_limit_still_caps_at_100() {
    // Defensive: direct struct construction can bypass migrate() clamping.
    let cfg = AppConfig {
        volume_limit_enabled: true,
        volume_limit: 200,
        ..Default::default()
    };
    assert_eq!(clamp_volume(150, &cfg), 100);
    assert_eq!(clamp_volume(80, &cfg), 80);
}

#[test]
fn persistence_with_tempfile() {
    let dir = tempdir().unwrap();
    let path = AppConfig::config_path_for(dir.path());
    let cfg = AppConfig {
        lang: Lang::En,
        volume_limit: 50,
        ..Default::default()
    };
    cfg.save_to(&path).unwrap();
    let loaded = AppConfig::load_from(&path);
    assert_eq!(loaded.lang, Lang::En);
    assert_eq!(loaded.volume_limit, 50);
}

#[test]
fn migration_version_bump() {
    let dir = tempdir().unwrap();
    let path = AppConfig::config_path_for(dir.path());
    let old = r#"{"version":0,"lang":"en","volume_limit_enabled":true,"volume_limit":25,"autostart":true}"#;
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, old).unwrap();
    let loaded = AppConfig::load_from(&path);
    assert_eq!(loaded.version, CURRENT_VERSION);
    assert_eq!(loaded.lang, Lang::En);
}

#[test]
fn future_schema_version_is_backed_up_and_reset_not_downgraded() {
    // A newer build's file must not be silently renumbered to this schema:
    // the next save would rewrite it in a format that loses what changed.
    let (cfg, dir) = load_raw(
        r#"{"version":99,"lang":"zh","volume_limit_enabled":false,"volume_limit":42,"autostart_mode":"off"}"#,
    );
    assert_eq!(cfg, AppConfig::default());
    let backup = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(Result::ok)
        .find(|e| e.file_name().to_string_lossy().contains(".bak."))
        .expect("a future-schema config must leave a backup");
    let backed_up = std::fs::read_to_string(backup.path()).unwrap();
    assert!(backed_up.contains("\"version\":99"), "{backed_up}");
}

#[test]
fn volume_limit_degrades_at_the_field_not_the_file() {
    // The tolerant legacy field: a bad value costs the field (default 25),
    // never the language/autostart/hotkeys around it. An integral float is
    // a hand-editing accident and reads as its integer.
    for (raw_limit, expected) in [
        ("50.0", 50),
        ("50.5", 25),
        ("-5", 25),
        ("\"abc\"", 25),
        ("\"50.0\"", 50),
        ("0", 25),
        ("200", 25),
        ("true", 25),
    ] {
        let raw = format!(
            r#"{{"version":4,"lang":"en","volume_limit_enabled":true,"volume_limit":{raw_limit},"autostart_mode":"off"}}"#
        );
        let (cfg, dir) = load_raw(&raw);
        assert_eq!(cfg.volume_limit, expected, "volume_limit={raw_limit}");
        assert_eq!(cfg.lang, Lang::En, "volume_limit={raw_limit}");
        assert_eq!(cfg.autostart_mode, AutostartMode::Off, "{raw_limit}");
        let backup = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .any(|e| e.file_name().to_string_lossy().contains(".bak."));
        assert!(!backup, "volume_limit={raw_limit} must not reset the file");
    }
}

#[test]
fn migration_v1_zh_default_becomes_system() {
    // v1 defaulted to Zh; the implicit choice follows the system now.
    let dir = tempdir().unwrap();
    let path = AppConfig::config_path_for(dir.path());
    let old = r#"{"version":1,"lang":"zh","volume_limit_enabled":true,"volume_limit":25,"autostart":true}"#;
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, old).unwrap();
    let loaded = AppConfig::load_from(&path);
    assert_eq!(loaded.version, CURRENT_VERSION);
    assert_eq!(loaded.lang, Lang::System);
}

#[test]
fn migration_v2_explicit_zh_stays() {
    let dir = tempdir().unwrap();
    let path = AppConfig::config_path_for(dir.path());
    let raw = r#"{"version":2,"lang":"zh","volume_limit_enabled":true,"volume_limit":25,"autostart":true}"#;
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, raw).unwrap();
    let loaded = AppConfig::load_from(&path);
    assert_eq!(loaded.lang, Lang::Zh);
}

#[test]
fn migration_v3_autostart_boolean_becomes_mode() {
    // v3 stored a bare boolean and defaulted it to true; it folds into the
    // current-user mode, and the legacy key is never written back.
    let dir = tempdir().unwrap();
    let path = AppConfig::config_path_for(dir.path());
    let raw = r#"{"version":3,"lang":"en","volume_limit_enabled":true,"volume_limit":25,"autostart":true}"#;
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, raw).unwrap();
    let loaded = AppConfig::load_from(&path);
    assert_eq!(loaded.autostart_mode, AutostartMode::User);
    loaded.save_to(&path).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("\"autostart_mode\""), "{text}");
    assert!(
        !text.contains("\"autostart\":"),
        "the legacy key must not be rewritten: {text}"
    );
}

#[test]
fn corrupted_fallback() {
    let dir = tempdir().unwrap();
    let path = AppConfig::config_path_for(dir.path());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "not json").unwrap();
    let loaded = AppConfig::load_from(&path);
    assert_eq!(loaded, AppConfig::default());
    assert!(path.exists());
    // The offending bytes survive: the warning promises a backup, and the
    // reset only rewrites the file once that backup write succeeded.
    let backup = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(Result::ok)
        .find(|e| e.file_name().to_string_lossy().contains(".bak."))
        .expect("corrupt config must leave a backup");
    assert_eq!(
        std::fs::read_to_string(backup.path()).unwrap(),
        "not json",
        "the backup must hold the bytes that failed to parse"
    );
    let mut recovered = loaded;
    recovered.volume_limit = 50;
    recovered.save_to(&path).unwrap();
    assert_eq!(AppConfig::load_from(&path).volume_limit, 50);
    assert_eq!(std::fs::read(backup.path()).unwrap(), b"not json");
}

#[test]
fn failed_backup_keeps_later_saves_write_protected() {
    let dir = tempdir().unwrap();
    // The source name fits a filesystem component; adding a backup suffix does not.
    let original_path = dir.path().join("c".repeat(255));
    let raw = b"not json\xff";
    std::fs::write(&original_path, raw).unwrap();
    let mut cfg = AppConfig::load_from(&original_path);
    assert_eq!(std::fs::read(&original_path).unwrap(), raw);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

    // Remove the path-length obstacle so only the session guard can reject saving.
    let path = AppConfig::config_path_for(dir.path());
    std::fs::rename(&original_path, &path).unwrap();
    cfg.volume_limit = 50;
    for _ in 0..2 {
        assert!(
            cfg.save_to(&path).is_err(),
            "a failed backup must protect later saves even after the IO obstacle is gone"
        );
        assert_eq!(std::fs::read(&path).unwrap(), raw);
    }
    assert!(
        serde_json::to_value(&cfg)
            .unwrap()
            .get("load_failed")
            .is_none()
    );
}

#[test]
fn successful_backup_allows_retry_after_reset_write_fails() {
    let dir = tempdir().unwrap();
    let path = AppConfig::config_path_for(dir.path());
    // A directory blocks the reset rename, not the sibling backup write.
    std::fs::create_dir(&path).unwrap();
    let raw = b"not json";
    let mut cfg = AppConfig::load_from_bytes(raw, &path);
    assert!(path.is_dir(), "the reset must have failed");
    let backup = std::fs::read_dir(dir.path())
        .unwrap()
        .map(Result::unwrap)
        .find(|entry| entry.path().is_file())
        .expect("the successful backup must survive the failed reset");
    assert_eq!(std::fs::read(backup.path()).unwrap(), raw);

    std::fs::remove_dir(&path).unwrap();
    cfg.volume_limit = 50;
    cfg.save_to(&path).unwrap();
    assert_eq!(AppConfig::load_from(&path).volume_limit, 50);
    assert_eq!(std::fs::read(backup.path()).unwrap(), raw);
}

#[test]
fn an_unreadable_config_is_never_overwritten() {
    // The read-error path returns defaults for this session, but a later menu
    // action calls `save_to`: without the refusal that save would rename a
    // defaults file over settings this session never saw.
    let dir = tempdir().unwrap();
    let path = AppConfig::config_path_for(dir.path());
    std::fs::create_dir(&path).unwrap();
    let cfg = AppConfig::load_from(&path);
    assert_eq!(cfg.lang, Lang::System);
    assert!(
        cfg.save_to(&path).is_err(),
        "a config that could not be read must not be replaced"
    );
    assert!(path.is_dir(), "the unreadable path must survive");
}

#[test]
fn unknown_field_rejected_loudly() {
    // deny_unknown_fields: typos reset to defaults with a backup, never
    // silently ignored (replaces the old wheel_acceleration tolerance).
    let dir = tempdir().unwrap();
    let path = AppConfig::config_path_for(dir.path());
    let raw = r#"{"version":2,"lang":"system","volume_limit_enabled":true,"volume_limit":25,"wheel_acceleration":false,"autostart":true}"#;
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, raw).unwrap();
    let loaded = AppConfig::load_from(&path);
    assert_eq!(loaded, AppConfig::default());
    let backup = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(Result::ok)
        .any(|e| e.file_name().to_string_lossy().contains(".bak."));
    assert!(backup, "corrupt config must leave a backup");
}

#[test]
fn unknown_lang_value_rejected_loudly() {
    let dir = tempdir().unwrap();
    let path = AppConfig::config_path_for(dir.path());
    let raw = r#"{"version":2,"lang":"fr","volume_limit_enabled":true,"volume_limit":25,"autostart":true}"#;
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, raw).unwrap();
    let loaded = AppConfig::load_from(&path);
    assert_eq!(loaded, AppConfig::default());
}

#[test]
fn legacy_file_imported_once_under_each_alias_spelling() {
    // v1 wrote the limit as `VolumeLimit`/`volumeLimit`, sometimes as a
    // string: the alias pair plus the tolerant deserializer is the whole
    // upgrade path, so each spelling is pinned here.
    for raw in [
        r#"{"version":1,"lang":"en","volume_limit_enabled":true,"VolumeLimit":"50","autostart":true}"#,
        r#"{"version":1,"lang":"en","volume_limit_enabled":true,"volumeLimit":50,"autostart":true}"#,
    ] {
        let dir = tempdir().unwrap();
        let new_path = dir.path().join("new").join("config.json");
        let legacy_path = dir.path().join("legacy").join("config.json");
        std::fs::create_dir_all(legacy_path.parent().unwrap()).unwrap();
        std::fs::write(&legacy_path, raw).unwrap();
        assert!(import_legacy_file(&new_path, &legacy_path).is_some());
        let loaded = AppConfig::load_from(&new_path);
        assert_eq!(loaded.lang, Lang::En);
        assert_eq!(loaded.volume_limit, 50);
        // Second run is a no-op (new path exists now).
        assert!(import_legacy_file(&new_path, &legacy_path).is_none());
    }
}

#[test]
fn future_schema_legacy_file_is_ignored_not_imported() {
    let dir = tempdir().unwrap();
    let new_path = dir.path().join("new").join("config.json");
    let legacy_path = dir.path().join("legacy").join("config.json");
    std::fs::create_dir_all(legacy_path.parent().unwrap()).unwrap();
    std::fs::write(
        &legacy_path,
        r#"{"version":99,"lang":"en","volume_limit":42}"#,
    )
    .unwrap();
    assert!(import_legacy_file(&new_path, &legacy_path).is_none());
    assert!(
        !new_path.exists(),
        "a future legacy file must not be copied"
    );
    assert!(legacy_path.exists(), "the future legacy file must survive");
}

#[test]
fn a_parsed_legacy_config_runs_the_session_when_the_copy_fails() {
    // Losing the file to a disk error must not lose the settings twice: the
    // import hands the migrated config back even when the copy cannot be made.
    let dir = tempdir().unwrap();
    let new_path = dir.path().join("new").join("config.json");
    let legacy_path = dir.path().join("legacy").join("config.json");
    std::fs::create_dir_all(legacy_path.parent().unwrap()).unwrap();
    std::fs::write(
        &legacy_path,
        r#"{"version":1,"lang":"en","volume_limit_enabled":true,"VolumeLimit":"50","autostart":true}"#,
    )
    .unwrap();
    // `new` is a plain file, so nothing can be written under it.
    std::fs::write(dir.path().join("new"), b"occupied").unwrap();
    let cfg = import_legacy_file(&new_path, &legacy_path).expect("parsed legacy config");
    assert_eq!(cfg.lang, Lang::En);
    assert_eq!(cfg.volume_limit, 50);
}

#[test]
fn unparsable_legacy_file_is_reported_and_left_alone() {
    // One key removed from the schema fails the whole parse
    // (`deny_unknown_fields`): the import must not write defaults over the
    // user's settings and then claim success. The old file survives on disk as
    // the recoverable copy.
    let dir = tempdir().unwrap();
    let new_path = dir.path().join("new").join("config.json");
    let legacy_path = dir.path().join("legacy").join("config.json");
    std::fs::create_dir_all(legacy_path.parent().unwrap()).unwrap();
    std::fs::write(
        &legacy_path,
        r#"{"version":1,"lang":"en","wheel_acceleration":false}"#,
    )
    .unwrap();
    assert!(import_legacy_file(&new_path, &legacy_path).is_none());
    assert!(
        !new_path.exists(),
        "defaults must not replace an unreadable legacy file"
    );
    assert!(
        legacy_path.exists(),
        "the unreadable legacy file must survive"
    );
}

/// Load `raw` from a fresh temp file, returning the config plus its dir.
fn load_raw(raw: &str) -> (AppConfig, tempfile::TempDir) {
    let dir = tempdir().unwrap();
    let path = AppConfig::config_path_for(dir.path());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, raw).unwrap();
    (AppConfig::load_from(&path), dir)
}

#[test]
fn hotkeys_off_by_default_and_migrated_from_v2() {
    // A v2 file has no `hotkeys` object: nothing is bound, and the file
    // is only renumbered (no hotkey is invented on migration).
    let (cfg, _dir) = load_raw(
        r#"{"version":2,"lang":"en","volume_limit_enabled":true,"volume_limit":25,"autostart":true}"#,
    );
    assert_eq!(cfg.version, CURRENT_VERSION);
    assert_eq!(cfg.hotkeys, Hotkeys::default());
    for action in HotkeyAction::ALL {
        assert_eq!(cfg.hotkeys.get(action), None);
    }
}

#[test]
fn hotkey_combos_are_canonicalized() {
    let (cfg, _dir) = load_raw(
        r#"{"version":3,"lang":"en","volume_limit_enabled":true,"volume_limit":25,"autostart":true,
                "hotkeys":{"mute":"ctrl+alt+m","volume_up":" ALT + Ctrl + Up ","volume_down":"","prev_device":null}}"#,
    );
    assert_eq!(cfg.hotkeys.get(HotkeyAction::Mute), Some("Ctrl+Alt+M"));
    assert_eq!(cfg.hotkeys.get(HotkeyAction::VolumeUp), Some("Ctrl+Alt+Up"));
    // Empty and null both mean "off"; nothing is bound implicitly.
    assert_eq!(cfg.hotkeys.get(HotkeyAction::VolumeDown), None);
    assert_eq!(cfg.hotkeys.get(HotkeyAction::PrevDevice), None);
}

#[test]
fn invalid_hotkey_combo_dropped_without_resetting_the_file() {
    // A bad combo (no modifier) disables just that action; the rest of the
    // file survives (unlike an unknown field, which resets).
    let (cfg, _dir) = load_raw(
        r#"{"version":3,"lang":"en","volume_limit_enabled":true,"volume_limit":50,"autostart":false,
                "hotkeys":{"mute":"M","next_device":"Ctrl+Alt+Right"}}"#,
    );
    assert_eq!(cfg.hotkeys.get(HotkeyAction::Mute), None);
    assert_eq!(
        cfg.hotkeys.get(HotkeyAction::NextDevice),
        Some("Ctrl+Alt+Right")
    );
    assert_eq!(cfg.volume_limit, 50);
    // The v3 boolean folds into the mode: `false` means no autostart entry.
    assert_eq!(cfg.autostart_mode, AutostartMode::Off);
}

#[test]
fn unknown_hotkey_field_rejected_loudly() {
    // A typo inside `hotkeys` is a config error, not a silent no-op.
    let (cfg, dir) = load_raw(
        r#"{"version":3,"lang":"en","volume_limit_enabled":true,"volume_limit":25,"autostart":true,
                "hotkeys":{"mutee":"Ctrl+Alt+M"}}"#,
    );
    assert_eq!(cfg, AppConfig::default());
    let backup = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(Result::ok)
        .any(|e| e.file_name().to_string_lossy().contains(".bak."));
    assert!(backup, "corrupt config must leave a backup");
}

#[test]
fn example_combos_round_trip_through_config() {
    // Manual-only hotkeys: storing canonical combos must survive a reload
    // byte-identically (header comments are stripped on load).
    let mut cfg = AppConfig::default();
    let combos = [
        (HotkeyAction::Mute, "Ctrl+Alt+M"),
        (HotkeyAction::VolumeUp, "Ctrl+Alt+Up"),
        (HotkeyAction::VolumeDown, "Ctrl+Alt+Down"),
        (HotkeyAction::NextDevice, "Ctrl+Alt+Right"),
        (HotkeyAction::PrevDevice, "Ctrl+Alt+Left"),
    ];
    for (action, combo) in combos {
        let parsed = combo.parse::<Hotkey>().unwrap();
        cfg.hotkeys.set(action, Some(parsed.to_string()));
    }
    let dir = tempdir().unwrap();
    let path = AppConfig::config_path_for(dir.path());
    cfg.save_to(&path).unwrap();
    let loaded = AppConfig::load_from(&path);
    assert_eq!(loaded.hotkeys, cfg.hotkeys);
}

#[test]
fn saved_file_carries_bilingual_hotkey_guidance() {
    let dir = tempdir().unwrap();
    let path = AppConfig::config_path_for(dir.path());
    AppConfig::default().save_to(&path).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(
        text.starts_with("//"),
        "config must open with comment header"
    );
    assert!(text.contains("Hotkeys / 快捷键"), "{text}");
    assert!(text.contains("默认无绑定"), "{text}");
    assert!(text.contains("\"hotkeys\""), "{text}");
    // Header + JSON still loads (comments stripped).
    let loaded = AppConfig::load_from(&path);
    assert_eq!(loaded, AppConfig::default());
}

#[test]
fn header_names_the_file_that_was_written() {
    // The lookup chain falls back to `%LOCALAPPDATA%` and then to temp, so a
    // hard-coded location line names a file that may not exist.
    let header = config_comment_header(Path::new(r"X:\y\config.json"));
    assert!(header.contains(r"X:\y\config.json"), "{header}");
    assert!(header.contains("Hotkeys / 快捷键"), "{header}");
}

#[test]
fn a_utf8_bom_is_accepted_when_an_editor_adds_one() {
    // Notepad saves UTF-8 with a BOM in some versions; without the strip the
    // parse fails and the user's whole config is backed up and reset.
    let (cfg, _dir) = load_raw("\u{feff}{\"lang\":\"en\"}");
    assert_eq!(cfg.lang, Lang::En);
    assert_eq!(cfg.version, CURRENT_VERSION);
}

#[test]
fn line_and_block_comments_are_stripped_outside_strings() {
    let (cfg, _dir) = load_raw(
        "// leading note\n{\"version\":3,\"lang\":\"en\",/* block \n note */\"volume_limit_enabled\":true,\"volume_limit\":25,\"autostart\":true,\n\"hotkeys\":{\"mute\":\"Ctrl+Alt+M\" // trailing note\n}}",
    );
    assert_eq!(cfg.hotkeys.get(HotkeyAction::Mute), Some("Ctrl+Alt+M"));
    // `//` inside a string value is preserved, not treated as a comment.
    let raw = r#"{"version":3,"lang":"en","volume_limit_enabled":true,"volume_limit":25,"autostart":true,
            "hotkeys":{"mute":"Ctrl+Alt+M"}} // ok"#;
    let (cfg2, _d2) = load_raw(raw);
    assert_eq!(cfg2.hotkeys.get(HotkeyAction::Mute), Some("Ctrl+Alt+M"));
}

#[test]
fn jsonc_quirks_neither_glue_tokens_nor_reset_the_file() {
    // A trailing comma is a hand-editing habit, not corruption.
    let (cfg, _dir) = load_raw(
        r#"{"version":4,"lang":"en","volume_limit":42,"hotkeys":{"mute":"Ctrl+Alt+M",},}"#,
    );
    assert_eq!(cfg.lang, Lang::En);
    assert_eq!(cfg.volume_limit, 42);
    assert_eq!(cfg.hotkeys.get(HotkeyAction::Mute), Some("Ctrl+Alt+M"));

    // Commas inside strings are data, not syntax.
    assert_eq!(
        strip_json_comments(br#"{"a":",]}"}"#),
        br#"{"a":",]}"}"#.to_vec()
    );

    // A block comment between digits must not glue them into a new number:
    // `2/*x*/5` is not `25`, so the file fails loudly instead of parsing as
    // a limit nobody chose.
    let (cfg, _dir) = load_raw(r#"{"version":4,"lang":"en","volume_limit":2/*x*/5}"#);
    assert_eq!(cfg, AppConfig::default());
}

#[test]
fn merge_disk_hotkeys_refuses_to_clobber_an_unreadable_edit() {
    // A half-written file (editor mid-save) must stop the caller's save:
    // `false` is the signal, and the in-memory hotkeys stay untouched.
    let dir = tempdir().unwrap();
    let path = dir.path().join("config.json");
    std::fs::write(&path, r#"{"hotkeys":{"mute":"Ctrl+Alt+M""#).unwrap();
    let mut session = AppConfig::default();
    assert!(!session.merge_disk_hotkeys(&path));
    assert_eq!(session.hotkeys.get(HotkeyAction::Mute), None);
}

#[test]
fn merge_disk_hotkeys_salvages_hotkeys_from_a_partly_broken_file() {
    // An unknown field elsewhere fails the strict parse, but the hotkeys
    // object itself is intact and must survive the next menu save.
    let dir = tempdir().unwrap();
    let path = dir.path().join("config.json");
    std::fs::write(
        &path,
        r#"{"lang":"en","bogus":true,"hotkeys":{"mute":"ctrl+alt+m"}}"#,
    )
    .unwrap();
    let mut session = AppConfig::default();
    assert!(session.merge_disk_hotkeys(&path));
    assert_eq!(session.hotkeys.get(HotkeyAction::Mute), Some("Ctrl+Alt+M"));
}

#[test]
fn a_menu_save_keeps_hotkeys_edited_on_disk() {
    let dir = tempdir().unwrap();
    let path = AppConfig::config_path_for(dir.path());
    // On-disk: the user's hand edit, written after the session loaded.
    let mut disk = AppConfig::default();
    disk.hotkeys
        .set(HotkeyAction::Mute, Some("Ctrl+Alt+M".into()));
    disk.save_to(&path).unwrap();

    // In-memory: the session's copy from before the edit.
    let mut session = AppConfig::default();
    assert_eq!(session.hotkeys.get(HotkeyAction::Mute), None);
    session.merge_disk_hotkeys(&path);
    assert_eq!(
        session.hotkeys.get(HotkeyAction::Mute),
        Some("Ctrl+Alt+M"),
        "a menu save must not erase an edit made since startup"
    );

    // A missing file leaves the in-memory value alone.
    let mut untouched = AppConfig::default();
    untouched
        .hotkeys
        .set(HotkeyAction::VolumeUp, Some("Ctrl+Alt+Up".into()));
    untouched.merge_disk_hotkeys(&dir.path().join("absent.json"));
    assert_eq!(
        untouched.hotkeys.get(HotkeyAction::VolumeUp),
        Some("Ctrl+Alt+Up")
    );
}
