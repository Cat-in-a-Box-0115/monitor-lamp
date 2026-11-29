// Collects what the knob shows (now playing, cover, lyrics, PC stats, time, app volumes, mic, monitor, the app in
// front) and keeps it flowing over the link; carries out what the knob asks the PC to do.
// The snapshot always holds the latest state, so a (re)connected knob gets everything at once.

use crate::audio::{self, Cmd};
use crate::knob::{self, FwEvent, Out, Outbox, Transport};
#[cfg(windows)]
mod playback;
use crate::stats::Sampler;
use crate::logging::log;
use detent::apps::{self, AppRule};
use detent::link::Snapshot;
use detent::microphone::{MicCommand, MicState};
use detent::protocol::{Msg, DIAL_AUTO, DIAL_SURFACE, MAX_APP, MODE_BRUSH_UNDO, MODE_SURFACE_DIAL, MODE_VOLUME};
use std::sync::mpsc::{self, Receiver};
#[cfg(windows)]
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The program in front and the FOCUS it gave
#[derive(Default)]
struct Focus {
    foreground: Option<crate::focus::Foreground>,
    id: u32,
    exe: String,
    mode: u8,
    label: String,
    selection: u8,
    app: String,
}

impl Focus {
    fn accepts_choice(&self, mode: u8, app: &str, id: u32,
                      current: Option<crate::focus::Foreground>) -> bool {
        mode <= DIAL_SURFACE && id != 0 && id == self.id && self.app == app
            && !app.is_empty() && !self.exe.is_empty() && current.is_some() && self.foreground == current
    }

    fn turn_target(&self, mode: u8, focus_id: Option<u32>) -> Option<crate::focus::Foreground> {
        if mode == MODE_SURFACE_DIAL || !crate::platform::supports_turn_mode(mode)
            || mode != self.mode || focus_id.is_some_and(|id| id == 0 || id != self.id)
            || (mode == MODE_BRUSH_UNDO && focus_id.is_none()) {
            return None;
        }
        self.foreground
    }
}

struct Companion {
    snap: Arc<Mutex<Snapshot>>,
    tx: Outbox,
    #[cfg(windows)]
    playback: playback::Playback,
    connection: Arc<Mutex<Connection>>,
    audio: audio::Commands,
    #[cfg(windows)]
    display: Sender<u8>,
    focus: Mutex<Focus>,
}

#[derive(Default)]
struct Connection {
    transport: Option<Transport>,
    generation: u64,
}

impl Connection {
    fn active(&self) -> Option<u64> { self.transport.map(|_| self.generation) }

    fn wired(&self) -> bool { self.transport == Some(Transport::Usb) }

    fn admit_update(&mut self, generation: u64) -> bool {
        if !self.wired() || self.generation != generation {
            return false;
        }
        self.transport = None;
        true
    }
}

/// Per-app knob modes, from settings
static RULES: Mutex<Vec<AppRule>> = Mutex::new(Vec::new());

static C: OnceLock<Companion> = OnceLock::new();

fn c() -> &'static Companion {
    C.get().expect("companion not started")
}

fn send(m: Msg) {
    let _ = c().tx.send(Out::Msg(m));
}

pub fn set_lamp_state(state: &detent::lamp::State) {
    let Some(co) = C.get() else { return };
    if co.connection.lock().unwrap().active().is_none() { return; }
    let _ = co.tx.send(Out::Msg(Msg::LampState {
        changed: 0, power: state.power, bright: state.bright.clamp(1, 100) as u8,
        ct: state.ct.min(u16::MAX.into()) as u16, bg_power: state.bg_power, bg_rgb: state.bg_rgb,
    }));
}

fn time_msg() -> Msg {
    let unix = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as u32).unwrap_or(0);
    Msg::Time { unix, tz_min: crate::desktop::utc_offset_minutes() }
}

pub fn set_knob_accent(rgb: u32) {
    if let Some(co) = C.get() {
        co.snap.lock().unwrap().ui_accent = rgb;
        let _ = co.tx.send(Out::Msg(Msg::UiAccent { rgb }));
    }
}

/// Refreshes focus and playback position while connected, stats every 2 s, and time every 1 s.
fn ticker(wake: Receiver<()>) {
    thread::spawn(move || {
        let co = c();
        let mut sampler = None;
        let mut last_generation = None;
        let mut next_stats = Instant::now();
        let mut next_time = Instant::now();
        loop {
            let now = Instant::now();
            let generation = co.connection.lock().unwrap().active();
            let reconnected = generation != last_generation;
            last_generation = generation;
            if let Some(generation) = generation {
                refresh_focus(reconnected);
                #[cfg(windows)]
                playback::refresh_position(now, reconnected);
                if reconnected || now >= next_stats {
                    if reconnected { sampler = None; }
                    let st = sampler.get_or_insert_with(Sampler::new).sample();
                    let connection = co.connection.lock().unwrap();
                    if connection.active() == Some(generation) {
                        co.snap.lock().unwrap().stats = Some(st.clone());
                        send(st);
                    }
                    next_stats = now + Duration::from_secs(2);
                }
            }
            if now >= next_time {
                co.snap.lock().unwrap().time = Some(time_msg());
                #[cfg(windows)]
                playback::check_lyrics();
                next_time = now + Duration::from_secs(1);
            }
            let delay = if generation.is_some() { Duration::from_millis(200) }
                        else { next_time.saturating_duration_since(Instant::now()) };
            if matches!(wake.recv_timeout(delay), Err(mpsc::RecvTimeoutError::Disconnected)) {
                break;
            }
        }
    });
}

/// Tells the knob when the program in front changes, and what a turn does there
fn refresh_focus(force: bool) {
    let co = c();
    let connection = co.connection.lock().unwrap();
    if connection.active().is_none() { return; }
    let mut f = co.focus.lock().unwrap();
    let foreground = crate::focus::foreground();
    let changed = f.foreground != foreground;
    if !force && !changed && (foreground.is_none() || !f.exe.is_empty()) { return; }
    let exe = foreground.and_then(crate::focus::app_path).unwrap_or_default();
    let (base_mode, label) = apps::focus_for(&exe, &RULES.lock().unwrap());
    let base_mode = if crate::platform::supports_turn_mode(base_mode) { base_mode } else { MODE_VOLUME };
    let selection = apps::dial_selection(&crate::app().settings.lock().unwrap().dial_modes, &exe);
    let selection = if supports_selection(selection) { selection } else { DIAL_AUTO };
    let mode = apps::override_mode(selection).map_or(base_mode, |(code, _)| code);
    let app = dial_label(&exe);
    if changed || f.exe != exe || f.id == 0 {
        f.id = f.id.wrapping_add(1).max(1);
    }
    if !force && !changed && f.exe == exe && f.mode == mode && f.label == label
        && f.selection == selection && f.app == app {
        return;
    }
    let focus = Msg::Focus { mode, label: label.clone() };
    let dial_mode = Msg::DialMode { mode: selection, app: app.clone(), focus_id: f.id };
    f.foreground = foreground;
    f.exe = exe;
    f.mode = mode;
    f.label = label;
    f.selection = selection;
    f.app = app;
    {
        let mut s = co.snap.lock().unwrap();
        s.focus = Some(focus.clone());
        s.dial_mode = Some(dial_mode.clone());
    }
    // FOCUS arrives first; a turn with the new mode but the old identity is rejected.
    send(focus);
    send(dial_mode);
}

fn dial_label(exe: &str) -> String {
    let mut name = apps::display_name(exe);
    name.truncate(detent::utf8_prefix(&name, MAX_APP).len());
    name
}

fn supports_selection(selection: u8) -> bool {
    apps::override_mode(selection).is_none_or(|(code, _)| crate::platform::supports_turn_mode(code))
}

fn set_dial_mode(mode: u8, app: &str, focus_id: u32) {
    if !supports_selection(mode) {
        refresh_focus(true);
        return;
    }
    let co = c();
    {
        let f = co.focus.lock().unwrap();
        if !f.accepts_choice(mode, app, focus_id, crate::focus::foreground()) {
            return;
        }
        let exe = f.exe.clone();
        crate::update_settings(true, move |s| apps::set_dial_selection(&mut s.dial_modes, &exe, mode));
    }
    refresh_focus(true);
    crate::ui_do(|ui| crate::show_turn_overrides(ui, &crate::settings()));
}

/// Applies a turn only when it matches the advertised mode and foreground window.
fn turn(knob_mode: u8, steps: i8, focus_id: Option<u32>) {
    let f = c().focus.lock().unwrap();
    let Some(target) = f.turn_target(knob_mode, focus_id) else { return };
    #[cfg(windows)]
    if f.mode == MODE_BRUSH_UNDO {
        crate::focus::inject_history(target, steps);
        return;
    }
    if let Some(w) = apps::wheel_for(f.mode, steps) {
        crate::focus::inject(target, &w);
    }
}

/// Handles what the knob asks the PC to do; everything else goes to the app's handler
fn from_knob(m: Msg, rest: &(dyn Fn(Msg) + Send)) {
    let Some(co) = C.get() else { return rest(m) };
    match m {
        #[cfg(windows)]
        Msg::SetAppVolume { id, vol, muted } => {
            co.audio.send(Cmd::App { id, vol, muted });
        }
        Msg::SetMic { muted } => {
            log(&format!("knob: mic {}", if muted { "muted" } else { "on" }));
            co.audio.send(Cmd::Mic(MicCommand::Set(muted)));
        }
        #[cfg(windows)]
        Msg::SetMonitor { bright } => {
            let _ = co.display.send(bright.min(100));
        }
        Msg::Turn { mode, steps } => turn(mode, steps, None),
        Msg::ScopedTurn { mode, steps, focus_id } => turn(mode, steps, Some(focus_id)),
        Msg::SetDialMode { mode, app, focus_id } => set_dial_mode(mode, &app, focus_id),
        #[cfg(target_os = "macos")]
        Msg::SetAppVolume { .. } | Msg::SetMonitor { .. } | Msg::Seek { .. } | Msg::MediaControl { .. } => {}
        m => {
            #[cfg(windows)]
            if playback::control(&m) { return; }
            rest(m);
        }
    }
}

/// Starts the media watcher, the knob link and the timers.
/// `on_conn` runs when the knob comes or goes and `on_knob` handles app messages (LAMP_STATE, LOG).
/// `show_monitor` runs when the monitor's brightness is first read and whenever it changes.
pub fn start(
    on_conn: impl Fn(Option<Transport>) + Send + 'static,
    on_knob: impl Fn(Msg) + Send + 'static,
    #[cfg(windows)]
    show_monitor: impl Fn(Option<u8>) + Send + 'static,
    show_mic: impl Fn(Option<MicState>) + Send + 'static,
    show_ble_status: impl Fn(String) + Send + 'static,
) {
    let snap = Arc::new(Mutex::new(Snapshot { time: Some(time_msg()), ui_accent: crate::settings().knob_accent(), ..Default::default() }));
    let connection = Arc::new(Mutex::new(Connection::default()));
    let link_connection = connection.clone();
    let link_snap = snap.clone();
    let (ticker_wake, ticker_rx) = mpsc::sync_channel(1);
    let tx = knob::start(
        snap.clone(),
        move |m| from_knob(m, &on_knob),
        move |transport, generation| {
            {
                let mut state = link_connection.lock().unwrap();
                *state = Connection { transport, generation };
                if transport.is_none() {
                    let mut s = link_snap.lock().unwrap();
                    s.apps = None;
                    s.mic = None;
                    s.focus = None;
                    s.dial_mode = None;
                    s.stats = None;
                }
            }
            if let Some(co) = C.get() { co.audio.refresh_mixer(); }
            let _ = ticker_wake.try_send(());
            on_conn(transport);
        },
        show_ble_status,
    );
    // These report from their own threads, possibly before C is set, so they use their own handles
    let audio = audio::start({
        let connection = connection.clone();
        move || connection.lock().unwrap().active()
    }, {
        let (snap, tx, connection) = (snap.clone(), tx.clone(), connection.clone());
        move |generation, a| {
            let state = connection.lock().unwrap();
            if state.active() != Some(generation) { return; }
            #[cfg(windows)]
            let apps = Msg::AudioApps(a.apps);
            let mic = Msg::Mic { muted: a.mic };
            {
                let mut s = snap.lock().unwrap();
                #[cfg(windows)]
                { s.apps = Some(apps.clone()); }
                s.mic = Some(mic.clone());
            }
            #[cfg(windows)]
            let _ = tx.send(Out::Msg(apps));
            let _ = tx.send(Out::Msg(mic));
        }
    }, {
        let (snap, tx) = (snap.clone(), tx.clone());
        move |volume| {
            #[cfg(target_os = "macos")]
            crate::show_volume(volume);
            let m = Msg::Volume {
                value: volume.map(|(value, _)| value),
                muted: volume.is_some_and(|(_, muted)| muted),
            };
            snap.lock().unwrap().volume = Some(m.clone());
            let _ = tx.send(Out::Msg(m));
        }
    }, show_mic);
    #[cfg(windows)]
    let display = crate::display::start({
        let (snap, tx) = (snap.clone(), tx.clone());
        move |b| {
            let m = Msg::Monitor { bright: b };
            snap.lock().unwrap().monitor = Some(m.clone());
            let _ = tx.send(Out::Msg(m));
            show_monitor(b);
        }
    });
    #[cfg(windows)]
    let (playback, lyrics_rx) = playback::Playback::new();
    let _ = C.set(Companion {
        snap,
        tx,
        #[cfg(windows)]
        playback,
        connection,
        audio,
        #[cfg(windows)]
        display,
        focus: Mutex::new(Focus::default()),
    });
    c().audio.refresh_mixer();
    #[cfg(windows)]
    playback::start(lyrics_rx);
    #[cfg(target_os = "macos")]
    {
        let co = c();
        let no_monitor = Msg::Monitor { bright: None };
        co.snap.lock().unwrap().monitor = Some(no_monitor.clone());
        send(no_monitor);
    }
    ticker(ticker_rx);
}

/// Identifies the verified session when the picker opens; a reconnect invalidates it.
pub fn update_target() -> Option<u64> {
    let state = C.get()?.connection.lock().unwrap();
    state.wired().then_some(state.generation)
}

/// Sends setup details to the currently verified USB session.
pub fn send_setup(msg: Msg, report: impl FnOnce(detent::setup::SetupResult) + Send + 'static) -> bool {
    let Some(co) = C.get() else { return false };
    let state = co.connection.lock().unwrap();
    if !state.wired() {
        return false;
    }
    co.tx.send(Out::Setup { msg, generation: state.generation, report: Box::new(report) }).is_ok()
}

/// The per-app knob modes (from settings); the program in front is checked again
pub fn set_rules(rules: Vec<AppRule>) {
    *RULES.lock().unwrap() = rules;
    if C.get().is_some() { refresh_focus(true); }
}

#[cfg(windows)]
pub fn refresh_mixer() {
    if let Some(co) = C.get() { co.audio.refresh_mixer(); }
}

/// Monitor brightness from the popup
#[cfg(windows)]
pub fn set_monitor(pct: u8) {
    if let Some(co) = C.get() {
        let _ = co.display.send(pct.min(100));
    }
}

#[cfg(target_os = "macos")]
pub fn set_volume(pct: u8) {
    if let Some(co) = C.get() {
        co.audio.send(Cmd::Output(pct));
    }
}

pub fn toggle_mic(endpoint: String) {
    if let Some(co) = C.get() {
        co.audio.send(Cmd::Mic(MicCommand::Toggle { endpoint }));
    }
}

/// Sends a firmware image to the knob; false when no knob is connected. `report` follows the update.
pub fn update_firmware(image: Vec<u8>, generation: u64, report: impl Fn(FwEvent) + Send + 'static) -> bool {
    let Some(co) = C.get() else { return false };
    let mut state = co.connection.lock().unwrap();
    if !state.admit_update(generation) {
        return false;
    }
    co.tx.send(Out::Firmware { image, generation, report: Box::new(report) }).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn firmware_admission_rejects_device_changes_and_closes_control_admission() {
        let mut state = Connection { transport: Some(Transport::Bluetooth), generation: 2 };
        assert!(!state.admit_update(2));
        state.transport = Some(Transport::Usb);
        assert!(!state.admit_update(1));
        assert!(state.wired());
        assert!(state.admit_update(2));
        assert!(!state.wired());
        assert!(!state.admit_update(2));
    }

    #[test]
    fn hello_reaches_the_app_before_companion_initialization() {
        assert!(C.get().is_none());
        let received = Mutex::new(None);
        let hello = Msg::Hello { proto: 2, caps: 0, version: "test".into() };
        from_knob(hello.clone(), &|m| *received.lock().unwrap() = Some(m));
        assert_eq!(*received.lock().unwrap(), Some(hello));
    }

    #[test]
    fn stale_dial_choices_and_history_turns_are_rejected() {
        use crate::focus::Foreground;
        use detent::protocol::MODE_ZOOM;
        let target = Foreground::test_window(55, 7);
        let other = Foreground::test_window(56, if cfg!(windows) { 7 } else { 8 });
        let f = Focus { foreground: Some(target), id: 8, exe: "Plot.exe".into(),
            mode: MODE_BRUSH_UNDO, app: "Plot".into(), ..Focus::default() };
        assert!(f.accepts_choice(DIAL_AUTO, "Plot", 8, Some(target)));
        assert!(!f.accepts_choice(DIAL_AUTO, "Plot", 7, Some(target)));
        assert!(!f.accepts_choice(DIAL_AUTO, "Plot", 8, Some(other)));
        assert!(!f.accepts_choice(DIAL_AUTO, "Other", 8, Some(target)));
        assert!(!f.accepts_choice(DIAL_AUTO, "Plot", 8, None));
        assert_eq!(f.turn_target(MODE_BRUSH_UNDO, None), None);
        assert_eq!(f.turn_target(MODE_BRUSH_UNDO, Some(7)), None);
        assert_eq!(f.turn_target(MODE_ZOOM, Some(8)), None);
        assert_eq!(f.turn_target(MODE_BRUSH_UNDO, Some(8)), cfg!(windows).then_some(target));
        assert_eq!(dial_label("abcd測試測試測試測試"), "abcd測試測試測試");
    }
}
