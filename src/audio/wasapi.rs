//! Concrete WASAPI backend for the Windows audio stack.
//!
//! Split by seam: [`default_device`] owns the raw `IPolicyConfig` switch, [`notify`]
//! owns the COM callbacks and the self-write event context, and this file owns
//! the backend itself - device cache, snapshot, volume/mute IO - plus the
//! non-Windows stub.
//!
//! Threading: the backend is used from the message-loop thread only.

use super::{AudioBackend, AudioDevice, AudioError, AudioSnapshot};
use crate::config::{AppConfig, clamp_volume};
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
#[cfg(windows)]
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
#[cfg(windows)]
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
#[cfg(windows)]
use windows::Win32::Media::Audio::{
    DEVICE_STATE_ACTIVE, EDataFlow, IMMDevice, IMMDeviceCollection, IMMDeviceEnumerator,
    MMDeviceEnumerator, eCapture, eCommunications, eConsole, eMultimedia, eRender,
};
#[cfg(windows)]
use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
#[cfg(windows)]
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree, STGM_READ};
#[cfg(windows)]
use windows::Win32::System::Variant::VT_LPWSTR;
#[cfg(windows)]
mod default_device;
#[cfg(windows)]
mod notify;

#[cfg(windows)]
use default_device::set_default_endpoint_raw;
#[cfg(windows)]
use notify::{
    SELF_EVENT_CONTEXT, device_changed_pending, register_notification_client,
    request_volume_reregister, spawn_volume_notify_worker, take_device_changed,
    take_volume_changed,
};

/// The Windows WASAPI backend.
#[cfg(windows)]
#[derive(Debug)]
pub struct WasapiBackend {
    cached: Option<Vec<AudioDevice>>,
    cache_time: Option<Instant>,
    input_cached: Option<Vec<AudioDevice>>,
    input_cache_time: Option<Instant>,
    // Reuse the enumerator/endpoint across startup batch queries (fewer CoCreateInstance calls).
    cached_enumerator: Option<windows::Win32::Media::Audio::IMMDeviceEnumerator>,
    // The enumerator is an STA-com object: this backend must stay on the
    // thread that initialized COM (see the module doc). The marker makes
    // that a type-level fact (`!Send` + `!Sync`) instead of a convention a
    // refactor could silently violate by moving the backend to a worker.
    _marker: std::marker::PhantomData<*const ()>,
}

#[cfg(windows)]
impl WasapiBackend {
    /// Create a backend and register the endpoint notification client once.
    pub fn new() -> Self {
        let s = Self {
            cached: None,
            cache_time: None,
            input_cached: None,
            input_cache_time: None,
            cached_enumerator: None,
            _marker: std::marker::PhantomData,
        };
        // Register once per process; an attempt that failed is retried by the
        // next construction instead of latching "done" over a lost registration.
        // The compare-exchange claims the attempt so two concurrent
        // constructions cannot both register.
        static REGISTERED: AtomicBool = AtomicBool::new(false);
        let claimed = REGISTERED
            .compare_exchange(false, true, AtomicOrdering::AcqRel, AtomicOrdering::Acquire)
            .is_ok();
        if claimed && !register_notification_client() {
            REGISTERED.store(false, AtomicOrdering::Release);
        }
        spawn_volume_notify_worker();
        s
    }

    /// Invalidate every cached audio-service object: the device lists and the
    /// enumerator itself.
    ///
    /// The enumerator goes too because a stale one cannot be recovered from: the
    /// proxy belongs to the `audiosrv` instance that created it, so after that
    /// service restarts (sleep/resume, a crash, a driver update) every call
    /// through it fails until the process ends — a clear that kept it left the
    /// menu's "Refresh" unable to fix anything. The volume callback rides the
    /// same dying generation of interfaces, so the clear also asks the notify
    /// worker to re-register it (see [`request_volume_reregister`]).
    ///
    /// This is the manual recovery path. Enumeration drops only the lists
    /// ([`Self::invalidate_lists`]): re-activating endpoints there, per
    /// enumerate, churned the COM stack hard enough to race MMDevApi itself.
    pub fn clear_cache(&mut self) {
        self.invalidate_lists();
        self.cached_enumerator = None;
        // Both registrations ride proxies owned by the `audiosrv` instance that
        // created them, so a restarted service kills them even though the
        // interface objects still exist. Re-register both here; this is the
        // recovery the menu's Refresh offers. The worker spawn is a no-op once
        // it runs, and a spawn that failed at startup is otherwise permanent.
        let _ = register_notification_client();
        spawn_volume_notify_worker();
        request_volume_reregister();
    }

    /// Drop the device lists only. Device arrival/removal does not kill the
    /// enumerator, and the volume callback follows the default endpoint
    /// through the notification the change itself raises.
    fn invalidate_lists(&mut self) {
        self.cached = None;
        self.cache_time = None;
        self.input_cached = None;
        self.input_cache_time = None;
    }

    /// Get or create the cached IMMDeviceEnumerator (fewer CoCreateInstance calls).
    fn enumerator_mut(
        &mut self,
    ) -> windows::core::Result<windows::Win32::Media::Audio::IMMDeviceEnumerator> {
        if let Some(e) = &self.cached_enumerator {
            return Ok(e.clone());
        }
        let e = Self::get_enumerator()?;
        self.cached_enumerator = Some(e.clone());
        Ok(e)
    }

    /// Batch-fetch startup state (devices + default + volume + mute) sharing one
    /// enumerator/endpoint, with the limit applied inline so callers skip a
    /// second `get_volume_and_mute`.
    pub fn fetch_snapshot_clamped(&mut self, cfg: &AppConfig) -> AudioSnapshot {
        let mut snap = AudioSnapshot::default();
        // Prefer the cached enumerator.
        let Ok(enumerator) = self.enumerator_mut() else {
            // A failed enumerator is not "no devices": keep the last known
            // lists so a transient AudioSrv failure does not empty the menu.
            if let Some(devices) = &self.cached {
                snap.devices.clone_from(devices);
            }
            if let Some(devices) = &self.input_cached {
                snap.input_devices.clone_from(devices);
            }
            return snap;
        };
        // Devices (3000ms cache; notifications already cleared it, so hits last longer).
        match self.enumerate_devices_inner(&enumerator, eRender) {
            Ok(devs) => snap.devices = devs,
            Err(e) => {
                tracing::warn!("device enumeration failed ({e}); keeping the cached list");
                if let Some(devices) = &self.cached {
                    snap.devices.clone_from(devices);
                }
            }
        }
        // Default + volume/mute share one endpoint.
        // SAFETY: the `windows` crate marks COM methods unsafe. Every call here
        // runs on an interface this scope owns and keeps alive (`enumerator` is
        // borrowed for the block; `dev` and `vol` are owned by it), and the
        // event-context pointer stays valid for the call.
        unsafe {
            // Every arm logs at debug: this snapshot runs on refresh/startup,
            // not per notch, so a permanently unreadable default endpoint or
            // volume reading must be diagnosable from the log instead of
            // presenting as a silently missing device. Partial state still
            // applies (volume without mute, device without volume).
            match enumerator.GetDefaultAudioEndpoint(eRender, eMultimedia) {
                Ok(dev) => {
                    match Self::device_id(&dev) {
                        Ok(id) => {
                            let name = Self::device_friendly_name(&dev);
                            snap.default_device = Some(AudioDevice { id, name });
                        }
                        Err(e) => {
                            tracing::debug!("snapshot: default device id unreadable: {e}")
                        }
                    }
                    match dev.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None) {
                        Ok(vol) => {
                            match vol.GetMasterVolumeLevelScalar() {
                                Ok(scalar) => {
                                    // Contractually 0.0..=1.0; clamp so a lying driver cannot
                                    // break the 0..=100 invariant (NaN folds to 0 via the
                                    // saturating float-to-int cast).
                                    snap.volume =
                                        Some((scalar.clamp(0.0, 1.0) * 100.0).round() as u32);
                                }
                                Err(e) => {
                                    tracing::debug!("snapshot: master volume level unreadable: {e}")
                                }
                            }
                            match vol.GetMute() {
                                Ok(m) => snap.mute = Some(m.as_bool()),
                                Err(e) => {
                                    tracing::debug!("snapshot: mute state unreadable: {e}")
                                }
                            }
                            // Clamp inline so callers skip a second get_volume_and_mute.
                            if cfg.volume_limit_enabled
                                && let Some(volume) = snap.volume
                            {
                                let clamped = clamp_volume(volume, cfg);
                                if clamped != volume {
                                    let v = clamped.min(100) as f32 / 100.0;
                                    match vol.SetMasterVolumeLevelScalar(
                                        v,
                                        &raw const SELF_EVENT_CONTEXT,
                                    ) {
                                        Ok(()) => snap.volume = Some(clamped),
                                        // The cap is policy the user set; failing
                                        // to enforce it must not be silent (the
                                        // trait-default snapshot warns likewise).
                                        Err(e) => tracing::warn!(
                                            "snapshot: volume cap {clamped}% could not be enforced ({e}); endpoint left at {volume}%"
                                        ),
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            tracing::debug!("snapshot: endpoint volume activation failed: {e}")
                        }
                    }
                }
                Err(e) => {
                    tracing::debug!("snapshot: default endpoint unreadable: {e}")
                }
            }
        }
        // capture devices share the cached enumerator; render-only volume/mute untouched.
        match self.enumerate_devices_inner(&enumerator, eCapture) {
            Ok(inputs) => snap.input_devices = inputs,
            Err(e) => {
                tracing::warn!("input enumeration failed ({e}); keeping the cached list");
                if let Some(devices) = &self.input_cached {
                    snap.input_devices.clone_from(devices);
                }
            }
        }
        snap.default_input_device =
            Self::default_device_with(self.cached_enumerator.as_ref(), eCapture);
        snap
    }

    /// Fetch volume+mute with one endpoint activation (one fewer CoCreateInstance+Activate).
    /// Reuses cached_enumerator instead of creating a new one.
    pub fn get_volume_and_mute(&self) -> Result<(u32, bool), AudioError> {
        Self::volume_and_mute_with(self.cached_enumerator.as_ref())
    }

    /// Shared single-Activate core: trait and inherent methods both route here
    /// instead of triplicating the `get_volume_and_mute` body.
    fn volume_and_mute_with(
        cached: Option<&windows::Win32::Media::Audio::IMMDeviceEnumerator>,
    ) -> Result<(u32, bool), AudioError> {
        // SAFETY: COM methods are unsafe in the `windows` crate; each one here
        // is called on an interface this scope owns (the `enumerator` clone,
        // then the endpoint it returns), so every vtable pointer is live.
        unsafe {
            let enumerator = if let Some(e) = cached {
                e.clone()
            } else {
                Self::get_enumerator().map_err(AudioError::from)?
            };
            let dev = enumerator
                .GetDefaultAudioEndpoint(eRender, eMultimedia)
                .map_err(AudioError::from)?;
            let vol: IAudioEndpointVolume =
                dev.Activate(CLSCTX_ALL, None).map_err(AudioError::from)?;
            let scalar = vol.GetMasterVolumeLevelScalar().map_err(AudioError::from)?;
            let m = vol.GetMute().map_err(AudioError::from)?;
            // Same driver-scalar clamp as the snapshot path (see above).
            Ok(((scalar.clamp(0.0, 1.0) * 100.0).round() as u32, m.as_bool()))
        }
    }

    fn enumerate_devices_inner(
        &mut self,
        enumerator: &windows::Win32::Media::Audio::IMMDeviceEnumerator,
        flow: EDataFlow,
    ) -> Result<Vec<AudioDevice>, AudioError> {
        // Peek, not take: the one-shot flag belongs to the message loop's
        // device pump (`take_notification`), and a swap here would swallow the
        // change before the loop ever latched it — the menu then stays stale.
        if device_changed_pending() {
            self.invalidate_lists();
        }
        let (cache, cache_time) = if flow == eCapture {
            (&self.input_cached, &self.input_cache_time)
        } else {
            (&self.cached, &self.cache_time)
        };
        if let Some(cached) = cache
            && let Some(t) = cache_time
            && t.elapsed() < Duration::from_millis(3000)
        {
            return Ok(cached.clone());
        }
        // SAFETY: COM methods are unsafe in the `windows` crate; `enumerator` is
        // borrowed live by the caller and `collection`/`dev` are owned here, so
        // no call outlives the interface it runs on.
        unsafe {
            let collection: IMMDeviceCollection = enumerator
                .EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE)
                .map_err(AudioError::from)?;
            let count = collection.GetCount().map_err(AudioError::from)?;
            // The count is COM-reported and sizes an allocation before any
            // item is trusted: cap the preallocation (a lying audio service
            // must not turn this into a giant allocation attempt) and let
            // `push` grow past it.
            let mut devices = Vec::with_capacity(count.min(64) as usize);
            let mut skipped = 0u32;
            for i in 0..count {
                match collection.Item(i) {
                    Ok(dev) => match Self::device_id(&dev) {
                        Ok(id) => {
                            let name = Self::device_friendly_name(&dev);
                            devices.push(AudioDevice { id, name });
                        }
                        Err(_) => skipped += 1,
                    },
                    Err(_) => skipped += 1,
                }
            }
            if skipped > 0 {
                tracing::debug!(
                    "device enumeration skipped {skipped} of {count} endpoints unreadable"
                );
            }
            // Always update cache, even if empty — UI must see removal vs stale list.
            if flow == eCapture {
                self.input_cached = Some(devices.clone());
                self.input_cache_time = Some(Instant::now());
            } else {
                self.cached = Some(devices.clone());
                self.cache_time = Some(Instant::now());
            }
            Ok(devices)
        }
    }

    fn get_enumerator() -> windows::core::Result<IMMDeviceEnumerator> {
        // SAFETY: a null outer object plus the `windows`-crate class id and IID
        // constants; on success the written pointer is an owned interface
        // returned in the `Result`, so no unowned reference is left behind.
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
    }

    /// Default endpoint for `flow` using the cached enumerator when available.
    fn default_device_with(
        cached: Option<&windows::Win32::Media::Audio::IMMDeviceEnumerator>,
        flow: EDataFlow,
    ) -> Option<AudioDevice> {
        // SAFETY: COM methods are unsafe in the `windows` crate; the enumerator
        // is either the caller's cached interface or one created here, and both
        // it and the endpoint it returns outlive every call in the block.
        unsafe {
            let enumerator = if let Some(e) = cached {
                e.clone()
            } else {
                Self::get_enumerator().ok()?
            };
            let dev = enumerator.GetDefaultAudioEndpoint(flow, eMultimedia).ok()?;
            let id = Self::device_id(&dev).ok()?;
            let name = Self::device_friendly_name(&dev);
            Some(AudioDevice { id, name })
        }
    }

    /// Shared validation + `IPolicyConfig` switch for both flows; roles are
    /// orthogonal to direction, so capture reuses the render role sequence.
    ///
    /// Every role the shell's own "Set Default" writes is attempted, and the
    /// switch counts as done when any of them took. An application picks the
    /// endpoint for the role *it* renders in — `eConsole` for most, `eMultimedia`
    /// for some media apps, `eCommunications` for calls — so requiring one
    /// particular role either reports a switch the user can hear as failed, or
    /// reports success while their apps keep playing on the old device.
    fn set_default_inner(&mut self, id: &str) -> Result<(), AudioError> {
        if id.is_empty() || id.contains('\0') {
            return Err(AudioError::Failed("invalid device id".into()));
        }
        let mut applied = 0u32;
        let mut first_error = None;
        for role in [eConsole.0, eMultimedia.0, eCommunications.0] {
            // SAFETY: `set_default_endpoint_raw` requires a NUL-free id, a valid
            // role and COM initialized on this thread; the check above rejects
            // the ids that would break its UTF-16 encoding, and every role here
            // comes from `ERole`.
            match unsafe { set_default_endpoint_raw(id, role) } {
                Ok(()) => applied += 1,
                Err(e) => {
                    // 0x80070490 = not found, 0x80070057 = invalid arg — don't retry, just warn.
                    tracing::warn!("set_default role {role} failed: {e}");
                    first_error.get_or_insert(e);
                }
            }
        }
        if applied == 0 {
            return Err(first_error.map_or_else(
                || AudioError::Failed("no role accepted the switch".into()),
                AudioError::from,
            ));
        }
        self.invalidate_lists();
        Ok(())
    }

    fn device_id(device: &IMMDevice) -> windows::core::Result<String> {
        // SAFETY: `GetId` hands back a string the shell allocated with
        // `CoTaskMemAlloc`; copying it and then freeing that exact pointer once
        // is the ownership transfer the API documents.
        unsafe {
            let pw = device.GetId()?;
            // A conversion failure propagates instead of becoming an empty
            // id that downstream code treats as a real device.
            let s = pw.to_string();
            CoTaskMemFree(Some(pw.0 as *const std::ffi::c_void));
            s.map_err(windows::core::Error::from)
        }
    }

    fn device_friendly_name(device: &IMMDevice) -> String {
        // SAFETY: the `PROPVARIANT` union arm is read only after `vt` selects
        // `VT_LPWSTR`, and the same value is cleared once with
        // `PropVariantClear` while it is still owned by this scope.
        unsafe {
            if let Ok(store) = device.OpenPropertyStore(STGM_READ)
                && let Ok(mut pv) = store.GetValue(&PKEY_Device_FriendlyName)
            {
                let vt = pv.Anonymous.Anonymous.vt;
                let s = if vt == VT_LPWSTR {
                    let pw = pv.Anonymous.Anonymous.Anonymous.pwszVal;
                    if pw.0.is_null() {
                        String::new()
                    } else {
                        pw.to_string().unwrap_or_default()
                    }
                } else {
                    String::new()
                };
                if let Err(e) = PropVariantClear(&raw mut pv) {
                    tracing::debug!("device friendly name value not cleared: {e}");
                }
                if !s.is_empty() {
                    return s.chars().take(80).collect();
                }
            }
            // Fall back to a shortened endpoint id.
            if let Ok(id) = Self::device_id(device) {
                let short = id.split('\\').next_back().unwrap_or(&id);
                let truncated: String = short.chars().take(40).collect();
                if !truncated.is_empty() {
                    return truncated;
                }
                return id.chars().take(40).collect();
            }
            "Unknown".to_string()
        }
    }
}

#[cfg(windows)]
impl AudioBackend for WasapiBackend {
    fn fetch_snapshot_clamped(&mut self, cfg: &AppConfig) -> AudioSnapshot {
        WasapiBackend::fetch_snapshot_clamped(self, cfg)
    }
    fn get_volume_and_mute(&self) -> Result<(u32, bool), AudioError> {
        Self::volume_and_mute_with(self.cached_enumerator.as_ref())
    }
    fn clear_cache(&mut self) {
        WasapiBackend::clear_cache(self);
    }
    fn poll_device_changed(&mut self) -> bool {
        if take_device_changed() {
            self.invalidate_lists();
            return true;
        }
        false
    }
    fn take_volume_changed(&mut self) -> bool {
        take_volume_changed()
    }
    fn enumerate_devices(&mut self) -> Result<Vec<AudioDevice>, AudioError> {
        let enumerator = self.enumerator_mut().map_err(AudioError::from)?;
        self.enumerate_devices_inner(&enumerator, eRender)
    }

    fn enumerate_input_devices(&mut self) -> Result<Vec<AudioDevice>, AudioError> {
        let enumerator = self.enumerator_mut().map_err(AudioError::from)?;
        self.enumerate_devices_inner(&enumerator, eCapture)
    }

    fn get_default_device(&self) -> Option<AudioDevice> {
        Self::default_device_with(self.cached_enumerator.as_ref(), eRender)
    }

    fn get_default_input_device(&self) -> Option<AudioDevice> {
        Self::default_device_with(self.cached_enumerator.as_ref(), eCapture)
    }

    fn set_default_device(&mut self, id: &str) -> Result<(), AudioError> {
        self.set_default_inner(id)
    }

    fn set_default_input_device(&mut self, id: &str) -> Result<(), AudioError> {
        self.set_default_inner(id)
    }

    fn set_volume(&mut self, volume: u32) -> Result<(), AudioError> {
        let v = volume.min(100) as f32 / 100.0;
        // SAFETY: COM methods are unsafe in the `windows` crate; `enumerator`,
        // `dev` and `vol` are all owned by this scope for the whole block, and
        // the event-context pointer stays valid for each call.
        unsafe {
            let enumerator = self.enumerator_mut().map_err(AudioError::from)?;
            let dev = enumerator
                .GetDefaultAudioEndpoint(eRender, eMultimedia)
                .map_err(AudioError::from)?;
            let vol: IAudioEndpointVolume =
                dev.Activate(CLSCTX_ALL, None).map_err(AudioError::from)?;
            match vol.SetMasterVolumeLevelScalar(v, &raw const SELF_EVENT_CONTEXT) {
                Ok(()) => Ok(()),
                Err(e) => {
                    // Only retry on the two transient transport HRESULTs seen
                    // at the endpoint boundary (read fault, aborted connection);
                    // every other failure is treated as permanent.
                    let hr = e.code().0 as u32;
                    if hr == 0x8007_001E || hr == 0x8007_04D4 {
                        // Report the retry's error, not the first one: the log
                        // must name the failure that actually stuck.
                        return vol
                            .SetMasterVolumeLevelScalar(v, &raw const SELF_EVENT_CONTEXT)
                            .map_err(AudioError::from);
                    }
                    Err(e.into())
                }
            }
        }
    }

    fn set_mute(&mut self, mute: bool) -> Result<(), AudioError> {
        // SAFETY: COM methods are unsafe in the `windows` crate; `enumerator`,
        // `dev` and `vol` are owned here, and the event-context pointer stays
        // valid for the call.
        unsafe {
            let enumerator = self.enumerator_mut().map_err(AudioError::from)?;
            let dev = enumerator
                .GetDefaultAudioEndpoint(eRender, eMultimedia)
                .map_err(AudioError::from)?;
            let vol: IAudioEndpointVolume =
                dev.Activate(CLSCTX_ALL, None).map_err(AudioError::from)?;
            vol.SetMute(mute, &raw const SELF_EVENT_CONTEXT)
                .map_err(AudioError::from)
        }
    }

    fn clamp_volume_if_needed(
        &mut self,
        cfg: &AppConfig,
    ) -> Result<Option<(u32, bool)>, AudioError> {
        if !cfg.volume_limit_enabled {
            return Ok(None);
        }
        let (vol, mute) = self.get_volume_and_mute()?;
        let clamped = clamp_volume(vol, cfg);
        if clamped != vol {
            self.set_volume(clamped)?;
        }
        Ok(Some((clamped, mute)))
    }
}

/// Real backend stub for non-Windows (compilation only).
#[cfg(not(windows))]
#[derive(Debug)]
pub struct WasapiBackend {
    cached: Option<Vec<AudioDevice>>,
    cache_time: Option<Instant>,
    // Shape parity with the Windows backend: `!Send` + `!Sync`, so the type
    // cannot silently acquire thread mobility if the stub ever grows COM state.
    _marker: std::marker::PhantomData<*const ()>,
}
#[cfg(not(windows))]
impl WasapiBackend {
    pub fn new() -> Self {
        Self {
            cached: None,
            cache_time: None,
            _marker: std::marker::PhantomData,
        }
    }
    pub fn clear_cache(&mut self) {
        self.cached = None;
        self.cache_time = None;
    }
}
#[cfg(not(windows))]
impl AudioBackend for WasapiBackend {
    fn enumerate_devices(&mut self) -> Result<Vec<AudioDevice>, AudioError> {
        Ok(vec![])
    }
    fn get_default_device(&self) -> Option<AudioDevice> {
        None
    }
    fn set_default_device(&mut self, _id: &str) -> Result<(), AudioError> {
        Ok(())
    }
    fn enumerate_input_devices(&mut self) -> Result<Vec<AudioDevice>, AudioError> {
        Ok(vec![])
    }
    fn get_default_input_device(&self) -> Option<AudioDevice> {
        None
    }
    fn set_default_input_device(&mut self, _id: &str) -> Result<(), AudioError> {
        Ok(())
    }
    fn set_volume(&mut self, _volume: u32) -> Result<(), AudioError> {
        Ok(())
    }
    // `Err`, not a fabricated pair: a made-up reading would mark the mirror
    // known on a platform with no endpoint to read.
    fn get_volume_and_mute(&self) -> Result<(u32, bool), AudioError> {
        Err(AudioError::Failed("WASAPI is Windows-only".into()))
    }
    fn set_mute(&mut self, _mute: bool) -> Result<(), AudioError> {
        Ok(())
    }
    fn clamp_volume_if_needed(
        &mut self,
        _cfg: &AppConfig,
    ) -> Result<Option<(u32, bool)>, AudioError> {
        Ok(None)
    }
    fn clear_cache(&mut self) {
        WasapiBackend::clear_cache(self);
    }
}

#[cfg(all(test, windows))]
mod tests;
