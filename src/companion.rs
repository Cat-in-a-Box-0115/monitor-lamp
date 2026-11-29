// Collects what the knob shows (now playing, cover, lyrics, PC stats, time, app volumes, mic, monitor, the app in
// front) and keeps it flowing over the link; carries out what the knob asks the PC to do.
// The snapshot always holds the latest state, so a (re)connected knob gets everything at once.

use crate::audio::{self, Cmd};
use crate::knob::{self, FwEvent, Out, Outbox, Transport};
#[cfg(windows)]
use crate::media::{self, Media, ART_KNOB};
use crate::stats::Sampler;
use crate::logging::log;
use detent::apps::{self, AppRule};
use detent::link::Snapshot;
#[cfg(windows)]
use detent::link::nothing_playing;
#[cfg(windows)]
use detent::lyrics::{self, Found, TrackKey, Tracker};
use detent::microphone::{MicCommand, MicState};
use detent::protocol::{Msg, DIAL_AUTO, DIAL_SURFACE, MAX_APP, MODE_BRUSH_UNDO, MODE_SURFACE_DIAL, MODE_VOLUME};
use std::sync::mpsc::{self, Receiver};
#[cfg(windows)]
use std::sync::mpsc::{Sender, SyncSender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// What's playing and its lyrics, under one lock so a lyric line always belongs to the media it's read with
#[cfg(windows)]
struct Playing {
    media: Option<Media>,
    lyrics: Tracker,
}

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
    playing: Mutex<Playing>,
    #[cfg(windows)]
    melodia: Mutex<lyrics::MelodiaIndex>,
    #[cfg(windows)]
    lyrics_wake: SyncSender<()>,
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

#[cfg(windows)]
fn now_playing(m: &Media) -> Msg {
    Msg::NowPlaying { playing: m.playing, pos_ms: m.pos_now(), dur_ms: m.dur_ms, title: m.title.clone(), artist: m.artist.clone() }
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

#[cfg(windows)]
fn set_lyrics(m: Msg) {
    c().snap.lock().unwrap().lyrics = m.clone();
    send(m);
}

#[cfg(windows)]
fn key_of(m: &Option<Media>) -> Option<TrackKey> {
    m.as_ref().map(|m| TrackKey::from_millis(m.title.clone(), m.artist.clone(), m.dur_ms))
}

/// Starts a lyrics lookup for generation `generation` on its own thread; never blocks the caller
#[cfg(windows)]
fn fetch_lyrics(generation: u64, key: TrackKey, local_only: bool, log_lookup: bool) {
    thread::spawn(move || {
        let dir = detent::settings::dir().join("lyrics");
        let cached = std::env::var_os("LOCALAPPDATA")
            .ok_or_else(|| "LOCALAPPDATA is unavailable".to_string())
            .and_then(|p| {
                let cache = std::path::PathBuf::from(p).join("Melodia/cache/lyrics/amll");
                c().melodia.lock().unwrap().lookup(&cache, &key)
            });
        if log_lookup {
            let enabled = crate::app().settings.lock().unwrap().lyric_translations;
            let (result, translated) = match &cached {
                Ok(sheet) => (format!("matched {:?}", sheet.path), sheet.lyrics.translations.iter().flatten().count()),
                Err(reason) => (format!("no match ({reason})"), 0),
            };
            log(&format!("lyrics: {:?} / {:?}: Melodia {result}, {translated} translated lines (translation enabled: {enabled})",
                key.title, key.artist));
        }
        let local = cached.ok().map(|sheet| sheet.lyrics);
        if local_only {
            c().playing.lock().unwrap().lyrics.install_melodia(generation, local, Instant::now());
            let _ = c().lyrics_wake.try_send(());
            return;
        }
        let found = match local {
            Some(sheet) => Ok(Some(sheet)),
            None => match lyrics::get(&dir, &key.title, &key.artist, key.dur_s) {
                Ok(Found::Synced(sheet)) => Ok(Some(sheet)),
                Ok(Found::None) => Ok(None),
                Err(e) => { log(&format!("lyrics: {e}")); Err(()) }
            },
        };
        // Installed only if the track hasn’t changed while this worker was looking it up.
        c().playing.lock().unwrap().lyrics.install(generation, found, Instant::now());
        let _ = c().lyrics_wake.try_send(());
    });
}

/// Asks the tracker whether lyrics need clearing or fetching for what's playing now
#[cfg(windows)]
fn check_lyrics() {
    let mut playing = c().playing.lock().unwrap();
    let key = key_of(&playing.media);
    let now = Instant::now();
    let change = playing.lyrics.track(key.clone(), now);
    if change.new_track {
        set_lyrics(Msg::LyricsNone);
    }
    let delayed_melodia = if change.fetch.is_none() && playing.media.as_ref().is_some_and(|m| m.source == "Melodia") {
        playing.lyrics.recheck_melodia(now)
    } else {
        None
    };
    drop(playing);
    if let (Some(g), Some(k)) = (change.fetch.or(delayed_melodia), key) {
        fetch_lyrics(g, k, delayed_melodia.is_some(), change.new_track);
    }
}

#[cfg(windows)]
fn on_media(m: Option<Media>, show: &(dyn Fn(Option<Media>) + Send + Sync)) {
    let co = c();
    let mut playing = co.playing.lock().unwrap();
    let now = Instant::now();
    let mut now_track = None;
    if let (Some(previous), Some(next)) = (&playing.media, &m) {
        if previous.track_id != next.track_id {
            playing.lyrics.track(None, now);
        } else if next.same_knob_metadata(previous) {
            now_track = Some(next.track_id);
        }
    }
    playing.media = m.clone();
    let key = key_of(&playing.media);
    let lyrics = playing.lyrics.track(key.clone(), now);
    let source = Msg::MediaSource {
        name: m.as_ref().map(|m| m.source.clone()).unwrap_or_default(),
        can_seek: m.as_ref().is_some_and(|m| m.seek_range.is_some()),
        accent: m.as_ref().map_or(0xe0a126, |m| m.accent),
        track_id: m.as_ref().map_or(0, |m| m.track_id),
    };
    let now = m.as_ref().map(now_playing).unwrap_or_else(nothing_playing);
    let background = m.as_ref().and_then(|m| Some((m.art_id, m.background.clone()?)));
    let cover = m.as_ref().and_then(|m| Some((m.art_id, ART_KNOB as u16, ART_KNOB as u16, m.art_rgb565.clone()?)));
    {
        let mut s = co.snap.lock().unwrap();
        s.now = Some(now.clone());
        if lyrics.new_track {
            s.lyrics = Msg::LyricsNone;
        }
        s.media_source = Some(source.clone());
        s.media_background = background.clone();
        s.cover = cover.clone();
    }
    if let Some(track_id) = now_track.filter(|_| !lyrics.new_track) {
        co.tx.send_now_playing(track_id, now);
    } else {
        let _ = co.tx.send(Out::Media { now, source, clear_lyrics: lyrics.new_track, cover, background });
    }
    drop(playing);
    let _ = co.lyrics_wake.try_send(());
    if let (Some(g), Some(k)) = (lyrics.fetch, key) {
        fetch_lyrics(g, k, false, lyrics.new_track);
    }
    show(m);
}

#[cfg(windows)]
fn follow_lyrics(wake: Receiver<()>) {
    thread::spawn(move || {
        const FALLBACK: Duration = Duration::from_secs(1);
        loop {
            let translations = crate::app().settings.lock().unwrap().lyric_translations;
            let deadline = {
                let mut playing = c().playing.lock().unwrap();
                let Playing { media, lyrics } = &mut *playing;
                media.as_ref().and_then(|m| {
                    let pos = m.pos_now();
                    if let Some(line) = lyrics.line(pos, translations) { set_lyrics(line); }
                    if !m.playing { return None; }
                    let next = lyrics.next_timestamp(pos)?;
                    if m.dur_ms != 0 && next > m.dur_ms { return None; }
                    m.clock.instant_at(next)
                })
            };
            let delay = deadline.map_or(FALLBACK, |due| due.saturating_duration_since(Instant::now()).min(FALLBACK));
            if matches!(wake.recv_timeout(delay), Err(mpsc::RecvTimeoutError::Disconnected)) { break; }
        }
    });
}

/// Every 1 s: the time in the snapshot; every 2 s: PC stats;
/// While playing: refresh NOW_PLAYING to correct the knob's local clock.
fn ticker(wake: Receiver<()>) {
    thread::spawn(move || {
        let co = c();
        let mut sampler = None;
        let mut last_generation = None;
        let mut next_stats = Instant::now();
        let mut next_time = Instant::now();
        #[cfg(windows)]
        let mut last_np = Instant::now();
        loop {
            let now = Instant::now();
            let generation = co.connection.lock().unwrap().active();
            let reconnected = generation != last_generation;
            last_generation = generation;
            if let Some(generation) = generation {
                refresh_focus(reconnected);
                #[cfg(windows)]
                {
                    let p = co.playing.lock().unwrap();
                    if let Some(m) = p.media.as_ref().filter(|m| m.playing) {
                        // The knob advances at 1× between frames.
                        let interval = Duration::from_secs(if m.clock.rate == 1.0 { 5 } else { 1 });
                        if reconnected || now.duration_since(last_np) >= interval {
                            let np = now_playing(m);
                            co.snap.lock().unwrap().now = Some(np.clone());
                            co.tx.send_now_playing(m.track_id, np);
                            last_np = now;
                        }
                    }
                }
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
                check_lyrics();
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
        #[cfg(windows)]
        Msg::Seek { position_ms, track_id } => media::seek(position_ms, track_id),
        #[cfg(windows)]
        Msg::MediaControl { action, track_id } => match action {
            0 => media::key_for(media::MediaKey::PlayPause, track_id),
            1 => media::key_for(media::MediaKey::Next, track_id),
            2 => media::key_for(media::MediaKey::Prev, track_id),
            _ => {}
        },
        #[cfg(target_os = "macos")]
        Msg::SetAppVolume { .. } | Msg::SetMonitor { .. } | Msg::Seek { .. } | Msg::MediaControl { .. } => {}
        m => rest(m),
    }
}

/// Starts the media watcher, the knob link and the timers.
/// `show_media` runs for every now-playing change (for the popup), `on_conn` when the knob comes or goes,
/// `on_knob` for each message from the knob (LAMP_STATE, LOG).
/// `show_monitor` runs when the monitor's brightness is first read and whenever it changes.
pub fn start(
    #[cfg(windows)]
    show_media: impl Fn(Option<Media>) + Send + Sync + 'static,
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
    let (lyrics_wake, lyric_rx) = mpsc::sync_channel(1);
    let _ = C.set(Companion {
        snap,
        tx,
        #[cfg(windows)]
        lyrics_wake,
        #[cfg(windows)]
        playing: Mutex::new(Playing { media: None, lyrics: Tracker::default() }),
        #[cfg(windows)]
        melodia: Mutex::new(lyrics::MelodiaIndex::default()),
        connection,
        audio,
        #[cfg(windows)]
        display,
        focus: Mutex::new(Focus::default()),
    });
    c().audio.refresh_mixer();
    #[cfg(windows)]
    media::start(move |m| on_media(m, &show_media));
    #[cfg(windows)]
    follow_lyrics(lyric_rx);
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
