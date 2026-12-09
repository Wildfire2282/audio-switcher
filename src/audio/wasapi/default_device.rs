//! Undocumented `IPolicyConfig` default-endpoint switching.
//!
//! The interface is not in any public SDK, so the vtable offsets are probed
//! per candidate CLSID and only a primary-offset `S_OK` counts. Every call is
//! raw: this module owns the `transmute` into a function pointer, so a
//! contract change here is a memory-safety change.
//!
//! Threading: called on the message-loop thread with COM already initialized
//! (see `WasapiBackend::set_default_inner`, the only caller).

use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
use windows::core::{GUID, HRESULT, Interface, PCWSTR};

#[cfg(windows)]
type SetDefaultEndpointFn =
    unsafe extern "system" fn(*mut std::ffi::c_void, PCWSTR, i32) -> HRESULT;
/// Set the default endpoint through undocumented `IPolicyConfig` interfaces.
///
/// # Safety
///
/// The caller must pass a NUL-free `device_id` (encoded below as UTF-16 with
/// a single terminator) and a valid `ERole` value for `role`, with COM
/// initialized on this thread. Offsets are probed per candidate: only the
/// primary offset with `S_OK` counts, so a mis-probe surfaces as an error
/// never as an out-of-bounds vtable read, and never as a call into a method
/// the object was not asked for: the vtable pointer and the primary-offset
/// slot are null-checked before the call (the QueryInterface slot and the
/// Release slot as well as the primary offset), and a candidate whose IID
/// `QueryInterface` refuses is skipped rather than called blind.
#[cfg(windows)]
pub(super) unsafe fn set_default_endpoint_raw(
    device_id: &str,
    role: i32,
) -> windows::core::Result<()> {
    use windows::core::IUnknown;
    // Multi-CLSID/vtable-offset fallback: Windows 11 builds differ, so a
    // single GUID/offset fails with 0x80040154 or mis-calls
    // SetEndpointVisibility (looks fine but never switches).
    // Per audioswitch/IPolicyConfig.h:
    //   IPolicyConfig::SetDefaultEndpoint @ vtbl[13]
    //   IPolicyConfigVista::SetDefaultEndpoint @ vtbl[12]
    // Each CLSID binds its canonical IID with its primary offset; only the
    // primary offset with S_OK counts as success, so a Vista client probed
    // at 13 cannot fake success via SetEndpointVisibility.
    const IID_IPOLICYCONFIG: GUID = GUID::from_u128(0xf8679f50_850a_41cf_9c72_430f290290c8);
    const IID_IPOLICYCONFIG_VISTA: GUID = GUID::from_u128(0x568b9108_44bf_40b4_9006_86afe5b5a620);
    const CANDIDATES: &[(GUID, GUID, usize)] = &[
        (
            GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9),
            IID_IPOLICYCONFIG,
            13,
        ),
        (
            GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2ea9),
            IID_IPOLICYCONFIG,
            13,
        ),
        (
            GUID::from_u128(0x294935ce_f637_4e7c_a41b_ab255460b862),
            IID_IPOLICYCONFIG_VISTA,
            12,
        ),
        (
            GUID::from_u128(0x294935ce_f588_4bd5_9f8c_bab13166b487),
            IID_IPOLICYCONFIG_VISTA,
            12,
        ),
    ];
    type QiFn = unsafe extern "system" fn(
        *mut std::ffi::c_void,
        *const GUID,
        *mut *mut std::ffi::c_void,
    ) -> HRESULT;
    type ReleaseFn = unsafe extern "system" fn(*mut std::ffi::c_void) -> u32;
    let wide: Vec<u16> = crate::platform::utf16::wide_z(device_id);
    // Two slots by depth: the error the dialog finally shows must be the
    // deepest failure any candidate reached (a SetDefaultEndpoint refusal on
    // the canonical CLSID names the real cause), never a later candidate's
    // shallower "class not registered".
    let mut set_err: Option<windows::core::Error> = None;
    let mut probe_err: Option<windows::core::Error> = None;
    for &(clsid, iid, primary_off) in CANDIDATES {
        // SAFETY: CoCreateInstance with valid CLSID, no aggregation, CLSCTX_ALL.
        let instance: windows::core::Result<IUnknown> =
            unsafe { CoCreateInstance(&clsid, None, CLSCTX_ALL) };
        let Ok(unk) = instance else {
            if let Err(e) = instance {
                probe_err.get_or_insert(e);
            }
            continue;
        };
        // 1) Prefer QI to the canonical IID, then call the primary offset on that interface.
        let raw_unk = unk.as_raw();
        debug_assert!(!raw_unk.is_null(), "CoCreateInstance returned null object");
        // SAFETY: deref of a COM object pointer is sound when non-null; the
        // vtable pointer itself is checked below before any slot read.
        let vtbl_unk = unsafe { *(raw_unk as *mut *mut *mut std::ffi::c_void) };
        if vtbl_unk.is_null() {
            continue;
        }
        // SAFETY: `vtbl_unk` was just checked non-null, and every slot read
        // below is null-checked before the call, exactly like the primary
        // offset always was: a degenerate object (a future Windows build, a
        // hijacked per-user CLSID registration) must surface as a probe
        // failure, never as a jump to address zero.
        let qi_slot = unsafe { *vtbl_unk };
        if qi_slot.is_null() {
            probe_err.get_or_insert(windows::core::Error::from(HRESULT(0x8000_4002_u32 as i32)));
            continue;
        }
        // SAFETY: slot 0 of any COM vtable is IUnknown::QueryInterface.
        let qi: QiFn = unsafe { std::mem::transmute(qi_slot) };
        let mut iface: *mut std::ffi::c_void = std::ptr::null_mut();
        // SAFETY: `qi` is the object's own QueryInterface; `iid` borrows a
        // live GUID and `iface` is a valid out-pointer.
        let hr_qi = unsafe { qi(raw_unk, std::ptr::from_ref(&iid), &mut iface) };
        if hr_qi.is_err() {
            probe_err.get_or_insert(windows::core::Error::from(hr_qi));
            continue;
        }
        if iface.is_null() {
            continue;
        }
        // SAFETY: `iface` came from a successful QI; its vtable read is
        // null-checked before any slot is touched.
        let vtbl_iface = unsafe { *(iface as *mut *mut *mut std::ffi::c_void) };
        if vtbl_iface.is_null() {
            // The QI reference necessarily leaks here: with no vtable there is
            // no Release slot to call. Accepted for a degenerate COM object —
            // the alternative is guessing a function pointer.
            continue;
        }
        // SAFETY: primary offset holds SetDefaultEndpoint for the
        // candidate IID by the header contract above; a mismatch
        // fails the HRESULT check and is never treated as success.
        let slot = unsafe { *vtbl_iface.add(primary_off) };
        let hr = if slot.is_null() {
            // Calling a null slot would be a jump to address zero,
            // so a candidate that has none is reported exactly like
            // a refused QI.
            HRESULT(0x8000_4002_u32 as i32)
        } else {
            // SAFETY: `slot` is the non-null primary-offset method
            // for this IID by the header contract above.
            let func: SetDefaultEndpointFn = unsafe { std::mem::transmute(slot) };
            // SAFETY: `iface` is live until the Release below and
            // `wide` outlives the call.
            unsafe { func(iface, PCWSTR(wide.as_ptr()), role) }
        };
        // SAFETY: slot 2 of any COM vtable is IUnknown::Release; the
        // pointer comes from the live interface `iface`.
        let rel_slot = unsafe { *vtbl_iface.add(2) };
        if !rel_slot.is_null() {
            // SAFETY: slot 2 is IUnknown::Release and was just checked non-null.
            let rel: ReleaseFn = unsafe { std::mem::transmute(rel_slot) };
            // SAFETY: `rel` is that Release, called once on the interface
            // it belongs to; this balances exactly the QI above.
            unsafe { rel(iface) };
        }
        if hr.is_ok() {
            return Ok(());
        }
        set_err.get_or_insert(windows::core::Error::from(hr));
        // On Vista, a failed primary offset stops probing this CLSID:
        // trying the other offset could fake S_OK; move to the next CLSID.
        // No fallback through the bare `IUnknown`: the slot only *is*
        // `SetDefaultEndpoint` for the interface the QI asked for, and calling
        // it without that interface means guessing a signature the object never
        // declared. The Vista layout keeps a signature-compatible
        // `SetEndpointVisibility` in the same slot, so such a call can answer
        // S_OK while switching nothing, and a class implementing neither layout
        // would be called with arguments it does not take. A refused QI is
        // reported instead, and the next candidate is tried.
    }
    Err(set_err
        .or(probe_err)
        .unwrap_or(windows::core::Error::from_hresult(windows::core::HRESULT(
            0x8004_0154_u32 as i32,
        ))))
}
