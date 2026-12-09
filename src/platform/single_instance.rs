//! Single-instance guard — prevents multiple tray processes.
//!
//! The guard is a named session-local mutex (`CreateMutexW`, no `Global\`
//! prefix) — exactly the primitive the replaced `single-instance` crate
//! used on Windows, so an old binary and this build still exclude each
//! other when they overlap during an upgrade.
//!
//! [`SingleInstanceGuard::acquire`] separates "already running" (`Ok(None)`,
//! the caller exits silently with 0) from "creation failed" (`Err`, the
//! caller dialogs and exits with 1).

use thiserror::Error;

/// Failure to create the single-instance primitive (ACL/namespace error).
#[derive(Debug, Error)]
pub enum InstanceError {
    /// The OS primitive itself could not be created. The source keeps the
    /// Win32 error: `CreateMutexW`'s error code was the only clue and
    /// `String` flattened it away.
    #[error("single-instance guard creation failed: {0}")]
    CreateFailed(#[source] windows::core::Error),
}

/// RAII guard ensuring only one instance runs with the given `name`.
///
/// The handle is stored as a raw `isize` (0 = nothing held) so the
/// non-Windows stub needs no second struct shape.
pub struct SingleInstanceGuard {
    handle: isize,
}

impl std::fmt::Debug for SingleInstanceGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SingleInstanceGuard")
            .finish_non_exhaustive()
    }
}

impl SingleInstanceGuard {
    /// Try to acquire the single-instance lock.
    ///
    /// Returns `Ok(None)` when another instance already holds the lock,
    /// `Err` when the underlying OS primitive cannot be created.
    ///
    /// # Errors
    ///
    /// Returns the create-failed error when the OS primitive fails.
    pub fn acquire(name: &str) -> Result<Option<Self>, InstanceError> {
        #[cfg(windows)]
        {
            use windows::Win32::Foundation::{E_INVALIDARG, ERROR_ALREADY_EXISTS, GetLastError};
            use windows::Win32::System::Threading::CreateMutexW;
            use windows::core::PCWSTR;

            if name.contains('\0') {
                return Err(InstanceError::CreateFailed(
                    windows::core::Error::from_hresult(E_INVALIDARG),
                ));
            }
            let wide = crate::platform::utf16::wide_z(name);
            // SAFETY: `wide` is NUL-terminated above and outlives the call;
            // a null security-attributes pointer inherits the caller's ACLs,
            // matching the primitive this replaces.
            let handle = unsafe { CreateMutexW(None, false, PCWSTR(wide.as_ptr())) }
                .map_err(InstanceError::CreateFailed)?;
            // SAFETY: reading the calling thread's last-error immediately
            // after the create, before any other Win32 call can overwrite it.
            let already_exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
            if already_exists {
                // SAFETY: `handle` was just returned by `CreateMutexW` and is
                // owned here; closing our duplicate handle leaves the owner's
                // mutex untouched.
                let _ = unsafe { windows::Win32::Foundation::CloseHandle(handle) };
                return Ok(None);
            }
            Ok(Some(Self {
                handle: handle.0 as isize,
            }))
        }
        #[cfg(not(windows))]
        {
            let _ = name;
            Ok(Some(Self { handle: 0 }))
        }
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        #[cfg(windows)]
        if self.handle != 0 {
            use windows::Win32::Foundation::{CloseHandle, HANDLE};
            // SAFETY: `handle` came from `CreateMutexW` in `acquire` and is
            // closed exactly once, here.
            let _ = unsafe { CloseHandle(HANDLE(self.handle as *mut std::ffi::c_void)) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acquire_unique_name() {
        let g = SingleInstanceGuard::acquire("audio-switcher-test-single-instance-unique-12345");
        assert!(matches!(g, Ok(Some(_))));
    }

    #[test]
    fn second_acquire_reports_running() {
        let _first =
            SingleInstanceGuard::acquire("audio-switcher-test-single-instance-twice-12345");
        let second =
            SingleInstanceGuard::acquire("audio-switcher-test-single-instance-twice-12345");
        assert!(matches!(second, Ok(None)));
    }

    #[test]
    #[cfg(windows)]
    fn interior_nul_name_is_rejected() {
        let rejected = SingleInstanceGuard::acquire("bad\0name");
        assert!(
            matches!(rejected, Err(InstanceError::CreateFailed(_))),
            "an interior NUL must fail outright, not truncate into a different mutex name"
        );
    }
}
