// Per-app volume and the microphone, from Windows' Core Audio. One thread owns the COM objects: it reads the
// mixer every 500 ms while the knob is connected and applies the knob's changes as they arrive.

use detent::apps::{self, Session};
use detent::microphone::{MicCommand, MicState};
use detent::protocol::AudioApp;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Weak};
use std::thread;
use std::time::{Duration, Instant};
use windows::core::{implement, Interface, PCWSTR, GUID, HRESULT};
use windows::Win32::Foundation::BOOL;
use windows::Win32::Media::Audio::Endpoints::{
    IAudioEndpointVolume, IAudioEndpointVolumeCallback, IAudioEndpointVolumeCallback_Impl,
};
use windows::Win32::Media::Audio::{
    eCapture, eConsole, eRender, AudioSessionStateExpired, EDataFlow, ERole, IAudioSessionControl2,
    IAudioSessionManager2, IMMDeviceEnumerator, IMMNotificationClient, IMMNotificationClient_Impl,
    IMMDevice, ISimpleAudioVolume, MMDeviceEnumerator, AUDIO_VOLUME_NOTIFICATION_DATA, DEVICE_STATE,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED,
};
use windows::Win32::UI::Shell::PropertiesSystem::PROPERTYKEY;

pub enum Cmd {
    App { id: u32, vol: u8, muted: bool },
    Mic(MicCommand),
}

enum Event {
    Command(Cmd),
    EndpointChanged,
    VolumeChanged,
    MicChanged,
    KnobChanged,
}

pub struct Commands(Arc<Sender<Event>>);

impl Commands {
    pub fn refresh_mixer(&self) {
        let _ = self.0.send(Event::KnobChanged);
    }

    pub fn send(&self, cmd: Cmd) {
        let _ = self.0.send(Event::Command(cmd));
    }
}

// Callbacks only wake the worker. It reads the current endpoint, even if an old
// endpoint had a callback in flight while the default device changed.
struct Wake(Weak<Sender<Event>>);

impl Wake {
    fn send(&self, event: Event) {
        if let Some(sender) = self.0.upgrade() {
            let _ = sender.send(event);
        }
    }
}

#[implement(IAudioEndpointVolumeCallback)]
struct VolumeCallback(Wake, EDataFlow);

impl IAudioEndpointVolumeCallback_Impl for VolumeCallback_Impl {
    fn OnNotify(&self, _: *mut AUDIO_VOLUME_NOTIFICATION_DATA) -> windows::core::Result<()> {
        self.0.send(if self.1 == eCapture { Event::MicChanged } else { Event::VolumeChanged });
        Ok(())
    }
}

#[implement(IMMNotificationClient)]
struct DeviceCallback(Wake);

impl IMMNotificationClient_Impl for DeviceCallback_Impl {
    fn OnDefaultDeviceChanged(&self, flow: EDataFlow, role: ERole, _: &PCWSTR) -> windows::core::Result<()> {
        if (flow == eRender || flow == eCapture) && role == eConsole {
            self.0.send(Event::EndpointChanged);
        }
        Ok(())
    }

    fn OnDeviceStateChanged(&self, _: &PCWSTR, _: DEVICE_STATE) -> windows::core::Result<()> {
        self.0.send(Event::EndpointChanged);
        Ok(())
    }

    fn OnDeviceAdded(&self, _: &PCWSTR) -> windows::core::Result<()> {
        self.0.send(Event::EndpointChanged);
        Ok(())
    }
    fn OnDeviceRemoved(&self, _: &PCWSTR) -> windows::core::Result<()> {
        self.0.send(Event::EndpointChanged);
        Ok(())
    }
    fn OnPropertyValueChanged(&self, _: &PCWSTR, _: &PROPERTYKEY) -> windows::core::Result<()> { Ok(()) }
}

struct DeviceNotifications<'a> {
    enumerator: &'a IMMDeviceEnumerator,
    callback: IMMNotificationClient,
}

impl<'a> DeviceNotifications<'a> {
    unsafe fn register(enumerator: &'a IMMDeviceEnumerator, wake: Weak<Sender<Event>>) -> Option<Self> {
        let callback = DeviceCallback(Wake(wake)).into();
        enumerator.RegisterEndpointNotificationCallback(&callback).ok()?;
        Some(Self { enumerator, callback })
    }
}

impl Drop for DeviceNotifications<'_> {
    fn drop(&mut self) {
        unsafe { let _ = self.enumerator.UnregisterEndpointNotificationCallback(&self.callback); }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Audio {
    pub apps: Vec<AudioApp>,
    /// None: no microphone
    pub mic: Option<bool>,
}

/// The default output device's app sessions, without system sounds and finished sessions
unsafe fn sessions(en: &IMMDeviceEnumerator) -> windows::core::Result<Vec<(String, ISimpleAudioVolume)>> {
    let dev = en.GetDefaultAudioEndpoint(eRender, eConsole)?;
    let mgr: IAudioSessionManager2 = dev.Activate(CLSCTX_ALL, None)?;
    let list = mgr.GetSessionEnumerator()?;
    let mut out = Vec::new();
    for i in 0..list.GetCount()? {
        let Ok(ctl) = list.GetSession(i) else { continue };
        if ctl.GetState().map_or(true, |s| s == AudioSessionStateExpired) {
            continue;
        }
        let Ok(ctl2) = ctl.cast::<IAudioSessionControl2>() else { continue };
        if ctl2.IsSystemSoundsSession() == HRESULT(0) {
            continue;
        }
        let pid = ctl2.GetProcessId().unwrap_or(0);
        let exe = if pid == 0 { String::new() } else { crate::desktop::exe_of(pid).unwrap_or_default() };
        if exe.is_empty() {
            continue;
        }
        if let Ok(vol) = ctl.cast::<ISimpleAudioVolume>() {
            out.push((exe, vol));
        }
    }
    Ok(out)
}

unsafe fn default_device(en: &IMMDeviceEnumerator, flow: EDataFlow) -> Option<(IMMDevice, String)> {
    let device = en.GetDefaultAudioEndpoint(flow, eConsole).ok()?;
    let raw = device.GetId().ok()?;
    let id = raw.to_string();
    CoTaskMemFree(Some(raw.0.cast()));
    Some((device, id.ok()?))
}

struct Endpoint {
    id: String,
    endpoint: IAudioEndpointVolume,
    callback: Option<IAudioEndpointVolumeCallback>,
}

impl Endpoint {
    unsafe fn refresh(current: &mut Option<Self>, en: &IMMDeviceEnumerator, wake: &Weak<Sender<Event>>, flow: EDataFlow) {
        let Some((device, id)) = default_device(en, flow) else {
            *current = None;
            return;
        };
        if current.as_ref().is_none_or(|output| output.id != id) {
            *current = device.Activate(CLSCTX_ALL, None).ok()
                .map(|endpoint| Self { id, endpoint, callback: None });
        }
        if let Some(output) = current.as_mut().filter(|output| output.callback.is_none()) {
            let callback = VolumeCallback(Wake(wake.clone()), flow).into();
            if output.endpoint.RegisterControlChangeNotify(&callback).is_ok() {
                output.callback = Some(callback);
            }
        }
    }

    unsafe fn volume(&self) -> Option<(u8, bool)> {
        let value = self.endpoint.GetMasterVolumeLevelScalar().ok()?;
        let muted = self.endpoint.GetMute().ok()?.as_bool();
        Some(((value.clamp(0.0, 1.0) * 100.0).round() as u8, muted))
    }

    unsafe fn microphone(&self) -> Option<MicState> {
        Some(MicState { endpoint: self.id.clone(), muted: self.endpoint.GetMute().ok()?.as_bool() })
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        if let Some(callback) = &self.callback {
            unsafe { let _ = self.endpoint.UnregisterControlChangeNotify(callback); }
        }
    }
}

unsafe fn read(en: &IMMDeviceEnumerator, mic: Option<bool>) -> Audio {
    let list: Vec<Session> = sessions(en)
        .unwrap_or_default()
        .iter()
        .map(|(exe, v)| Session {
            exe: exe.clone(),
            vol: v.GetMasterVolume().unwrap_or(0.0),
            muted: v.GetMute().map(|b| b.as_bool()).unwrap_or(false),
        })
        .collect();
    let settings = crate::app().settings.lock().unwrap();
    Audio { apps: apps::group(&list, &settings.mixer_pins), mic }
}

unsafe fn apply(en: &IMMDeviceEnumerator, cmd: Cmd) {
    let none: *const GUID = std::ptr::null();
    match cmd {
        Cmd::App { id, vol, muted } => {
            // Every session of that app (Chrome has several) gets the same volume
            for (exe, v) in sessions(en).unwrap_or_default() {
                if apps::app_id(&apps::display_name(&exe)) == id {
                    let _ = v.SetMasterVolume(vol.min(100) as f32 / 100.0, none);
                    let _ = v.SetMute(BOOL::from(muted), none);
                }
            }
        }
        Cmd::Mic(command) => {
            let Some((device, id)) = default_device(en, eCapture) else { return };
            let Ok(endpoint) = device.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None) else { return };
            if let Some(muted) = command.requested_mute(&id, || endpoint.GetMute().ok().map(|m| m.as_bool())) {
                let _ = endpoint.SetMute(BOOL::from(muted), none);
            }
        }
    }
}

/// Starts the audio thread. `on_change` gets the apps and mic state at start and whenever they change.
pub fn start(
    knob_generation: impl Fn() -> Option<u64> + Send + 'static,
    on_change: impl Fn(u64, Audio) + Send + 'static,
    on_volume: impl Fn(Option<(u8, bool)>) + Send + 'static,
    on_mic: impl Fn(Option<MicState>) + Send + 'static,
) -> Commands {
    let (tx, rx) = mpsc::channel();
    let tx = Arc::new(tx);
    let wake = Arc::downgrade(&tx);
    thread::spawn(move || unsafe {
        if CoInitializeEx(None, COINIT_MULTITHREADED).is_err() {
            on_volume(None);
            return;
        }
        struct Apartment;
        impl Drop for Apartment {
            fn drop(&mut self) { unsafe { CoUninitialize(); } }
        }
        let _apartment = Apartment;
        let en: IMMDeviceEnumerator = match CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) {
            Ok(e) => e,
            Err(e) => {
                crate::logging::log(&format!("audio: no Core Audio ({e})"));
                on_volume(None);
                return;
            }
        };
        let _devices = DeviceNotifications::register(&en, wake.clone());
        let mut output = None;
        let mut input = None;
        let mut mic = None;
        let mut last: Option<Audio> = None;
        let mut last_generation = None;
        let mut last_volume = None;
        let mut next_mixer_read = Instant::now();
        let mut reconcile_at = Instant::now();
        let mut endpoint_changed = false;
        let mut volume_changed = false;
        let mut mic_changed = false;
        let mut mixer_dirty = false;
        loop {
            let reconcile = Instant::now() >= reconcile_at;
            if reconcile || endpoint_changed {
                Endpoint::refresh(&mut output, &en, &wake, eRender);
                reconcile_at = Instant::now() + Duration::from_secs(2);
            }
            if reconcile || endpoint_changed || volume_changed {
                let mut volume = output.as_ref().and_then(|output| output.volume());
                if volume.is_none() && output.take().is_some() {
                    // A device can disappear and reappear with the same endpoint ID.
                    Endpoint::refresh(&mut output, &en, &wake, eRender);
                    volume = output.as_ref().and_then(|output| output.volume());
                }
                if volume.is_none() {
                    output = None;
                }
                if last_volume != Some(volume) {
                    last_volume = Some(volume);
                    on_volume(volume);
                }
            }
            if reconcile || endpoint_changed || mic_changed {
                Endpoint::refresh(&mut input, &en, &wake, eCapture);
                let now = input.as_ref().and_then(|input| input.microphone());
                if now.is_none() { input = None; }
                if mic != now {
                    on_mic(now.clone());
                    mic = now;
                    mixer_dirty = true;
                }
            }
            let generation = knob_generation();
            if generation != last_generation {
                last = None;
                mixer_dirty = true;
                last_generation = generation;
            }
            if let Some(generation) = generation {
                if mixer_dirty || endpoint_changed || Instant::now() >= next_mixer_read {
                    let now = read(&en, mic.as_ref().map(|m| m.muted));
                    if last.as_ref() != Some(&now) {
                        last = Some(now.clone());
                        on_change(generation, now);
                    }
                    next_mixer_read = Instant::now() + Duration::from_millis(500);
                }
            }
            endpoint_changed = false;
            volume_changed = false;
            mic_changed = false;
            mixer_dirty = false;
            let next = if generation.is_some() { next_mixer_read.min(reconcile_at) } else { reconcile_at };
            let wait = next.saturating_duration_since(Instant::now());
            match rx.recv_timeout(wait) {
                Ok(event) => {
                    // Coalesce the flags and apply queued mixer commands before reading back.
                    for event in std::iter::once(event).chain(rx.try_iter().take(63)) {
                        match event {
                            Event::Command(cmd) => {
                                mic_changed |= matches!(cmd, Cmd::Mic(_));
                                apply(&en, cmd);
                                mixer_dirty = true;
                            }
                            Event::EndpointChanged => endpoint_changed = true,
                            Event::VolumeChanged => volume_changed = true,
                            Event::MicChanged => mic_changed = true,
                            Event::KnobChanged => mixer_dirty = true,
                        }
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
    });
    Commands(tx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn core_audio_callbacks_wake_for_the_console_output() {
        let (tx, rx) = mpsc::channel();
        let tx = Arc::new(tx);
        let wake = Arc::downgrade(&tx);
        let volume: IAudioEndpointVolumeCallback = VolumeCallback(Wake(wake.clone()), eRender).into();
        let mic: IAudioEndpointVolumeCallback = VolumeCallback(Wake(wake.clone()), eCapture).into();
        let device: IMMNotificationClient = DeviceCallback(Wake(wake)).into();
        unsafe {
            device.OnDefaultDeviceChanged(eRender, eConsole, PCWSTR::null()).unwrap();
            volume.OnNotify(std::ptr::null_mut()).unwrap();
            device.OnDefaultDeviceChanged(eCapture, eConsole, PCWSTR::null()).unwrap();
            mic.OnNotify(std::ptr::null_mut()).unwrap();
        }
        assert!(matches!(rx.try_recv(), Ok(Event::EndpointChanged)));
        assert!(matches!(rx.try_recv(), Ok(Event::VolumeChanged)));
        assert!(matches!(rx.try_recv(), Ok(Event::EndpointChanged)));
        assert!(matches!(rx.try_recv(), Ok(Event::MicChanged)));
        drop(tx);
        assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Disconnected)));
    }
}
