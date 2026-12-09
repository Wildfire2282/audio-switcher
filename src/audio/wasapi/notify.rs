//! COM notifications: endpoint volume/mute callbacks and device changes.
//!
//! The callback objects are hand-rolled COM (a manual vtable plus a refcount)
//! because the notification interfaces must stay alive for the process
//! lifetime. They only touch atomics, so any delivery thread is safe.
//!
//! Threading: `spawn_volume_notify_worker` runs its own MTA thread; the
//! callbacks arrive on audio-service threads. Everything the message loop
//! reads goes through [`take_device_changed`] / [`take_volume_changed`], which
//! swap the flag back to false so a burst collapses into one wake.
//!
//! Every endpoint write carries [`SELF_EVENT_CONTEXT`]. The callback ignores
//! only that origin, so external changes are never lost beside our own writes.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering as AtomicOrdering};
use std::time::Duration;

use super::WasapiBackend;
use crate::audio::AudioError;
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{
    IMMDeviceEnumerator, IMMNotificationClient, MMDeviceEnumerator, eMultimedia, eRender,
};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};

#[cfg(windows)]
static DEVICE_CHANGED: AtomicBool = AtomicBool::new(false);

/// Event origin stamped on every endpoint-volume write made by this process.
///
/// A `static` (not a `const`) so the API's `*const GUID` parameter can point at
/// one stable address.
pub(super) static SELF_EVENT_CONTEXT: windows::core::GUID =
    windows::core::GUID::from_u128(0x49d7f48d_e97d_46eb_b12d_565682a66a47);

/// Returns and clears the device-change flag set by `IMMNotificationClient`.
#[cfg(windows)]
pub(super) fn take_device_changed() -> bool {
    DEVICE_CHANGED.swap(false, AtomicOrdering::AcqRel)
}

/// Whether a device change is still waiting for the message loop to consume.
///
/// Peek, not take: enumeration can run before the loop's device pump does (a
/// hotkey or menu action enumerates first), and consuming the flag there would
/// leave the loop never latching the change — the menu then stays stale until
/// an unrelated notification happens to arrive.
#[cfg(windows)]
pub(super) fn device_changed_pending() -> bool {
    DEVICE_CHANGED.load(AtomicOrdering::Acquire)
}

/// Set when endpoint volume/mute changed externally (media keys, other apps,
/// system mixer). Our own event context is ignored by the callback.
#[cfg(windows)]
static VOLUME_CHANGED: AtomicBool = AtomicBool::new(false);

#[cfg(windows)]
/// Returns and clears the external volume-change flag.
pub(super) fn take_volume_changed() -> bool {
    VOLUME_CHANGED.swap(false, AtomicOrdering::AcqRel)
}

/// Manual COM callback objects (hand-written vtables on `windows::` paths
/// only, no extra codegen dependency; everything here resolves through the
/// `windows` re-exports).
///
/// Both objects share one layout: a `#[repr(C)]` header (vtable pointer
/// first, then the refcount) followed by no payload — the callbacks only
/// flip atomics. Each class publishes its own static vtable; the three
/// `IUnknown` slots funnel into the shared `com_addref`/`com_release`
/// helpers plus a per-class `QueryInterface`.
// Hungarian `lpVtbl` matches the COM ABI naming used by the vtable structs.
#[cfg(windows)]
#[repr(C)]
#[allow(non_snake_case)]
struct ComHeader {
    lpVtbl: *const std::ffi::c_void,
    refs: AtomicU32,
}

/// Bump the object refcount; returns the new count.
///
/// # Safety
///
/// `header` must be a live leaked callback object (or null-checked by the
/// caller): the refcount field is dereferenced unconditionally.
#[cfg(windows)]
unsafe fn com_addref(header: *mut ComHeader) -> u32 {
    // SAFETY: the caller upholds the Safety contract above.
    unsafe {
        (*header)
            .refs
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            .wrapping_add(1)
    }
}

/// Drop a reference; frees the box at zero. Returns the remaining count.
///
/// # Safety
///
/// `header` must be a live leaked callback object whose refcount is at
/// least 1 and which this call owns one reference to.
#[cfg(windows)]
unsafe fn com_release(header: *mut ComHeader) -> u32 {
    // SAFETY: the caller upholds the Safety contract above.
    unsafe {
        let previous = (*header)
            .refs
            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
        // Wrapping, not `- 1`: a double-release bug must not panic across
        // the extern boundary (this crate builds with overflow checks on),
        // and only an exact 1 → 0 transition may free the box.
        let remaining = previous.wrapping_sub(1);
        if previous == 1 {
            drop(Box::from_raw(header));
        }
        remaining
    }
}

/// Notified by the audio engine whenever the endpoint volume or mute state
/// changes (`IAudioEndpointVolumeCallback`). Only touches atomics so it is
/// safe to invoke from any COM thread.
#[cfg(windows)]
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolumeCallback_Vtbl;
#[cfg(windows)]
static VOLUME_CALLBACK_VTBL: IAudioEndpointVolumeCallback_Vtbl =
    IAudioEndpointVolumeCallback_Vtbl {
        base__: windows::core::IUnknown_Vtbl {
            QueryInterface: volume_query_interface,
            AddRef: volume_add_ref,
            Release: volume_release,
        },
        OnNotify: volume_on_notify,
    };

#[cfg(windows)]
unsafe extern "system" fn volume_query_interface(
    this: *mut std::ffi::c_void,
    iid: *const windows::core::GUID,
    interface: *mut *mut std::ffi::c_void,
) -> windows::core::HRESULT {
    use windows::Win32::Foundation::{E_NOINTERFACE, S_OK};
    use windows::core::{IUnknown, Interface};
    // SAFETY: COM contract — `iid`/`interface` valid; `this` is a live object.
    unsafe {
        if iid.is_null() || interface.is_null() {
            return E_NOINTERFACE;
        }
        let iid = &*iid;
        if iid == &IUnknown::IID
            || iid
                == &<windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolumeCallback as Interface>::IID
        {
            *interface = this;
            com_addref(this as *mut ComHeader);
            S_OK
        } else {
            *interface = std::ptr::null_mut();
            E_NOINTERFACE
        }
    }
}

#[cfg(windows)]
unsafe extern "system" fn volume_add_ref(this: *mut std::ffi::c_void) -> u32 {
    // SAFETY: the COM runtime only calls AddRef on a live object.
    unsafe { com_addref(this as *mut ComHeader) }
}

#[cfg(windows)]
unsafe extern "system" fn volume_release(this: *mut std::ffi::c_void) -> u32 {
    // SAFETY: the COM runtime only calls Release on a live object, once per
    // reference it holds.
    unsafe { com_release(this as *mut ComHeader) }
}

#[cfg(windows)]
unsafe extern "system" fn volume_on_notify(
    _this: *mut std::ffi::c_void,
    notify: *mut windows::Win32::Media::Audio::AUDIO_VOLUME_NOTIFICATION_DATA,
) -> windows::core::HRESULT {
    use windows::Win32::Foundation::S_OK;
    // SAFETY: WASAPI owns a live notification payload for the duration of
    // OnNotify; only its fixed-size event context is read, never the channel tail.
    let Some(data) = (unsafe { notify.as_ref() }) else {
        return windows::Win32::Foundation::E_POINTER;
    };
    if data.guidEventContext == SELF_EVENT_CONTEXT {
        return S_OK;
    }
    VOLUME_CHANGED.store(true, AtomicOrdering::Release);
    crate::platform::pump::wake();
    S_OK
}

#[cfg(windows)]
fn create_volume_callback() -> windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolumeCallback
{
    use windows::core::Interface;
    let header = Box::new(ComHeader {
        lpVtbl: std::ptr::from_ref(&VOLUME_CALLBACK_VTBL) as *const std::ffi::c_void,
        refs: AtomicU32::new(1),
    });
    // SAFETY: leaked with refcount 1; header layout matches the COM object
    // contract (vtable pointer first), ownership moves to the interface.
    unsafe {
        windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolumeCallback::from_raw(
            Box::into_raw(header) as *mut std::ffi::c_void,
        )
    }
}

/// The volume callback object only touches atomics, so it may be invoked
/// from any thread. The handle is owned by the MTA worker for process lifetime.
#[cfg(windows)]
struct VolumeCallbackHolder(
    #[allow(dead_code)] windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolumeCallback,
);
#[cfg(windows)]
// SAFETY: see struct doc.
unsafe impl Send for VolumeCallbackHolder {}
#[cfg(windows)]
// SAFETY: see struct doc.
unsafe impl Sync for VolumeCallbackHolder {}
#[cfg(windows)]
static VOLUME_CALLBACK: std::sync::OnceLock<VolumeCallbackHolder> = std::sync::OnceLock::new();
/// Endpoint id whose volume interface currently has the callback registered.
/// `None` means (re-)registration is pending. Informational (tests/diag);
/// the worker keeps its own live-instance state.
#[cfg(windows)]
pub(super) static VOLUME_NOTIFY_ID: Mutex<Option<String>> = Mutex::new(None);
/// Set by `OnDefaultDeviceChanged` — the worker drops its live endpoint
/// instance (killing the registration bound to it) and re-registers on the
/// new default endpoint.
#[cfg(windows)]
static VOLUME_REREGISTER: AtomicBool = AtomicBool::new(false);

/// Wakes the re-registration worker instead of it polling once a second.
///
/// The signal is raised while holding this mutex, and the worker's wait
/// re-reads [`VOLUME_REREGISTER`] under the same mutex: a signal sent outside
/// the lock can land between the worker's flag check and its wait, which would
/// leave the stale registration in place until the wait timed out.
#[cfg(windows)]
static REREG_CV: std::sync::LazyLock<(Mutex<()>, std::sync::Condvar)> =
    std::sync::LazyLock::new(|| (Mutex::new(()), std::sync::Condvar::new()));

/// Signal the worker to drop its live endpoint instance and re-register the
/// volume callback on the current default endpoint.
///
/// The registration dies with the endpoint instance that owns it, and that
/// instance's proxy dies with the `audiosrv` instance behind it — after a
/// service restart (sleep/resume, a crash, a driver update) the callback
/// simply stops arriving, with no error anywhere. This signal is the recovery:
/// `WasapiBackend::clear_cache`, the menu's "Refresh", raises it too.
///
/// Raised under the mutex for the reason in [`REREG_CV`]'s doc.
#[cfg(windows)]
pub(super) fn request_volume_reregister() {
    let _guard = REREG_CV
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    VOLUME_REREGISTER.store(true, AtomicOrdering::Release);
    REREG_CV.1.notify_one();
}

/// Activate the default render endpoint and register the volume callback on it.
///
/// Returns the live `(endpoint id, interface)` pair: keeping the interface alive
/// is what keeps the registration alive. `Err` carries the failing step, so the
/// worker can log why external changes would go dark.
///
/// # Safety
///
/// Must run on a thread with COM initialized (the MTA worker).
#[cfg(windows)]
unsafe fn activate_volume_callback() -> Result<(String, IAudioEndpointVolume), AudioError> {
    // SAFETY: the caller guarantees an initialized apartment on this thread.
    unsafe {
        let enumerator =
            CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let dev = enumerator.GetDefaultAudioEndpoint(eRender, eMultimedia)?;
        let id = WasapiBackend::device_id(&dev)?;
        let vol = dev.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None)?;
        let callback = if let Some(holder) = VOLUME_CALLBACK.get() {
            holder.0.clone()
        } else {
            let cb = create_volume_callback();
            let _ = VOLUME_CALLBACK.set(VolumeCallbackHolder(cb.clone()));
            cb
        };
        vol.RegisterControlChangeNotify(&callback)?;
        Ok((id, vol))
    }
}

/// Spawn the process-lifetime MTA worker that owns the volume-callback
/// registration.
///
/// Two Win32 constraints shape this design (both verified empirically):
///
/// 1. Callback delivery is bound to the owning `IAudioEndpointVolume`
///    instance's lifetime: once the activated endpoint-volume interface is
///    released, its registration dies silently. The worker therefore keeps
///    the interface alive in `current` for as long as the registration
///    should stand.
/// 2. The engine invokes callbacks from its own threads; registering on a
///    dedicated multithreaded-apartment thread lets those calls land
///    directly without cross-apartment marshaling, and the callback body
///    only touches atomics so any delivery thread is safe.
///
/// On default-device change (signaled via [`VOLUME_REREGISTER`]) the worker
/// releases the old instance and registers on the new default endpoint.
#[cfg(windows)]
pub(super) fn spawn_volume_notify_worker() {
    static STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    // Claim the spawn before attempting it: a check-then-act here let two
    // concurrent constructors each spawn a process-lifetime worker (and race
    // the `OnceLock` callback registration), because `STARTED` was only
    // latched after the spawn returned.
    if STARTED
        .compare_exchange(false, true, AtomicOrdering::AcqRel, AtomicOrdering::Acquire)
        .is_err()
    {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("volume-notify".into())
        .spawn(|| {
            use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
            // SAFETY: CoInitializeEx MTA on a dedicated worker thread; the
            // thread lives for the process lifetime, so CoUninitialize is never
            // needed.
            let com_init = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            if com_init.is_err() {
                // A failure here makes every later CoCreateInstance return
                // CO_E_NOTINITIALIZED and retry silently; this is the only
                // trace of why external changes would go dark.
                tracing::warn!("volume-notify: CoInitializeEx failed: {com_init:?}");
            }
            // Live registration: keeping the endpoint-volume interface alive is
            // what keeps the callback registration alive.
            let mut current: Option<(String, IAudioEndpointVolume)> = None;
            // One warning per failing streak: the retry below is once a second,
            // and without it a machine whose endpoint never registers would
            // silently drop every external volume change.
            let mut failure_reported = false;
            loop {
                // Register when nothing is live, or when the default endpoint
                // changed. The request is consumed unconditionally: it is the
                // only signal while a registration is live, and while one is
                // missing the pass retries anyway — but a flag left set would
                // make the wait below return at once and turn that retry into a
                // spin.
                let requested = VOLUME_REREGISTER.swap(false, AtomicOrdering::AcqRel);
                let live = if current.is_none() || requested {
                    // Drop the old instance first — its registration dies with it,
                    // and the new registration must not be made while it is live.
                    drop(current.take());
                    *VOLUME_NOTIFY_ID
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                    // SAFETY: this thread initialized COM above.
                    current = match unsafe { activate_volume_callback() } {
                        Ok(pair) => {
                            failure_reported = false;
                            Some(pair)
                        }
                        Err(e) => {
                            if !failure_reported {
                                failure_reported = true;
                                tracing::warn!("volume-notify registration failed; retrying: {e}");
                            }
                            None
                        }
                    };
                    if let Some((id, _)) = &current {
                        *VOLUME_NOTIFY_ID
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(id.clone());
                    }
                    current.is_some()
                } else {
                    true
                };
                // A failing registration retried once a second (the pace this loop
                // always had); a live one waits for the next request, with a minute
                // cap so a lost signal still self-heals.
                let wait = if live {
                    Duration::from_secs(60)
                } else {
                    Duration::from_secs(1)
                };
                let (lock, cv) = &*REREG_CV;
                let guard = lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let (guard, timed_out) = cv
                    .wait_timeout_while(guard, wait, |()| {
                        !VOLUME_REREGISTER.load(AtomicOrdering::Acquire)
                    })
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                drop(guard);
                // The wait loop never observes a lost signal (the flag is
                // re-read under the mutex), so the timeout is a liveness check
                // instead: after an AudioSrv restart the interface object still
                // exists but every call through its proxy fails. Probe it once
                // a minute and re-register when the endpoint generation is gone.
                if timed_out.timed_out()
                    && live
                    && let Some((_, volume)) = current.as_ref()
                {
                    // SAFETY: this thread initialized COM; `volume` is the
                    // live interface this loop owns.
                    if unsafe { volume.GetMasterVolumeLevelScalar() }.is_err() {
                        VOLUME_REREGISTER.store(true, AtomicOrdering::Release);
                    }
                }
            }
        });
    // The claim above already latched `STARTED`; a failed spawn clears it so
    // the next ask retries (`WasapiBackend` construction and the menu's
    // Refresh both ask again), or external volume changes go dark for the
    // process lifetime.
    match spawned {
        Ok(_thread) => {}
        Err(e) => {
            STARTED.store(false, AtomicOrdering::Release);
            tracing::warn!("volume-notify worker spawn failed: {e}");
        }
    }
}

/// Endpoint-notification client (`IMMNotificationClient`) as a manual COM
/// object: same `ComHeader` layout as the volume callback, its own static
/// vtable. Only flips atomics, so any COM thread may invoke it.
#[cfg(windows)]
use windows::Win32::Media::Audio::IMMNotificationClient_Vtbl;
#[cfg(windows)]
static DEVICE_NOTIFIER_VTBL: IMMNotificationClient_Vtbl = IMMNotificationClient_Vtbl {
    base__: windows::core::IUnknown_Vtbl {
        QueryInterface: device_query_interface,
        AddRef: device_add_ref,
        Release: device_release,
    },
    OnDeviceStateChanged: device_on_state_changed,
    OnDeviceAdded: device_on_added,
    OnDeviceRemoved: device_on_removed,
    OnDefaultDeviceChanged: device_on_default_changed,
    OnPropertyValueChanged: device_on_property_changed,
};

#[cfg(windows)]
unsafe extern "system" fn device_query_interface(
    this: *mut std::ffi::c_void,
    iid: *const windows::core::GUID,
    interface: *mut *mut std::ffi::c_void,
) -> windows::core::HRESULT {
    use windows::Win32::Foundation::{E_NOINTERFACE, S_OK};
    use windows::core::{IUnknown, Interface};
    // SAFETY: COM contract — `iid`/`interface` valid; `this` is a live object.
    unsafe {
        if iid.is_null() || interface.is_null() {
            return E_NOINTERFACE;
        }
        let iid = &*iid;
        if iid == &IUnknown::IID
            || iid == &<windows::Win32::Media::Audio::IMMNotificationClient as Interface>::IID
        {
            *interface = this;
            com_addref(this as *mut ComHeader);
            S_OK
        } else {
            *interface = std::ptr::null_mut();
            E_NOINTERFACE
        }
    }
}

#[cfg(windows)]
unsafe extern "system" fn device_add_ref(this: *mut std::ffi::c_void) -> u32 {
    // SAFETY: the COM runtime only calls AddRef on a live object.
    unsafe { com_addref(this as *mut ComHeader) }
}

#[cfg(windows)]
unsafe extern "system" fn device_release(this: *mut std::ffi::c_void) -> u32 {
    // SAFETY: the COM runtime only calls Release on a live object, once per
    // reference it holds.
    unsafe { com_release(this as *mut ComHeader) }
}

#[cfg(windows)]
unsafe extern "system" fn device_on_state_changed(
    _this: *mut std::ffi::c_void,
    _device_id: windows::core::PCWSTR,
    _state: windows::Win32::Media::Audio::DEVICE_STATE,
) -> windows::core::HRESULT {
    use windows::Win32::Foundation::S_OK;
    DEVICE_CHANGED.store(true, AtomicOrdering::Release);
    crate::platform::pump::wake();
    S_OK
}

#[cfg(windows)]
unsafe extern "system" fn device_on_added(
    _this: *mut std::ffi::c_void,
    _device_id: windows::core::PCWSTR,
) -> windows::core::HRESULT {
    use windows::Win32::Foundation::S_OK;
    DEVICE_CHANGED.store(true, AtomicOrdering::Release);
    crate::platform::pump::wake();
    S_OK
}

#[cfg(windows)]
unsafe extern "system" fn device_on_removed(
    _this: *mut std::ffi::c_void,
    _device_id: windows::core::PCWSTR,
) -> windows::core::HRESULT {
    use windows::Win32::Foundation::S_OK;
    DEVICE_CHANGED.store(true, AtomicOrdering::Release);
    crate::platform::pump::wake();
    S_OK
}

#[cfg(windows)]
unsafe extern "system" fn device_on_default_changed(
    _this: *mut std::ffi::c_void,
    flow: windows::Win32::Media::Audio::EDataFlow,
    role: windows::Win32::Media::Audio::ERole,
    _device_id: windows::core::PCWSTR,
) -> windows::core::HRESULT {
    use windows::Win32::Foundation::S_OK;
    // Re-register only the endpoint the callback tracks: the volume callback
    // lives on the multimedia render endpoint, and a capture or console-role
    // switch must not tear that registration down. Never block the COM
    // callback thread on the id lock below: the id is informational only, so a
    // contended lock is simply skipped — the worker clears/sets it itself.
    if tracks_volume_callback(flow, role) {
        request_volume_reregister();
        if let Ok(mut id) = VOLUME_NOTIFY_ID.try_lock() {
            *id = None;
        }
    }
    DEVICE_CHANGED.store(true, AtomicOrdering::Release);
    crate::platform::pump::wake();
    S_OK
}

/// Whether a default-device notification changes the endpoint the volume
/// callback is registered on.
#[cfg(windows)]
pub(super) fn tracks_volume_callback(
    flow: windows::Win32::Media::Audio::EDataFlow,
    role: windows::Win32::Media::Audio::ERole,
) -> bool {
    flow == eRender && role == eMultimedia
}

#[cfg(windows)]
unsafe extern "system" fn device_on_property_changed(
    _this: *mut std::ffi::c_void,
    _device_id: windows::core::PCWSTR,
    key: windows::Win32::Foundation::PROPERTYKEY,
) -> windows::core::HRESULT {
    use windows::Win32::Foundation::S_OK;
    // Only a display-name change affects the UI; any other property
    // (icon, form factor, …) must not trigger a menu rebuild.
    if key != PKEY_Device_FriendlyName {
        return S_OK;
    }
    DEVICE_CHANGED.store(true, AtomicOrdering::Release);
    crate::platform::pump::wake();
    S_OK
}

#[cfg(windows)]
fn create_device_notifier() -> windows::Win32::Media::Audio::IMMNotificationClient {
    use windows::core::Interface;
    let header = Box::new(ComHeader {
        lpVtbl: std::ptr::from_ref(&DEVICE_NOTIFIER_VTBL) as *const std::ffi::c_void,
        refs: AtomicU32::new(1),
    });
    // SAFETY: leaked with refcount 1; header layout matches the COM object
    // contract (vtable pointer first), ownership moves to the interface.
    unsafe {
        windows::Win32::Media::Audio::IMMNotificationClient::from_raw(
            Box::into_raw(header) as *mut std::ffi::c_void
        )
    }
}

#[cfg(windows)]
/// The objects a device-change registration needs for the process lifetime: the
/// enumerator the callback was registered through, and the client it arrives at.
///
/// The enumerator is held rather than dropped after registering: the contract is
/// that the client calls `UnregisterEndpointNotificationCallback` before
/// releasing it, and a registration whose enumerator is gone is not something
/// the shell promises to keep delivering — a lost registration means the menu
/// stops noticing device changes.
///
/// The manual client object is stateless and only touches `DEVICE_CHANGED`
/// atomics, so it is effectively `Send` even though COM STA objects are
/// normally thread-affine. Creation and registration happen on the main STA
/// thread, and `OnceLock` only extends lifetime — no cross-thread COM call is
/// made through the holder. `Sync` is deliberately not implemented: the
/// holder is only ever reached through its `Mutex`, which needs `Send` alone.
struct NotifierHolder {
    #[allow(dead_code)]
    enumerator: IMMDeviceEnumerator,
    #[allow(dead_code)]
    notifier: IMMNotificationClient,
}
#[cfg(windows)]
// SAFETY: the manual object only flips atomics; its methods are stateless
// and thread-safe. Register is called once on the main STA thread; holding
// the client for lifetime is sound.
unsafe impl Send for NotifierHolder {}
#[cfg(windows)]
static NOTIFIER_HOLDER: Mutex<Option<NotifierHolder>> = Mutex::new(None);

/// Register (or re-register) the endpoint-notification client.
///
/// Re-registration is the recovery path for a restarted `audiosrv`: the
/// enumerator proxy the registration lives on dies with that service, and the
/// registration then never fires again. The replacement is built and
/// registered before the old one is unregistered, so a failed attempt leaves
/// the previous registration in place. Must run on the STA thread that pumps
/// messages (`App` calls this from construction and from the menu's Refresh).
#[cfg(windows)]
pub(super) fn register_notification_client() -> bool {
    // SAFETY: CoCreateInstance and RegisterEndpointNotificationCallback are
    // valid on an initialized STA thread.
    let holder = unsafe {
        let Ok(enumerator) =
            CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
        else {
            tracing::warn!("device notifier: CoCreateInstance failed; device changes unseen");
            return false;
        };
        let notifier: IMMNotificationClient = create_device_notifier();
        // A registration that never took is otherwise silent: the menu stops
        // noticing device changes with nothing left to read.
        if let Err(e) = enumerator.RegisterEndpointNotificationCallback(&notifier) {
            tracing::warn!("device notifier: registration failed: {e}");
            return false;
        }
        NotifierHolder {
            enumerator,
            notifier,
        }
    };
    let previous = NOTIFIER_HOLDER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .replace(holder);
    if let Some(old) = previous {
        // SAFETY: the old holder was created and registered on this thread and
        // is still live here; a dead proxy (restarted service) rejects the
        // call, which is fine because the object is dropped next.
        unsafe {
            let _ = old
                .enumerator
                .UnregisterEndpointNotificationCallback(&old.notifier);
        }
    }
    true
}

#[cfg(test)]
mod tests;
