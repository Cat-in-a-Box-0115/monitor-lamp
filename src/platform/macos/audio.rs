use detent::microphone::{MicCommand, MicState};
use std::ffi::{c_char, CString};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::time::Duration;

extern "C" {
    fn detent_output_volume(volume: *mut f32, muted: *mut bool) -> bool;
    fn detent_set_output_volume(value: f32) -> bool;
    fn detent_microphone(muted: *mut bool) -> *mut c_char;
    fn detent_set_mic_mute(endpoint: *const c_char, muted: bool) -> bool;
}

pub enum Cmd {
    Mic(MicCommand),
    Output(u8),
}

enum Event {
    Command(Cmd),
    Refresh,
}

pub struct Commands(Sender<Event>);

impl Commands {
    pub fn refresh_mixer(&self) {
        let _ = self.0.send(Event::Refresh);
    }

    pub fn send(&self, cmd: Cmd) {
        let _ = self.0.send(Event::Command(cmd));
    }
}

pub struct Audio {
    pub mic: Option<bool>,
}

fn volume() -> Option<(u8, bool)> {
    let (mut level, mut muted) = (0.0, false);
    unsafe { detent_output_volume(&mut level, &mut muted) }
        .then(|| ((level.clamp(0.0, 1.0) * 100.0).round() as u8, muted))
}

fn microphone() -> Option<MicState> {
    let mut muted = false;
    let endpoint = unsafe { super::desktop::take_string(detent_microphone(&mut muted)) }?;
    Some(MicState { endpoint, muted })
}

fn set_mic(cmd: MicCommand) {
    let Some(mic) = microphone() else { return };
    let Some(muted) = cmd.requested_mute(&mic.endpoint, || Some(mic.muted)) else { return };
    let Ok(endpoint) = CString::new(mic.endpoint) else { return };
    if !unsafe { detent_set_mic_mute(endpoint.as_ptr(), muted) } {
        crate::logging::log("audio: the default input rejected a mute change");
    }
}

pub fn start(
    knob_generation: impl Fn() -> Option<u64> + Send + 'static,
    on_change: impl Fn(u64, Audio) + Send + 'static,
    on_volume: impl Fn(Option<(u8, bool)>) + Send + 'static,
    on_mic: impl Fn(Option<MicState>) + Send + 'static,
) -> Commands {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut last_volume = None;
        let mut last_mic = None;
        let mut last_knob = None;
        loop {
            let observed = volume();
            let mic = microphone();
            if last_volume != Some(observed) {
                last_volume = Some(observed);
                on_volume(observed);
            }
            if last_mic.as_ref() != Some(&mic) {
                last_mic = Some(mic.clone());
                on_mic(mic.clone());
            }
            let muted = mic.map(|mic| mic.muted);
            let knob = knob_generation().map(|generation| (generation, muted));
            if let Some((generation, muted)) = knob.filter(|_| knob != last_knob) {
                on_change(generation, Audio { mic: muted });
            }
            last_knob = knob;

            match rx.recv_timeout(Duration::from_millis(250)) {
                Ok(first) => {
                    for event in std::iter::once(first).chain(rx.try_iter().take(63)) {
                        match event {
                            Event::Command(Cmd::Output(value)) => {
                                if !unsafe { detent_set_output_volume(f32::from(value.min(100)) / 100.0) } {
                                    crate::logging::log("audio: the default output rejected a volume change");
                                }
                                // The fader moved optimistically, so publish even an unchanged readback.
                                let observed = volume();
                                last_volume = Some(observed);
                                on_volume(observed);
                            }
                            Event::Command(Cmd::Mic(cmd)) => set_mic(cmd),
                            Event::Refresh => {}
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
