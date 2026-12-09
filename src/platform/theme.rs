//! Windows shell appearance read-back (theme and accent colour).
//!
//! The shell's own signals, not the per-app ones: the taskbar, the tray and
//! their context menus follow `SystemUsesLightTheme`. Both the theme and the
//! accent colour live in the registry the crate already opens for autostart, so
//! this costs no new dependency and no new `windows` feature.

#[cfg(windows)]
use super::utf16::wide_z;

/// Shell appearance the overlay mirrors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Appearance {
    /// Whether the shell (taskbar, tray, flyouts) is in its light theme.
    pub(crate) light: bool,
    /// Accent colour as `(r, g, b)`; `None` when it cannot be read.
    pub(crate) accent: Option<(u8, u8, u8)>,
}

/// `HKCU` subkey holding the shell theme switches.
#[cfg(windows)]
const KEY_PERSONALIZE: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Themes\Personalize";
/// `HKCU` subkey holding the accent colour (an `ABGR` DWORD).
#[cfg(windows)]
const KEY_DWM: &str = r"SOFTWARE\Microsoft\Windows\DWM";

/// Values that cannot be read fall back to the dark theme with no accent — the
/// appearance the overlay had before it became theme-aware.
pub(crate) fn appearance() -> Appearance {
    #[cfg(windows)]
    {
        Appearance {
            // Absent value ⇒ dark, matching the fallback above.
            light: read_dword(KEY_PERSONALIZE, "SystemUsesLightTheme").is_some_and(|v| v != 0),
            accent: read_dword(KEY_DWM, "AccentColor").map(accent_from_abgr),
        }
    }
    #[cfg(not(windows))]
    {
        Appearance {
            light: false,
            accent: None,
        }
    }
}

/// Unpack the registry's `0xAABBGGRR` accent into `(r, g, b)`.
#[cfg(windows)]
fn accent_from_abgr(raw: u32) -> (u8, u8, u8) {
    // Masked to a byte before narrowing, so the fallback never fires.
    let byte = |shift: u32| u8::try_from((raw >> shift) & 0xFF).unwrap_or(0);
    (byte(0), byte(8), byte(16))
}

/// Read a `REG_DWORD` from `HKCU\<subkey>`.
///
/// `None` covers every "not configured" case: missing key, missing value, a
/// value of another type, or a failed read.
#[cfg(windows)]
fn read_dword(subkey: &str, value: &str) -> Option<u32> {
    use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA};
    use windows::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_READ, REG_DWORD, REG_VALUE_TYPE, RegCloseKey, RegOpenKeyExW,
        RegQueryValueExW,
    };
    use windows::core::PCWSTR;

    let sub_w = wide_z(subkey);
    let name_w = wide_z(value);
    let mut hkey = HKEY(std::ptr::null_mut());
    // SAFETY: the subkey string outlives the call; `hkey` is written only on
    // success.
    let opened = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(sub_w.as_ptr()),
            None,
            KEY_READ,
            &raw mut hkey,
        )
    };
    if opened.is_err() {
        // A missing key is "not configured" and normal; a present-but-unopenable
        // one is not, and only the code tells them apart.
        if opened == ERROR_FILE_NOT_FOUND {
            tracing::debug!("appearance: HKCU\\{subkey} absent; using the default appearance");
        } else {
            tracing::warn!("appearance: cannot open HKCU\\{subkey}: {opened:?}");
        }
        return None;
    }
    let mut data = 0u32;
    let mut kind = REG_VALUE_TYPE(0);
    let mut len = u32::try_from(std::mem::size_of::<u32>()).unwrap_or(4);
    // SAFETY: `hkey` is open, the value name outlives the call, and the three
    // out-parameters are sized for exactly one DWORD.
    let read = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(name_w.as_ptr()),
            None,
            Some(&raw mut kind),
            Some((&raw mut data).cast::<u8>()),
            Some(&raw mut len),
        )
    };
    // SAFETY: balances the successful `RegOpenKeyExW` above, exactly once.
    unsafe {
        let closed = RegCloseKey(hkey);
        if closed.is_err() {
            tracing::debug!("appearance: closing HKCU\\{subkey} failed: {closed:?}");
        }
    }
    if read == ERROR_FILE_NOT_FOUND {
        // A missing value is "not configured", not a fault.
        tracing::debug!("appearance: {subkey}\\{value} absent; using the default");
        return None;
    }
    if read == ERROR_MORE_DATA {
        // The value is longer than a DWORD: another type holding data, i.e.
        // "not configured" — that is the debug path below, not a read fault.
        // (Checked before `is_err`, or this mislogs as "cannot read".)
        tracing::debug!("appearance: {subkey}\\{value} is not a DWORD");
        return None;
    }
    if read.is_err() {
        tracing::warn!("appearance: cannot read {subkey}\\{value}: {read:?}");
        return None;
    }
    if kind != REG_DWORD {
        // Another type is a configuration ("not set"), not a fault.
        tracing::debug!("appearance: {subkey}\\{value} is not a DWORD");
        return None;
    }
    Some(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(windows)]
    fn accent_unpacks_low_byte_first() {
        // The Windows default accent `#0078D4`, as the shell stores it.
        assert_eq!(accent_from_abgr(0xFFD4_7800), (0x00, 0x78, 0xD4));
        assert_eq!(accent_from_abgr(0x0000_0000), (0, 0, 0));
        assert_eq!(accent_from_abgr(0xFFFF_FFFF), (0xFF, 0xFF, 0xFF));
    }

    #[test]
    fn appearance_is_readable() {
        let appearance = appearance();
        // No assertion on the value: themes differ per machine. The point is
        // that the read path returns instead of panicking.
        let _ = appearance.light;
        let _ = appearance.accent;
    }
}
