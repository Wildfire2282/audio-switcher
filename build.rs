//! Build script: single-source versioning from `CARGO_PKG_VERSION`.
#![allow(missing_docs)]
fn main() {
    // Resources embed only for the Windows target; other targets are
    // unsupported (see lib.rs), so there is nothing to embed for them.
    if std::env::var("CARGO_CFG_WINDOWS").is_err() {
        return;
    }
    println!("cargo:rerun-if-changed=audio-switcher.manifest");
    println!("cargo:rerun-if-changed=icons/app.ico");
    // The VERSIONINFO strings below are generated from `CARGO_PKG_VERSION`:
    // without this trigger a version bump alone would leave the embedded
    // resources describing the previous release.
    println!("cargo:rerun-if-changed=Cargo.toml");
    println!("cargo:rerun-if-changed=build.rs");

    // Manifest assemblyIdentity: first three Cargo segments + `.0`,
    // prerelease/build suffixes stripped. Humans edit Cargo.toml only.
    let cargo_version = std::env::var("CARGO_PKG_VERSION").expect("CARGO_PKG_VERSION set by cargo");
    let win_version = manifest_version(&cargo_version);
    let source =
        std::fs::read_to_string("audio-switcher.manifest").expect("manifest source readable");
    let generated_xml = source.replace(
        r#"version="0.0.0.0""#,
        &format!(r#"version="{win_version}""#),
    );
    assert!(
        generated_xml != source,
        "manifest placeholder version 0.0.0.0 missing"
    );
    let out_dir = std::path::PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR set by cargo"));
    let manifest_path = out_dir.join("audio-switcher.manifest");
    std::fs::write(&manifest_path, generated_xml).expect("generated manifest writable");

    // One .rc carries the icon, the VERSIONINFO block and the DPI manifest,
    // so the three resources can never drift to different versions.
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR")
        .expect("CARGO_MANIFEST_DIR set by cargo")
        .replace('\\', "/");
    let rc_path = out_dir.join("audio-switcher.rc");
    let rc_text = resource_script(
        &win_version,
        &cargo_version,
        &std::env::var("CARGO_PKG_NAME").expect("CARGO_PKG_NAME set by cargo"),
        &format!("{manifest_dir}/icons/app.ico"),
        &manifest_path.to_string_lossy().replace('\\', "/"),
    );
    std::fs::write(&rc_path, rc_text).expect("generated resource script writable");
    embed_resource::compile(&rc_path, embed_resource::NONE)
        .manifest_required()
        .expect("Windows resource compilation failed");
}

/// The `.rc` for the icon, VERSIONINFO and manifest. `numeric` is the dotted
/// quad (`0.9.5.0`); `version` and `name` are the verbatim Cargo strings the
/// string table carries.
fn resource_script(numeric: &str, version: &str, name: &str, icon: &str, manifest: &str) -> String {
    let quad = numeric.split('.').collect::<Vec<_>>().join(", ");
    // Numeric type IDs (24 = RT_MANIFEST, 1 VERSIONINFO under RT_VERSION):
    // the named forms (`1 RT_MANIFEST`, `VS_VERSION_INFO VERSIONINFO`) are
    // stored by some resource compilers as string-named resources, which the
    // loader's manifest/version lookups never match.
    format!(
        r#"1 ICON "{icon}"
1 24 "{manifest}"
1 VERSIONINFO
FILEVERSION {quad}
PRODUCTVERSION {quad}
FILEFLAGSMASK 0x3fL
FILEFLAGS 0x0L
FILEOS 0x40004L
FILETYPE 0x1L
FILESUBTYPE 0x0L
BEGIN
    BLOCK "StringFileInfo"
    BEGIN
        BLOCK "040904B0"
        BEGIN
            VALUE "FileDescription", "{name}"
            VALUE "ProductName", "{name}"
            VALUE "FileVersion", "{version}"
            VALUE "ProductVersion", "{version}"
        END
    END
    BLOCK "VarFileInfo"
    BEGIN
        VALUE "Translation", 0x409, 0x4b0
    END
END
"#
    )
}

/// `0.3.0` → `0.3.0.0`; `1.2.3-rc.1` → `1.2.3.0`; `1.2.3+build` → `1.2.3.0`.
fn manifest_version(cargo: &str) -> String {
    // Both the prerelease suffix and the build metadata are illegal in a
    // FILEVERSION quad.
    let base = cargo.split(['-', '+']).next().unwrap_or(cargo);
    let mut parts: Vec<&str> = base.split('.').collect();
    while parts.len() < 3 {
        parts.push("0");
    }
    format!("{}.{}.{}.0", parts[0], parts[1], parts[2])
}
