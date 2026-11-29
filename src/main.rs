#![windows_subsystem = "windows"]

mod capture;
mod companion;
mod knob;
mod logging;
mod platform;
mod popup;
mod tray;
mod ui_callbacks;

use platform::{audio, desktop, focus, hooks, stats};
#[cfg(windows)]
use platform::{display, media};
#[cfg(feature = "experimental-ble")]
mod knob_ble;

slint::include_modules!();

use capture::ScreenSync;
use detent::backlight::{Readback, Write};
use detent::circadian;
use detent::flow::{self, FlowPlayer};
use detent::lamp;
use detent::lamp::{Lamp, State};
use detent::album_colour::AlbumColour;
use detent::latest::Latest;
use detent::power_request::{Intent, Output, PowerRequests, Request};
use detent::protocol::BacklightChange;
use serde_json::json;
use detent::apps::turn_mode_index;
use detent::settings::{self, Settings};
use slint::{Color, ComponentHandle, ModelRc, VecModel};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use logging::log;

// Fade lengths for the automatic on/off; the lamp fades by itself, so the PC
// doesn't have to stay awake for it.
const FADE_OFF_MS: u32 = 2500;
const FADE_ON_MS: u32 = 1500;

const SWATCHES: [u32; 10] = [0xff3b30, 0xff9500, 0xffcc00, 0x34c759, 0x00c7be, 0x0a84ff, 0x5e5ce6, 0xbf5af2, 0xff2d55, 0xffffff];
const FLOWS: &[(&str, &[u32])] = &[
    ("Sunset", &[0xff5e3a, 0xff9500, 0xff2d55, 0xaf52de]),
    ("Ocean", &[0x0040ff, 0x00b4d8, 0x48cae4, 0x0077b6]),
    ("Aurora", &[0x00ffa3, 0x00c2ff, 0x7a5cff, 0x00ffa3]),
    ("Rainbow", &[0xff0000, 0xff9900, 0xffee00, 0x33dd00, 0x00aaff, 0x8800ff]),
    ("Candle", &[0xff7a00, 0xff9a2e, 0xff6a00, 0xffb347]),
    ("Neon", &[0xff00aa, 0x7a00ff, 0x00e5ff]),
];
const SMOOTH_LABELS: [&str; 11] =
    ["Instant", "Very fast", "Fast", "Fast", "Balanced", "Balanced", "Smooth", "Smooth", "Very smooth", "Very smooth", "Ambient"];
const SYNC_IDLE: &str = "";

struct App {
    settings: Mutex<settings::Live>,
    settings_writer: settings::Writer,
    lamp: Arc<Lamp>,
    flow: Arc<FlowPlayer>,
    sync: Arc<ScreenSync>,
    album: Mutex<AlbumColour>,
    ui: slint::Weak<AppWindow>,
    popup: slint::Weak<Popup>,
    power_requests: PowerRequests,
    circadian_requests: PowerRequests,
    circadian_worker: Mutex<()>,
    main_power: Mutex<Option<bool>>,           // so time-of-day updates don't wake an off lamp
    circ_last: Mutex<(Option<u32>, Option<u32>)>, // last ct / brightness sent by time-of-day
    status_error: Mutex<Option<String>>,
    session_ending: AtomicBool,
    visible: AtomicBool,
    input_seq: AtomicU64,
    pub last_input: Mutex<Instant>,
    bg_rgb: AtomicU32,
    send_bright: Arc<Latest<u32>>,
    send_temp: Arc<Latest<u32>>,
    send_bg_bright: Arc<Latest<u32>>,
    send_backlight: Arc<Latest<Write<'static>>>,
    backlight_readback: Mutex<Readback>,
    dry_run: bool,
}

static APP: OnceLock<App> = OnceLock::new();

pub(crate) fn app() -> &'static App {
    APP.get().expect("app not initialised")
}

// --- helpers -------------------------------------------------------------

fn color(rgb: u32) -> Color {
    Color::from_rgb_u8((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8)
}

fn rgb_of(c: Color) -> u32 {
    ((c.red() as u32) << 16) | ((c.green() as u32) << 8) | c.blue() as u32
}

fn hex6(rgb: u32) -> String {
    format!("#{:06X}", rgb & 0xffffff)
}

fn kelvin_color(k: u32) -> Color {
    let (r, g, b) = circadian::kelvin_rgb(k);
    Color::from_rgb_u8(r, g, b)
}

/// Run on the UI thread, from any thread
fn ui_do(f: impl FnOnce(&AppWindow) + Send + 'static) {
    if let Some(a) = APP.get() {
        let _ = a.ui.upgrade_in_event_loop(move |ui| f(&ui));
    }
}

fn settings() -> Settings {
    app().settings.lock().unwrap().clone()
}

fn update_settings(save: bool, f: impl Fn(&mut Settings) + Send + 'static) -> Settings {
    let mut s = app().settings.lock().unwrap();
    s.edit(save, move |st| Some(f(st)));
    if save {
        persist_settings(&s, Duration::ZERO);
    }
    s.clone()
}

fn persist_settings(st: &settings::Live, delay: Duration) {
    if let Some(snapshot) = st.writable() {
        app().settings_writer.schedule(snapshot.clone(), delay);
    }
}

fn set_user_brightness(brightness: u32, delay: Duration) {
    let mut st = app().settings.lock().unwrap();
    st.set_brightness(brightness);
    persist_settings(&st, delay);
}

fn touched() -> u64 {
    let a = app();
    *a.last_input.lock().unwrap() = Instant::now();
    a.input_seq.fetch_add(1, Ordering::SeqCst) + 1
}

// --- lamp actions (worker threads) ------------------------------------------

fn refresh_state(request: Request<'_>) -> Option<State> {
    let s = app().lamp.state(request).ok()?;
    request.run(|| remember_state(&s))?;
    Some(s)
}

fn remember_state(s: &State) {
    let a = app();
    *a.main_power.lock().unwrap() = Some(s.power);
    let mut st = a.settings.lock().unwrap();
    if st.user_brightness.is_none() && !st.recovering() {
        st.set_brightness(s.bright);
        persist_settings(&st, Duration::ZERO);
    }
}

/// Reads the lamp for the window and popup, unless screen sync or a flow is streaming to it
pub(crate) fn refresh_shown_state() {
    let a = app();
    if !a.sync.running() && !a.lamp.streaming() {
        poll_state();
    }
}

/// Coalesces reads and only applies a result if it still describes the latest input.
fn poll_state() {
    static READ: OnceLock<Arc<Latest<(u64, Request<'static>)>>> = OnceLock::new();
    READ.get_or_init(|| Latest::new(|(seq, request): (u64, Request<'static>)| {
        if let Ok(s) = app().lamp.state(request) {
            ui_do(move |ui| {
                request.run(|| {
                    if app().input_seq.load(Ordering::SeqCst) == seq {
                        remember_state(&s);
                        apply_state(ui, &s);
                    } else {
                        companion::set_lamp_state(&s);
                    }
                });
            });
        }
    })).push((app().input_seq.load(Ordering::SeqCst), app().power_requests.current()));
}

fn begin_power(intent: Intent, with_bg: bool) -> Request<'static> {
    let a = app();
    let output = if with_bg { Output::Both } else { Output::Desk };
    let request = a.power_requests.begin(output, intent);
    // Suppress scheduled lighting as soon as an Off is requested.
    if intent == Intent::Off {
        request.for_output(Output::Desk).run(|| *a.main_power.lock().unwrap() = Some(false));
    }
    request
}

fn request_power(intent: Intent, with_bg: bool, persist: bool, fade_ms: u32) {
    let request = begin_power(intent, with_bg);
    let on = intent != Intent::Off;
    thread::spawn(move || show_lamp_state(request, set_power(request, on, with_bg, persist, fade_ms)));
}

fn set_power(request: Request<'static>, on: bool, with_bg: bool, persist: bool, fade_ms: u32) -> Option<State> {
    let a = app();
    let desk = request.for_output(Output::Desk);
    let back = request.for_output(Output::Back);
    let word = if on { "on" } else { "off" };
    if !on && with_bg {
        back.run(|| {
            a.flow.stop();
            a.album.lock().unwrap().stop();
        });
    }
    let call = |guard, method| a.lamp.power_call(guard, method, json!([word, "smooth", fade_ms]), persist);
    let mut results = vec![call(desk, "set_power").is_ok()];
    let back_applied = with_bg.then(|| call(back, "bg_set_power").is_ok());
    results.extend(back_applied);
    let r: Vec<_> = results.iter().map(|ok| if *ok { "ok" } else { "failed" }).collect();
    log(&format!("power {word}{}: {}", if with_bg { " (+backlight)" } else { "" }, r.join(", ")));
    let desk_applied = desk.run(|| {
        *a.main_power.lock().unwrap() = Some(on);
        if on {
            *a.circ_last.lock().unwrap() = (None, None);
        }
    }).is_some();
    if on && desk_applied {
        apply_circadian_for(desk);
    }
    let state = refresh_state(request);
    if on && with_bg && (back_applied == Some(true) || state.as_ref().is_some_and(|s| s.bg_power)) {
        restore_flow(back);
    }
    state
}

fn circadian_target(st: &Settings) -> (circadian::Target, u32) {
    let (h, m, s) = desktop::local_hms();
    let t = circadian::target_at(h as f64 * 60.0 + m as f64 + s as f64 / 60.0, &st.circadian);
    let bright = ((st.user_brightness.unwrap_or(100) as f64 * t.factor).round() as u32).max(1);
    (t, bright)
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

fn apply_circadian() {
    apply_circadian_for(app().power_requests.current());
}

fn apply_circadian_for(request: Request<'_>) {
    let a = app();
    let request = request.for_output(Output::Desk);
    let _worker = a.circadian_worker.lock().unwrap();
    let schedule = a.circadian_requests.current();
    let now = unix_now();
    let Some(st) = schedule.run(|| {
        let mut st = a.settings.lock().unwrap();
        if st.edit(true, move |s| s.circadian.expire_pause(now).then_some(())).is_some() {
            persist_settings(&st, Duration::ZERO);
        }
        st.clone()
    }) else { return };
    ui_do(show_circadian);
    if !st.circadian.active(now) || *a.main_power.lock().unwrap() == Some(false) || !a.lamp.configured() {
        return;
    }
    let (t, bright) = circadian_target(&st);
    let (last_ct, last_bright) = *a.circ_last.lock().unwrap();
    let guard = Some(detent::miio::Guard::Schedule(request, schedule));
    if last_ct.map_or(true, |ct| ct.abs_diff(t.ct) >= 50) {
        if a.lamp.call_guarded("set_ct_abx", json!([t.ct, "smooth", 4000]), 800, 2, guard).is_err() {
            return; // lamp offline; retried next minute
        }
        request.run(|| schedule.run(|| a.circ_last.lock().unwrap().0 = Some(t.ct)));
    }
    if st.circadian.dim && last_bright != Some(bright)
        && a.lamp.call_guarded("set_bright", json!([bright, "smooth", 4000]), 800, 2, guard).is_ok() {
        request.run(|| schedule.run(|| a.circ_last.lock().unwrap().1 = Some(bright)));
    }
}

/// Windows may end the process right after this; the "off" packets are sent
/// synchronously before it returns.
fn off_now(reason: &str) {
    let a = app();
    if a.session_ending.swap(true, Ordering::SeqCst) {
        return;
    }
    a.power_requests.next();
    if !a.settings.lock().unwrap().off_at_shutdown {
        log(&format!("{reason}: lamp left on (setting off)"));
        a.settings_writer.flush();
        return;
    }
    a.flow.stop();
    a.sync.stop();
    a.album.lock().unwrap().stop();
    let sent = a.lamp.off_now(true, FADE_OFF_MS); // whole lamp, backlight included
    log(&format!("{reason}: off {}", if sent { "sent" } else { "NOT sent (no recent contact with lamp)" }));
    a.settings_writer.flush();
}

fn on_hook(e: platform::Event) {
    let a = app();
    let st = settings();
    match e {
        platform::Event::SessionEnd => off_now("session end"),
        platform::Event::Suspend => {
            if !st.sleep_wake {
                a.power_requests.cancel_wake();
                log("suspend");
                return;
            }
            begin_power(Intent::Off, true);
            a.flow.stop();
            a.album.lock().unwrap().stop();
            ui_do(stop_sync);
            let sent = a.lamp.off_now(true, FADE_OFF_MS);
            log(&format!("suspend: off {}", if sent { "sent" } else { "NOT sent" }));
        }
        platform::Event::Resume => {
            log("resume");
            a.session_ending.store(false, Ordering::SeqCst);
            if st.sleep_wake {
                request_power(Intent::Wake, st.backlight_with_main, true, FADE_ON_MS);
            } else {
                thread::spawn(apply_circadian);
            }
        }
        platform::Event::Lock if st.lock_unlock => {
            request_power(Intent::Off, st.backlight_with_main, false, 300);
        }
        platform::Event::Lock => a.power_requests.cancel_wake(),
        platform::Event::Unlock if st.lock_unlock => {
            request_power(Intent::Wake, st.backlight_with_main, false, 300);
        }
        _ => {}
    }
}

/// Shows a state read in the background, unless the user is mid-change
fn show_lamp_state(request: Request<'static>, s: Option<State>) {
    if let Some(s) = s {
        ui_do(move |ui| {
            if app().last_input.lock().unwrap().elapsed() > Duration::from_secs(2) {
                request.run(|| apply_state(ui, &s));
            }
        });
    }
}

// --- the knob ----------------------------------------------------------------

fn on_knob(m: detent::protocol::Msg) {
    use detent::protocol::Msg;
    if let Some(change) = m.backlight_request() {
        if change == BacklightChange::default() {
            poll_state();
        } else {
            ui_do(move |ui| set_manual_backlight(ui, change));
        }
        return;
    }
    match m {
        Msg::LampState { changed, power, bright, ct, bg_power, bg_rgb } => {
            ui_do(move |ui| on_knob_lamp(ui, KnobLamp { changed, power, bright, ct, bg_power, bg_rgb }));
        }
        Msg::Hello { version, proto, .. } => {
            log(&format!("knob: firmware {version}, protocol {proto}"));
            if proto != detent::protocol::PROTO_VER {
                log(&format!("knob: protocol {proto} differs from Detent's {}; update one of them", detent::protocol::PROTO_VER));
            }
            ui_do(move |ui| {
                if ui.get_knob_up() {
                    let transport = if ui.get_knob_wired() { knob::Transport::Usb } else { knob::Transport::Bluetooth };
                    ui.set_knob_text(format!("{} · Firmware {version}", transport.label()).into());
                }
            });
        }
        Msg::Log(text) => log(&format!("knob says: {text}")),
        _ => {}
    }
}

struct KnobLamp {
    changed: u8,
    power: bool,
    bright: u8,
    ct: u16,
    bg_power: bool,
    bg_rgb: u32,
}

/// The knob changed the lamp itself (over Wi-Fi), and says what it changed. Treated like a change made in
/// the app: brightness becomes the user's brightness, a brightness or warmth change hands control back
/// from time of day, and a backlight change stops screen sync and colour flows.
fn on_knob_lamp(ui: &AppWindow, r: KnobLamp) {
    use detent::protocol::{CHANGED_BG_POWER, CHANGED_BG_RGB, CHANGED_BRIGHT, CHANGED_CT, CHANGED_POWER};
    let a = app();
    touched();
    let main_changed = r.changed & (CHANGED_BRIGHT | CHANGED_CT) != 0;
    let bg_changed = r.changed & (CHANGED_BG_POWER | CHANGED_BG_RGB) != 0;
    log(&format!(
        "knob set the lamp ({:#04x}): power {} bright {} ct {} bg {} {:06x}",
        r.changed, r.power, r.bright, r.ct, r.bg_power, r.bg_rgb
    ));

    if r.changed & CHANGED_POWER != 0 {
        a.power_requests.begin(Output::Desk, if r.power { Intent::On } else { Intent::Off });
    }
    if r.changed & CHANGED_BG_POWER != 0 {
        a.power_requests.begin(Output::Back, if r.bg_power { Intent::On } else { Intent::Off });
    }
    *a.main_power.lock().unwrap() = Some(r.power);
    if r.changed & CHANGED_BRIGHT != 0 {
        set_user_brightness(r.bright as u32, settings::SLIDER_SAVE_DELAY);
    }
    let take_manual_control = main_changed && a.settings.lock().unwrap().record_knob_takeover(unix_now());
    if take_manual_control {
        set_circadian_enabled(ui, false);
    }
    if bg_changed {
        stop_backlight_modes(ui);
    }

    ui.set_main_on(r.power);
    ui.set_main_bright(settings().user_brightness.unwrap_or(r.bright as u32) as f32);
    if !settings().circadian.active(unix_now()) && r.ct > 0 {
        ui.set_main_temp(r.ct as f32);
        ui.set_main_tint(kelvin_color(r.ct as u32));
    }
    ui.set_bg_on(r.bg_power);
    if !a.sync.running() && !a.flow.running() {
        show_bg_color(ui, r.bg_rgb);
    }
    poll_state();
}

// --- UI updates (UI thread) -----------------------------------------------------

#[cfg(windows)]
fn show_media(ui: &AppWindow, m: Option<media::Media>) {
    let update = {
        let mut album = app().album.lock().unwrap();
        match &m {
            Some(media) => album.update(media.playing, media.art_key, media.accent),
            None => album.update(false, None, 0),
        }
    };
    show_album_colour(ui, update);
    let Some(p) = app().popup.upgrade() else { return };
    thread_local! {
        static POPUP_ART: std::cell::RefCell<Option<std::sync::Arc<[u8]>>> = const { std::cell::RefCell::new(None) };
    }
    let art = m.as_ref().and_then(|m| m.art_rgba.clone());
    POPUP_ART.with_borrow_mut(|shown| {
        if media::same_popup_art(shown, &art) { return; }
        if let Some(px) = &art {
            let buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(px, media::ART_POPUP, media::ART_POPUP);
            p.set_art(slint::Image::from_rgba8(buf));
        } else {
            p.set_art(slint::Image::default());
        }
        p.set_has_art(art.is_some());
        *shown = art;
    });
    p.set_media_track(m.as_ref().map_or(0, |m| m.track_id as i32));
    popup::set_seek_timeline(&p, m.as_ref().and_then(|media| media.seek_range.map(|range| detent::popup_seek::Timeline {
        track_id: media.track_id, range, clock: media.clock,
    })), m.as_ref().and_then(|media| media.seek_readback));
    if let Some(m) = m {
        p.set_song(m.title.into());
        p.set_artist(if m.artist.is_empty() { m.source.into() } else { m.artist.into() });
        p.set_playing(m.playing);
    }
}

fn show_knob(ui: &AppWindow, transport: Option<knob::Transport>) {
    ui.set_knob_up(transport.is_some());
    ui.set_knob_wired(transport == Some(knob::Transport::Usb));
    ui.set_knob_text(transport.map_or("Not connected", knob::Transport::label).into());
    if let Some(p) = app().popup.upgrade() {
        p.set_knob_text(transport.map_or_else(|| "no knob".into(),
            |kind| format!("knob {}", kind.label())).into());
    }
}

#[cfg(windows)]
fn show_monitor(b: Option<u8>) {
    ui_do(move |_| {
        if let Some(p) = app().popup.upgrade() {
            p.set_has_screen(b.is_some());
            if let Some(b) = b {
                p.set_screen(b as f32);
            }
        }
    });
}

#[cfg(target_os = "macos")]
fn show_volume(volume: Option<(u8, bool)>) {
    let _ = app().popup.upgrade_in_event_loop(move |popup| {
        popup.set_has_volume(volume.is_some());
        if let Some((level, muted)) = volume {
            popup.set_volume(level.into());
            popup.set_volume_muted(muted);
        }
    });
}

fn show_mic(state: Option<detent::microphone::MicState>) {
    ui_do(move |_| {
        if let Some(p) = app().popup.upgrade() {
            let (endpoint, muted) = state.map_or_else(|| (String::new(), false), |mic| (mic.endpoint, mic.muted));
            p.set_mic_endpoint(endpoint.into());
            p.set_mic_muted(muted);
        }
    });
}

/// Pin the wired session before opening the picker. Validation and transfer run on a worker.
fn update_firmware() {
    let Some(generation) = companion::update_target() else {
        return ui_do(|ui| {
            ui.set_fw_result("Wait for the knob to connect.".into());
            ui.set_fw_busy(false);
        });
    };
    desktop::pick_firmware(move |path| match path {
        Some(path) => transfer_firmware(path, generation),
        None => ui_do(|ui| ui.set_fw_busy(false)),
    });
}

fn transfer_firmware(path: std::path::PathBuf, generation: u64) {
    use std::io::Read as _;
    let say = |t: String, busy: bool| ui_do(move |ui| {
        ui.set_fw_result(t.into());
        ui.set_fw_busy(busy);
    });
    let mut image = Vec::new();
    let result = std::fs::File::open(path)
        .and_then(|file| file.take(detent::fw::SLOT_SIZE as u64 + 1).read_to_end(&mut image));
    if let Err(e) = result {
        return say(format!("Couldn’t read the file: {e}"), false);
    }
    let info = match detent::fw::app_info(&image) {
        Ok(i) => i,
        Err(e) => return say(e, false),
    };
    let version = info.version;
    let last = std::sync::atomic::AtomicUsize::new(usize::MAX);
    let started = companion::update_firmware(image, generation, move |e| match e {
        knob::FwEvent::Preparing => say(format!("Preparing {version}… The knob is erasing its spare slot."), true),
        knob::FwEvent::Progress(a, b) => {
            let pct = a * 100 / b.max(1);
            if last.swap(pct, Ordering::Relaxed) != pct {
                say(format!("Sending {version}… {pct}%"), true);
            }
        }
        knob::FwEvent::Rebooting { acknowledged: true } => say("Transfer complete. Waiting to check the running firmware…".into(), true),
        knob::FwEvent::Rebooting { acknowledged: false } => {
            say("Transfer reply missing. Waiting to check the running firmware…".into(), true)
        }
        knob::FwEvent::Updated => say(format!("Updated to {version}"), false),
        knob::FwEvent::BuildConfirmed => say(format!("Running the selected build ({version})"), false),
        knob::FwEvent::RolledBack(previous) => say(format!("Possible rollback: the knob still reports {previous}"), false),
        knob::FwEvent::Unconfirmed(reason) => say(format!("Update unconfirmed: {reason}"), false),
        knob::FwEvent::Failed(text) => say(format!("Update failed: {text}"), false),
    });
    if !started {
        say("Wait for the knob to connect.".into(), false);
    }
}

fn app_mode_rows(rules: &[detent::apps::AppRule]) -> ModelRc<AppMode> {
    ModelRc::new(VecModel::from_iter(rules.iter().map(|rule| {
        let name = detent::apps::display_name(&rule.exe);
        let name = match name.to_ascii_lowercase().as_str() {
            "kicad" => "KiCad",
            "pcbnew" => "KiCad PCB Editor",
            "eeschema" => "KiCad Schematic Editor",
            _ => &name,
        };
        let mode = turn_mode_index(&rule.mode);
        let mode = if platform::supports_turn_mode(detent::apps::TURN_MODES[mode].code) { mode } else { 0 };
        AppMode {
            app: name.into(),
            exe: rule.exe.clone().into(),
            mode: mode as i32,
        }
    })))
}

fn show_turn_overrides(ui: &AppWindow, st: &Settings) {
    use detent::apps::{focus_for, override_mode, turn_mode_label};
    ui.set_turn_overrides(ModelRc::new(VecModel::from_iter(st.dial_modes.iter().filter_map(|(path, &mode)| {
        let (code, knob_mode) = override_mode(mode)?;
        if !platform::supports_turn_mode(code) { return None; }
        let (base, _) = focus_for(path, &st.app_modes);
        Some(TurnOverride { path: path.into(), base: turn_mode_label(base).into(), mode: knob_mode.into() })
    }))));
}

#[cfg(windows)]
fn show_mixer_pins(ui: &AppWindow, st: &Settings) {
    ui.set_mixer_pins(ModelRc::new(VecModel::from_iter(st.mixer_pins.iter().map(|pin| MixerPinRow {
        id: pin.id as i32, name: pin.name.as_str().into(),
    }))));
}

fn publish_rules(ui: &AppWindow, st: &Settings) {
    ui.set_app_modes(app_mode_rows(&st.app_modes));
    show_turn_overrides(ui, st);
    companion::set_rules(st.app_modes.clone());
}

fn apply_state(ui: &AppWindow, s: &State) {
    companion::set_lamp_state(s);
    let a = app();
    let st = settings();
    ui.set_main_on(s.power);
    ui.set_main_bright(st.user_brightness.unwrap_or(s.bright) as f32);
    if !st.circadian.active(unix_now()) && s.ct > 0 {
        ui.set_main_temp(s.ct as f32);
        ui.set_main_tint(kelvin_color(s.ct));
    }
    ui.set_bg_on(s.bg_power);
    ui.set_bg_bright(s.bg_bright as f32);
    if !a.sync.running() && !a.flow.running() && !a.album.lock().unwrap().running() {
        show_bg_color(ui, s.bg_rgb);
    }
    refresh_album_power(ui);
}

fn show_status(ui: &AppWindow) {
    let a = app();
    let online = a.lamp.online();
    let ip = a.settings.lock().unwrap().ip.clone();
    let configured = a.lamp.configured();
    let text = if !configured {
        "Add the lamp's IP address and token in Settings".to_string()
    } else {
        match online {
            Some(true) => format!("Connected to {ip}"),
            Some(false) => a.status_error.lock().unwrap().clone().unwrap_or_else(|| "Lamp not reachable".into()),
            None => "Connecting…".into(),
        }
    };
    let lamp_status = if ip.is_empty() {
        "Not configured".into()
    } else {
        let state = if !configured {
            "Setup incomplete"
        } else {
            match online {
                Some(true) => "Connected",
                Some(false) => "Offline",
                None => "Connecting…",
            }
        };
        format!("{ip} · {state}")
    };
    ui.set_lamp_status(lamp_status.into());
    ui.set_status_text(text.into());
    ui.set_status_kind(match online {
        Some(true) => 1,
        Some(false) => 2,
        None => 0,
    });
}

fn show_circadian(ui: &AppWindow) {
    let st = settings();
    let now = unix_now();
    ui.set_auto_active(st.circadian.enabled);
    ui.set_auto_resume(st.circadian.paused_until(now).map(desktop::local_time_label).unwrap_or_default().into());
    if st.circadian.active(now) {
        let (t, _) = circadian_target(&st);
        ui.set_main_temp(t.ct as f32);
        ui.set_main_tint(kelvin_color(t.ct));
    }
    show_curve(ui, &st.circadian);
}

fn show_curve(ui: &AppWindow, c: &settings::Circadian) {
    let colors: Vec<Color> = (0..96).map(|i| kelvin_color(circadian::target_at(i as f64 * 15.0 + 7.5, c).ct)).collect();
    let mut path = String::new();
    for i in 0..=96 {
        let m = i as f64 * 15.0;
        let y = 92.0 - circadian::target_at(m, c).factor * 80.0;
        path += &format!("{} {m} {y:.1} ", if i == 0 { "M" } else { "L" });
    }
    let (h, m, _) = desktop::local_hms();
    ui.set_curve_colors(ModelRc::new(VecModel::from(colors)));
    ui.set_curve_path(path.into());
    ui.set_now_frac((h as f32 * 60.0 + m as f32) / 1440.0);
}

fn show_settings(ui: &AppWindow) {
    let st = settings();
    let c = &st.circadian;
    ui.global::<SettingsStyle>().set_accent(color(st.knob_accent()));
    ui.set_prefs(Prefs {
        open_at_login: st.open_at_login,
        start_hidden: st.start_hidden,
        close_to_tray: st.close_to_tray,
        knob_colour: st.knob_colour_index() as i32,
        lyric_translations: st.lyric_translations,
        show_browser_media: st.show_browser_media,
        on_at_login: st.on_at_login,
        off_at_shutdown: st.off_at_shutdown,
        sleep_wake: st.sleep_wake,
        lock_unlock: st.lock_unlock,
        backlight_with_main: st.backlight_with_main,
        circ_enabled: c.enabled,
        circ_dim: c.dim,
        wake: c.wake.clone().into(),
        bed: c.bed.clone().into(),
        ip: st.ip.clone().into(),
        token: st.token.clone().into(),
    });
    ui.set_wind_down(c.wind_down as f32);
    ui.set_day_temp(c.day_temp as f32);
    ui.set_night_temp(c.night_temp as f32);
    ui.set_night_level(c.night_level as f32);
    ui.set_flow_speed(st.flow_speed as f32);
    ui.set_sync_smooth(st.sync_smoothing as f32);
    ui.set_sync_smooth_label(SMOOTH_LABELS[st.sync_smoothing.min(10) as usize].into());
    ui.set_ble_saved_id(st.ble_device_id.as_deref().unwrap_or_default().into());
    show_circadian(ui);

    tray::set_circadian_checked(c.enabled);
}

fn apply_autostart(ui: &AppWindow, enabled: bool) {
    let error = desktop::set_autostart(enabled).err().map_or_else(String::new, |error| {
        log(&format!("launch at login: {error}"));
        format!("Couldn’t update launch at login. {error}")
    });
    ui.set_login_error(error.into());
}

fn apply_loaded_settings(ui: &AppWindow) {
    let a = app();
    let st = settings();
    a.power_requests.next();
    *a.main_power.lock().unwrap() = None;
    *a.circ_last.lock().unwrap() = (None, None);
    a.lamp.configure(&st.ip, &st.token);
    a.flow.set_speed(st.flow_speed);
    a.sync.smoothing.store(st.sync_smoothing, Ordering::Relaxed);
    if desktop::is_installed() && !a.settings.lock().unwrap().recovering() {
        apply_autostart(ui, st.open_at_login);
    }
    companion::set_knob_accent(st.knob_accent());
    #[cfg(windows)]
    media::refresh();
    publish_rules(ui, &st);
    #[cfg(windows)]
    show_mixer_pins(ui, &st);
    #[cfg(windows)]
    companion::refresh_mixer();
    show_settings(ui);
    show_status(ui);
    if let Some(f) = &st.flow {
        ui.set_active_flow(f.name.clone().into());
        ui.set_mode(1);
    }
}

fn recover_settings(ui: &AppWindow, recovered: Settings) {
    let a = app();
    {
        let mut live = a.settings.lock().unwrap();
        let Some(changed) = live.recover(recovered) else { return };
        log(&format!("settings reloaded, lamp {}", live.ip));
        if changed {
            persist_settings(&live, Duration::ZERO);
        } else {
            ui.set_settings_save_error("".into());
        }
    }
    apply_loaded_settings(ui);
    let request = a.power_requests.current();
    thread::spawn(move || {
        let state = read_initial_state(request);
        show_lamp_state(request, state);
        apply_circadian_for(request);
    });
}

fn read_initial_state(request: Request<'static>) -> Option<State> {
    let state = refresh_state(request)?;
    if state.bg_power {
        restore_flow(request);
    }
    Some(state)
}

fn restore_flow(request: Request<'static>) {
    // Mode changes and flow restoration are both serialized on the UI thread.
    ui_do(move |ui| {
        request.for_output(Output::Back).run(|| {
            let a = app();
            a.flow.resume(&settings(), ui.get_mode() == 3 || a.sync.running());
        });
    });
}

fn show_bg_color(ui: &AppWindow, rgb: u32) {
    app().bg_rgb.store(rgb, Ordering::Relaxed);
    ui.set_bg_color(color(rgb));
    ui.set_bg_hex(hex6(rgb).into());
}

fn ensure_bg_on(ui: &AppWindow) {
    if ui.get_bg_on() {
        return;
    }
    ui.set_bg_on(true);
    let back = begin_back_power(true);
    thread::spawn(move || {
        let _ = app().lamp.power_call(back, "bg_set_power", json!(["on", "smooth", 300]), false);
    });
}

fn begin_back_power(on: bool) -> Request<'static> {
    app().power_requests.begin(Output::Back, if on { Intent::On } else { Intent::Off }).for_output(Output::Back)
}

fn stop_backlight_modes(ui: &AppWindow) {
    stop_album(ui);
    stop_sync(ui);
    stop_flow(ui);
}

fn set_bg_color(ui: &AppWindow, rgb: u32) {
    set_manual_backlight(ui, BacklightChange { power: (!ui.get_bg_on()).then_some(true), rgb: Some(rgb) });
}

fn set_manual_backlight(ui: &AppWindow, change: BacklightChange) {
    stop_backlight_modes(ui);
    send_manual_backlight(ui, change);
}

fn send_manual_backlight(ui: &AppWindow, change: BacklightChange) {
    touched();
    let request = if let Some(on) = change.power {
        ui.set_bg_on(on);
        begin_back_power(on)
    } else {
        app().power_requests.current().for_output(Output::Back)
    };
    if let Some(rgb) = change.rgb {
        show_bg_color(ui, rgb);
    }
    app().send_backlight.push_with(Write { change, request }, Write::merge);
}

fn refresh_manual_backlight() {
    let delay = app().backlight_readback.lock().unwrap().remaining(Instant::now());
    if delay.is_zero() {
        poll_state();
    } else {
        slint::Timer::single_shot(delay, refresh_manual_backlight);
    }
}

/// Five colours along a flow, for its preview tile
fn flow_item(name: &str, colors: &[u32]) -> FlowItem {
    let n = colors.len();
    let at = |p: f64| {
        let x = p * n as f64;
        let k = (x.floor() as usize).min(n - 1);
        color(flow::mix(colors[k], colors[(k + 1) % n], x - k as f64))
    };
    FlowItem { name: name.into(), c1: at(0.0), c2: at(0.25), c3: at(0.5), c4: at(0.75), c5: at(0.999) }
}

fn start_flow(ui: &AppWindow, name: &str) {
    let Some((name, colors)) = FLOWS.iter().find(|(n, _)| *n == name) else { return };
    stop_album(ui);
    stop_sync(ui);
    ui.set_mode(1);
    ui.set_active_flow((*name).into());
    let mid = flow::mix(colors[0], colors[colors.len() / 2], 0.5);
    ui.set_bg_color(color(mid));
    ensure_bg_on(ui);
    let st = update_settings(true, move |s| s.flow = Some(settings::Flow { name: name.to_string(), colors: colors.to_vec() }));
    app().flow.start(colors, st.flow_speed);
}

fn stop_flow(ui: &AppWindow) {
    ui.set_active_flow("".into());
    let a = app();
    a.flow.stop();
    let mut st = a.settings.lock().unwrap();
    if st.clear_flow() {
        persist_settings(&st, Duration::ZERO);
    }
}

fn start_sync(ui: &AppWindow) {
    let a = app();
    stop_album(ui);
    if a.sync.running() {
        return;
    }
    ui.set_mode(2);
    #[cfg(target_os = "macos")]
    if let Err(error) = platform::capture::preflight() {
        ui.set_sync_error(error.into());
        return;
    }
    ui.set_sync_error("".into());
    stop_flow(ui);
    ensure_bg_on(ui);
    a.sync.start(a.lamp.clone(), a.dry_run, |run, f| {
        ui_do(move |ui| {
            run.run(|| {
                ui.set_sync_color(color(f.rgb));
                ui.set_bg_color(color(f.rgb));
                ui.set_sync_hex(hex6(f.rgb).into());
                ui.set_sync_rate(format!("{} updates/s", f.rate).into());
            });
        });
    }, |run, error| {
        log(&format!("screen sync: {error}"));
        ui_do(move |ui| {
            if app().sync.is_current(&run) {
                stop_sync(ui);
                ui.set_sync_error(error.into());
            }
        });
    });
    ui.set_sync_running(true);
}

fn stop_sync(ui: &AppWindow) {
    let a = app();
    if !ui.get_sync_running() {
        return;
    }
    a.sync.stop();
    ui.set_sync_running(false);
    ui.set_sync_hex("not running".into());
    ui.set_sync_rate(SYNC_IDLE.into());
    show_bg_color(ui, a.bg_rgb.load(Ordering::Relaxed));
}

fn start_album(ui: &AppWindow) {
    stop_sync(ui);
    stop_flow(ui);
    ui.set_mode(3);
    refresh_album_power(ui);
}

fn stop_album(ui: &AppWindow) {
    app().album.lock().unwrap().stop();
    if ui.get_mode() == 3 {
        ui.set_mode(0);
    }
}

fn refresh_album_power(ui: &AppWindow) {
    if ui.get_mode() != 3 { return; }
    let mut album = app().album.lock().unwrap();
    if !ui.get_bg_on() {
        album.stop();
        return;
    }
    let update = album.start();
    drop(album);
    show_album_colour(ui, update);
}

fn show_album_colour(ui: &AppWindow, update: Option<(detent::capture_run::Run, u32)>) {
    if let Some((run, rgb)) = update {
        show_bg_color(ui, rgb);
        let sent = run.clone();
        app().lamp.send_album_colour(&run, rgb, move |success| {
            app().album.lock().unwrap().sent(&sent, success);
        });
    }
}

fn set_circadian_enabled(ui: &AppWindow, enabled: bool) {
    let a = app();
    let (schedule, (was_enabled, st)) = a.circadian_requests.next_with(|| {
        let mut st = a.settings.lock().unwrap();
        let was_enabled = st.circadian.enabled;
        st.edit(true, move |s| {
            s.circadian.set_enabled(enabled);
            Some(())
        });
        persist_settings(&st, Duration::ZERO);
        *a.circ_last.lock().unwrap() = (None, None);
        (was_enabled, st.clone())
    });
    show_settings(ui);
    thread::spawn(move || {
        // Turning time-of-day off: put the brightness back to what the user picked
        if was_enabled && !enabled {
            let power = a.power_requests.current().for_output(Output::Desk);
            if let Some(b) = st.user_brightness {
                let guard = Some(detent::miio::Guard::Schedule(power, schedule));
                if *a.main_power.lock().unwrap() != Some(false) {
                    let _ = a.lamp.call_guarded("set_bright", json!([b, "smooth", 1500]), 800, 2, guard);
                }
            }
        } else if enabled {
            apply_circadian();
        }
    });
}

fn toggle_circadian_pause(ui: &AppWindow) {
    let a = app();
    let now = unix_now();
    let (_, resume) = a.circadian_requests.next_with(|| {
        let mut st = a.settings.lock().unwrap();
        if !st.circadian.enabled { return false; }
        let resume = st.circadian.paused_until(now).is_some();
        st.edit(true, move |s| {
            if resume {
                s.circadian.pause_until = None;
            } else {
                s.circadian.pause(now, Duration::from_secs(3600));
            }
            Some(())
        });
        persist_settings(&st, Duration::ZERO);
        *a.circ_last.lock().unwrap() = (None, None);
        resume
    });
    show_circadian(ui);
    if resume { thread::spawn(apply_circadian); }
}

fn show_window(ui: &AppWindow) {
    let _ = ui.show();
    app().visible.store(true, Ordering::Relaxed);
    desktop::activate_main_window(ui);
    show_circadian(ui);
    if !app().sync.running() {
        poll_state();
    }
}

fn quit() {
    log("quit by user");
    app().sync.stop();
    app().flow.stop();
    let _ = slint::quit_event_loop();
}

// --- setup -------------------------------------------------------------------

fn test_lamp_settings(ip: String, token: String) {
    let a = app();
    let (miio, state) = match Lamp::test_connection(&ip, &token) {
        Ok(tested) => tested,
        Err(e) => {
            log(&format!("lamp setup test: {e}"));
            return ui_do(|ui| {
                ui.set_lamp_testing(false);
                let message = if cfg!(target_os = "macos") {
                    "Couldn’t connect to the lamp. Check the IP address and token. On macOS 15 or later, allow Detent in System Settings → Privacy & Security → Local Network."
                } else {
                    "Couldn’t connect to the lamp. Check the IP address and token."
                };
                ui.set_lamp_test(message.into());
            });
        }
    };

    // Commit the candidate only after its authenticated read. The settings
    // lock prevents any newer snapshot from being queued until this save ends.
    let saved = {
        let mut live = a.settings.lock().unwrap();
        let mut next = live.clone();
        next.ip.clone_from(&ip);
        next.token.clone_from(&token);
        next.user_brightness.get_or_insert(state.bright);
        if a.settings_writer.flush() {
            live.commit(next, settings::save)
        } else {
            Err(std::io::Error::other("A previous settings change is still waiting to be saved"))
        }
    };
    match saved {
        Ok(()) => ui_do(move |ui| {
            a.power_requests.next();
            a.lamp.use_tested_connection(&ip, &token, miio);
            *a.main_power.lock().unwrap() = Some(state.power);
            *a.circ_last.lock().unwrap() = (None, None);
            ui.set_lamp_testing(false);
            ui.set_lamp_editing(false);
            ui.set_lamp_draft_token("".into());
            ui.set_settings_save_error("".into());
            ui.set_lamp_test("Connected.".into());
            show_settings(ui);
            show_status(ui);
            apply_state(ui, &state);
        }),
        Err(e) => {
            log(&format!("couldn't save lamp settings: {e}"));
            ui_do(move |ui| {
                ui.set_lamp_testing(false);
                ui.set_lamp_test(format!("Connected, but couldn’t save the lamp settings. {e}").into());
            });
        }
    }
}

/// Background checks: the lamp every 30s (keeps the status honest, reconnects
/// after network hiccups, and keeps the handshake fresh so the instant "off"
/// at sign-out can be sent), time-of-day every minute, and the shown state
/// every 10s while the window is open.
fn scheduler() {
    thread::spawn(|| {
        let mut tick: u64 = 0;
        loop {
            thread::sleep(Duration::from_secs(1));
            tick += 1;
            let a = app();
            if a.session_ending.load(Ordering::SeqCst) {
                continue;
            }
            if tick % 30 == 0 {
                let recovering = a.settings.lock().unwrap().recovering();
                if recovering {
                    if let Ok(recovered) = settings::retry_load() {
                        ui_do(move |ui| recover_settings(ui, recovered));
                    }
                }
                if !a.lamp.streaming() && !a.visible.load(Ordering::Relaxed) {
                    // Keep the (hidden) window's copy current too: the popup shows it
                    let request = app().power_requests.current();
                    show_lamp_state(request, refresh_state(request));
                }
            }
            if tick % 60 == 0
                || a.settings.lock().unwrap().circadian.pause_until.is_some_and(|until| unix_now() >= until) {
                apply_circadian();
            }
            if tick % 10 == 0 && a.visible.load(Ordering::Relaxed) && !a.sync.running() && !a.lamp.streaming() {
                poll_state();
            }
        }
    });
}

fn main() {
    logging::rotate_log();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let at_login = args.iter().any(|a| a == "--hidden");
    log(&format!(
        "--- start v{}{} args={}",
        env!("CARGO_PKG_VERSION"),
        if at_login { " (at sign-in)" } else { "" },
        args.join(" ")
    ));
    log(&format!("logging to {}", logging::log_file().display()));

    match desktop::single_instance(|| {
        log("second launch, showing window");
        let _ = slint::invoke_from_event_loop(|| {
            if let Some(ui) = APP.get().and_then(|a| a.ui.upgrade()) {
                show_window(&ui);
            }
        });
    }) {
        Ok(true) => {}
        Ok(false) => {
            log("another instance is already running, exiting");
            return;
        }
        Err(error) => {
            log(&format!("single instance startup failed: {error}"));
            std::process::exit(1);
        }
    }

    let (st, err) = settings::load();
    log(&match &err {
        Some(e) => format!("settings: defaults ({e})"),
        None => format!("settings: loaded, lamp {}", if st.ip.is_empty() { "(no ip)" } else { &st.ip }),
    });

    #[cfg(all(windows, feature = "experimental-ble"))]
    let _ble_ui_apartment = knob_ble::Apartment::ui().map_err(|e| log(&format!("Bluetooth UI initialization: {e}")));
    #[cfg(target_os = "macos")]
    desktop::init();
    let ui = AppWindow::new().expect("couldn't create the window");
    let pop = Popup::new().expect("couldn't create the popup");
    #[cfg(target_os = "macos")]
    {
        ui.set_native_mac(true);
        pop.set_native_mac(true);
        if !desktop::is_installed() {
            ui.set_login_available(false);
        }
    }
    ui.set_version(env!("CARGO_PKG_VERSION").into());
    ui.set_swatches(ModelRc::new(VecModel::from(SWATCHES.iter().map(|c| color(*c)).collect::<Vec<_>>())));
    ui.set_flows(ModelRc::new(VecModel::from(FLOWS.iter().map(|(n, c)| flow_item(n, c)).collect::<Vec<_>>())));

    let lamp = Lamp::new(
        Box::new(|online, error| {
            match online {
                Some(true) => log("lamp online"),
                Some(false) => log(&format!("lamp offline: {}", error.as_deref().unwrap_or("?"))),
                None => {}
            }
            if let Some(a) = APP.get() {
                if error.is_some() || online != Some(false) {
                    *a.status_error.lock().unwrap() = error;
                }
            }
            ui_do(move |ui| {
                show_status(ui);
                if online == Some(true) {
                    refresh_album_power(ui);
                }
            });
        }),
        Box::new(|m| log(&m)),
    );

    let l = lamp.clone();
    let send_bright = Latest::new(move |v: u32| {
        let st = settings();
        let bright = if st.circadian.active(unix_now()) && st.circadian.dim { circadian_target(&st).1 } else { v };
        app().circ_last.lock().unwrap().1 = Some(bright);
        let _ = l.call("set_bright", json!([bright, "smooth", 200]));
    });
    let l = lamp.clone();
    let send_temp = Latest::new(move |k: u32| {
        let _ = l.call("set_ct_abx", json!([k, "smooth", 200]));
    });
    let l = lamp.clone();
    let send_bg_bright = Latest::new(move |v: u32| {
        let _ = l.call("bg_set_bright", json!([v, "smooth", 150]));
    });
    let l = lamp.clone();
    let send_backlight = Latest::new(move |edit: Write<'static>| {
        let request = edit.request;
        if let Err(err) = l.manual_backlight(edit) {
            if !matches!(err, detent::miio::Error::Superseded) {
                log(&format!("manual backlight: {err}"));
            }
        }
        if request.is_current() && app().backlight_readback.lock().unwrap().written(Instant::now()) {
            ui_do(|_| refresh_manual_backlight());
        }
    });

    let sync = ScreenSync::new(st.sync_smoothing);
    let flow = FlowPlayer::new(lamp.clone());
    let (on_at_login, start_hidden, backlight_with_main) = (st.on_at_login, st.start_hidden, st.backlight_with_main);
    let _ = APP.set(App {
        settings: Mutex::new(settings::Live::new(st, err.is_some())),
        settings_writer: settings::Writer::start(|result| {
            let message = result.err().map_or_else(String::new, |e| {
                log(&format!("couldn't save settings: {e}"));
                format!("Settings couldn’t be saved. {e}")
            });
            ui_do(move |ui| ui.set_settings_save_error(message.into()));
        }),
        lamp,
        flow,
        sync,
        album: Mutex::new(AlbumColour::default()),
        ui: ui.as_weak(),
        popup: pop.as_weak(),
        power_requests: PowerRequests::default(),
        circadian_requests: PowerRequests::default(),
        circadian_worker: Mutex::new(()),
        main_power: Mutex::new(None),
        circ_last: Mutex::new((None, None)),
        status_error: Mutex::new(None),
        session_ending: AtomicBool::new(false),
        visible: AtomicBool::new(false),
        input_seq: AtomicU64::new(0),
        last_input: Mutex::new(Instant::now() - Duration::from_secs(60)),
        bg_rgb: AtomicU32::new(0xffb340),
        send_bright,
        send_temp,
        send_bg_bright,
        send_backlight,
        backlight_readback: Mutex::new(Readback::default()),
        dry_run: std::env::var_os("LAMP_DRY_RUN").is_some(),
    });

    ui_callbacks::wire_callbacks(&ui);
    if let Some(error) = err {
        ui.set_settings_save_error(format!("Waiting to read the existing settings. {error}").into());
    }
    ui_callbacks::wire_popup(&pop, &ui);
    let tray = tray::create_tray();
    apply_loaded_settings(&ui);
    let startup_request = if at_login && on_at_login {
        begin_power(Intent::Wake, backlight_with_main)
    } else {
        app().power_requests.current()
    };
    hooks::start(on_hook);
    scheduler();
    companion::start(
        #[cfg(windows)]
        |m| ui_do(move |ui| show_media(ui, m)),
        |up| ui_do(move |ui| show_knob(ui, up)),
        on_knob,
        #[cfg(windows)]
        show_monitor,
        show_mic,
        |status| ui_do(move |ui| ui.set_ble_status(status.into())),
    );
    log(&format!(
        "window and tray created{}; lamp {}",
        if tray.is_some() { "" } else { " (NO tray)" },
        if app().lamp.configured() { format!("configured ({})", settings().ip) } else { "NOT configured".into() }
    ));

    thread::spawn(move || {
        let s = if at_login && on_at_login {
            set_power(startup_request, true, backlight_with_main, true, FADE_ON_MS)
        } else {
            read_initial_state(startup_request)
        };
        if let Some(s) = s {
            ui_do(move |ui| { startup_request.run(|| apply_state(ui, &s)); });
        }
        apply_circadian_for(startup_request);
    });

    if !(at_login && start_hidden) {
        show_window(&ui);
    }
    if let Err(e) = slint::run_event_loop_until_quit() {
        log(&format!("event loop error: {e}"));
    }
    app().settings_writer.flush();
    drop(tray);
}
