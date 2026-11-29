// Settings persisted as JSON in %APPDATA%\Detent\settings.json. Same format as Monitor Lamp (and its
// Electron predecessor); the old file is copied across once by `migrate_from`.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

#[cfg(windows)]
mod windows_save;

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase", default)]
pub struct Settings {
    pub ip: String,
    pub token: String,
    pub open_at_login: bool,
    pub start_hidden: bool,
    pub close_to_tray: bool,
    /// Index into KNOB_COLOURS, with Teal at index zero for older settings.
    pub knob_colour: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ble_device_id: Option<String>,
    pub lyric_translations: bool,
    pub show_browser_media: bool,
    pub on_at_login: bool,
    pub backlight_with_main: bool,
    pub off_at_shutdown: bool,
    pub sleep_wake: bool,
    pub lock_unlock: bool,
    /// Brightness the user picked; time-of-day dimming scales from this
    pub user_brightness: Option<u32>,
    pub flow_speed: u32,
    /// The running colour flow, resumed on restart
    pub flow: Option<Flow>,
    pub sync_smoothing: u32,
    pub circadian: Circadian,
    /// Programs where a knob turn scrolls or zooms instead of changing the volume
    pub app_modes: Vec<crate::apps::AppRule>,
    pub mixer_pins: Vec<crate::apps::MixerPin>,
    /// Manual dial choices keyed by normalized executable path. Auto removes the override.
    pub dial_modes: BTreeMap<String, u8>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Flow {
    pub name: String,
    pub colors: Vec<u32>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase", default)]
pub struct Circadian {
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pause_until: Option<u64>,
    pub wake: String,
    pub bed: String,
    pub wind_down: u32,
    pub day_temp: u32,
    pub night_temp: u32,
    pub dim: bool,
    pub night_level: u32,
}

pub const KNOB_COLOURS: [(&str, u32); 7] = [
    ("Teal", crate::protocol::DEFAULT_UI_ACCENT),
    ("Blue", 0x4c8dff),
    ("Violet", 0x9b7bff),
    ("Pink", 0xff6fa8),
    ("Lime", 0xa6e05a),
    ("Amber", 0xf2a93b),
    ("White", 0xe8e8e8),
];

impl Settings {
    pub fn knob_colour_index(&self) -> usize {
        if self.knob_colour < KNOB_COLOURS.len() { self.knob_colour } else { 0 }
    }

    pub fn knob_accent(&self) -> u32 {
        KNOB_COLOURS[self.knob_colour_index()].1
    }
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            ip: String::new(),
            token: String::new(),
            open_at_login: !cfg!(target_os = "macos"),
            start_hidden: true,
            close_to_tray: true,
            knob_colour: 0,
            ble_device_id: None,
            lyric_translations: true,
            show_browser_media: false,
            on_at_login: true,
            backlight_with_main: true,
            off_at_shutdown: true,
            sleep_wake: true,
            lock_unlock: false,
            user_brightness: None,
            flow_speed: 4,
            flow: None,
            sync_smoothing: 3,
            circadian: Circadian::default(),
            app_modes: crate::apps::default_rules(),
            mixer_pins: Vec::new(),
            dial_modes: BTreeMap::new(),
        }
    }
}

impl Default for Circadian {
    fn default() -> Self {
        Circadian {
            enabled: false,
            pause_until: None,
            wake: "07:30".into(),
            bed: "23:00".into(),
            wind_down: 180,
            day_temp: 5000,
            night_temp: 2700,
            dim: true,
            night_level: 40,
        }
    }
}

impl Circadian {
    pub fn paused_until(&self, now: u64) -> Option<u64> {
        self.pause_until.filter(|&until| self.enabled && until > now)
    }

    pub fn active(&self, now: u64) -> bool {
        self.enabled && self.paused_until(now).is_none()
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        self.pause_until = None;
    }

    pub fn pause(&mut self, now: u64, duration: Duration) {
        self.pause_until = self.enabled.then(|| now.saturating_add(duration.as_secs()));
    }

    pub fn expire_pause(&mut self, now: u64) -> bool {
        if self.pause_until.is_some_and(|until| now >= until) {
            self.pause_until = None;
            return true;
        }
        false
    }
}

#[cfg(target_os = "macos")]
pub fn dir() -> PathBuf {
    std::env::home_dir().expect("home directory unavailable").join("Library/Application Support/Detent")
}

#[cfg(not(target_os = "macos"))]
pub fn dir() -> PathBuf {
    PathBuf::from(std::env::var_os("APPDATA").unwrap_or_default()).join("Detent")
}

#[cfg(not(target_os = "macos"))]
/// Where Monitor Lamp (Detent's earlier name) kept its settings
pub fn old_file() -> PathBuf {
    PathBuf::from(std::env::var_os("APPDATA").unwrap_or_default()).join("Monitor Lamp").join("settings.json")
}

/// Copies `old` to `new` once: only when `new` doesn't exist yet and `old` does. Returns whether it copied.
pub fn migrate_from(old: &std::path::Path, new: &std::path::Path) -> std::io::Result<bool> {
    if file_present(new)? || replacement_backup(new)?.is_some() {
        return Ok(false);
    }
    #[cfg(windows)]
    let opened = windows_save::open_source(old);
    #[cfg(not(windows))]
    let opened = std::fs::File::open(old);
    let mut source = match opened {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound && !file_present(old)? => return Ok(false),
        Err(e) => return Err(e),
    };
    #[cfg(windows)]
    let protection = windows_save::Destination::from_source(&source)?;
    let mut bytes = Vec::new();
    source.read_to_end(&mut bytes)?;
    parse_json(&bytes)?;
    let dir = settings_parent(new);
    std::fs::create_dir_all(dir)?;
    #[cfg(windows)]
    let result = protection.migrate(dir, new, &bytes);
    #[cfg(not(windows))]
    let result = write_staged(dir, &bytes, |temp| publish_new(temp, new));
    match result {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Ok(false),
        Err(e) => Err(e),
    }
}

pub fn file() -> PathBuf {
    dir().join("settings.json")
}

/// The settings, plus why they fell back to defaults if they did
pub fn load() -> (Settings, Option<String>) {
    load_from(&file(), retry_load)
}

fn load_from(path: &Path, read: impl FnOnce() -> io::Result<Settings>) -> (Settings, Option<String>) {
    match read() {
        Ok(s) => (s, None),
        Err(e) if e.kind() == io::ErrorKind::NotFound
            && std::fs::symlink_metadata(path).is_err_and(|e| e.kind() == io::ErrorKind::NotFound) =>
        {
            (Settings::default(), None)
        }
        Err(e) => (Settings::default(), Some(format!("{}: {e}", path.display()))),
    }
}

pub fn retry_load() -> io::Result<Settings> {
    #[cfg(target_os = "macos")]
    return read_existing(&file());
    #[cfg(not(target_os = "macos"))]
    read_profile(&old_file(), &file())
}

#[cfg(any(not(target_os = "macos"), test))]
fn read_profile(old: &Path, path: &Path) -> io::Result<Settings> {
    migrate_from(old, path)
        .map_err(|e| io::Error::other(format!("Could not import {}: {e}", old.display())))?;
    read_existing(path)
}

pub fn read_existing(path: &Path) -> io::Result<Settings> {
    if !file_present(path)? {
        if let Some(backup) = replacement_backup(path)? {
            return restore_backup(&backup, path)
                .map_err(|e| io::Error::other(format!("Could not restore {}: {e}", backup.display())));
        }
    }
    read_json(path)
}

fn read_json(path: &Path) -> io::Result<Settings> {
    parse_json(&std::fs::read(path)?)
}

fn parse_json(bytes: &[u8]) -> io::Result<Settings> {
    serde_json::from_slice(bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

fn file_present(path: &Path) -> io::Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn settings_parent(path: &Path) -> &Path {
    path.parent().filter(|dir| !dir.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."))
}

fn replacement_backup(path: &Path) -> io::Result<Option<PathBuf>> {
    let entries = match std::fs::read_dir(settings_parent(path)) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut backup = None;
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let ids = name.to_str()
            .and_then(|name| name.strip_prefix(".detent-settings-"))
            .and_then(|name| name.strip_suffix(".bak"))
            .and_then(|name| name.split_once('-'));
        if ids.is_some_and(|(pid, id)| pid.parse::<u32>().is_ok() && id.parse::<u64>().is_ok()) {
            if backup.is_some() {
                return Err(io::Error::other("Multiple Detent settings backups need recovery"));
            }
            backup = Some(entry.path());
        }
    }
    Ok(backup)
}

fn restore_backup(backup: &Path, path: &Path) -> io::Result<Settings> {
    if !std::fs::symlink_metadata(backup)?.is_file() {
        return Err(io::Error::other("Settings backup must be a regular file"));
    }
    let settings = read_json(backup)?;
    publish_new(backup, path)?;
    Ok(settings)
}

fn publish_new(staged: &Path, path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    return windows_save::publish_new(staged, path);
    #[cfg(not(windows))]
    {
        std::fs::hard_link(staged, path)?;
        let _ = std::fs::remove_file(staged);
        Ok(())
    }
}

enum Edit {
    Change(Box<dyn FnOnce(&mut Settings) + Send>),
    KnobTakeover(u64),
}

#[derive(Default)]
struct Recovery {
    edits: Vec<Edit>,
    brightness: Option<u32>,
}

/// The working settings and the edits made while the disk copy is unavailable.
pub struct Live {
    settings: Settings,
    recovery: Option<Recovery>,
}

impl Live {
    pub fn new(settings: Settings, recovering: bool) -> Self {
        Self { settings, recovery: recovering.then(Recovery::default) }
    }

    pub fn recovering(&self) -> bool {
        self.recovery.is_some()
    }

    pub fn edit<R>(&mut self, remember: bool, change: impl Fn(&mut Settings) -> Option<R> + Send + 'static) -> Option<R> {
        let result = change(&mut self.settings)?;
        if let Some(recovery) = self.recovery.as_mut().filter(|_| remember) {
            recovery.edits.push(Edit::Change(Box::new(move |s| { change(s); })));
        }
        Some(result)
    }

    pub fn set_brightness(&mut self, brightness: u32) {
        self.settings.user_brightness = Some(brightness);
        if let Some(recovery) = &mut self.recovery {
            recovery.brightness = Some(brightness);
        }
    }

    /// Record a knob adjustment for recovery and return whether Auto is active now.
    pub fn record_knob_takeover(&mut self, now: u64) -> bool {
        if let Some(recovery) = &mut self.recovery {
            // Consecutive turns share the same schedule. Keep the latest time so
            // an adjustment after a pause expires can still take over.
            if let Some(Edit::KnobTakeover(previous)) = recovery.edits.last_mut() {
                *previous = (*previous).max(now);
            } else {
                recovery.edits.push(Edit::KnobTakeover(now));
            }
        }
        self.settings.circadian.active(now)
    }

    /// Keep the explicit mode change even if the saved flow is still unreadable.
    pub fn clear_flow(&mut self) -> bool {
        if self.settings.flow.is_none() && !self.recovering() {
            return false;
        }
        self.edit(true, |s| Some(s.flow = None));
        true
    }

    pub fn writable(&self) -> Option<&Settings> {
        self.recovery.is_none().then_some(&self.settings)
    }

    pub fn commit(&mut self, next: Settings, save: impl FnOnce(&Settings) -> io::Result<()>) -> io::Result<()> {
        if self.recovering() {
            return Err(io::Error::other("Waiting to read the existing settings"));
        }
        save(&next)?;
        self.settings = next;
        Ok(())
    }

    /// Returns whether the recovered settings have edits to save.
    pub fn recover(&mut self, mut original: Settings) -> Option<bool> {
        let recovery = self.recovery.take()?;
        let mut changed = recovery.brightness.is_some();
        for edit in recovery.edits {
            match edit {
                Edit::Change(change) => {
                    change(&mut original);
                    changed = true;
                }
                Edit::KnobTakeover(now) if original.circadian.active(now) => {
                    original.circadian.set_enabled(false);
                    changed = true;
                }
                Edit::KnobTakeover(_) => {}
            }
        }
        if let Some(brightness) = recovery.brightness {
            original.user_brightness = Some(brightness);
        }
        self.settings = original;
        Some(changed)
    }
}

impl std::ops::Deref for Live {
    type Target = Settings;

    fn deref(&self) -> &Settings {
        &self.settings
    }
}

pub fn save(s: &Settings) -> io::Result<()> {
    save_to(&file(), s)
}

fn save_to(path: &Path, s: &Settings) -> io::Result<()> {
    if !file_present(path)? {
        if let Some(backup) = replacement_backup(path)? {
            restore_backup(&backup, path)
                .map_err(|e| io::Error::other(format!("Could not restore {}: {e}", backup.display())))?;
        }
    }
    let bytes = serde_json::to_vec_pretty(s)?;
    let dir = settings_parent(path);
    std::fs::create_dir_all(dir)?;
    #[cfg(windows)]
    let destination = windows_save::Destination::inspect(path, dir)?;
    #[cfg(windows)]
    return write_staged(dir, &destination, &bytes, |temp| destination.replace(temp, path));
    #[cfg(not(windows))]
    write_staged(dir, &bytes, |temp| std::fs::rename(temp, path))
}

fn next_stage_path(dir: &Path) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    dir.join(format!(".detent-settings-{}-{id}.tmp", std::process::id()))
}

fn write_staged(
    dir: &Path,
    #[cfg(windows)] protection: &windows_save::Destination,
    bytes: &[u8],
    publish: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<()> {
    let (temp, mut file) = loop {
        let temp = next_stage_path(dir);
        #[cfg(windows)]
        let stage = protection.stage(&temp);
        #[cfg(not(windows))]
        let stage = {
            let mut options = std::fs::OpenOptions::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            options.write(true).create_new(true).open(&temp)
        };
        match stage {
            Ok(file) => break (temp, file),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    };
    let written = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    let result = written.and_then(|()| publish(&temp));
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

pub const SLIDER_SAVE_DELAY: Duration = Duration::from_millis(350);
const SAVE_RETRY_DELAY: Duration = Duration::from_secs(5);

#[derive(Default)]
struct Saves {
    pending: Option<(Instant, Settings)>,
    writing: bool,
    retrying: bool,
}

impl Saves {
    fn schedule(&mut self, snapshot: Settings, now: Instant, delay: Duration) {
        let due = match &self.pending {
            Some((due, _)) if !self.retrying && *due <= now => *due,
            _ => now + delay,
        };
        self.pending = Some((due, snapshot));
        self.retrying = false;
    }

    fn take_ready(&mut self, now: Instant) -> Option<Settings> {
        if self.pending.as_ref().is_some_and(|(due, _)| *due <= now) {
            self.pending.take().map(|(_, snapshot)| snapshot)
        } else {
            None
        }
    }

    fn finish(&mut self, snapshot: Settings, retry: bool, now: Instant) {
        self.writing = false;
        if self.pending.is_none() {
            self.retrying = retry;
            if retry {
                self.pending = Some((now + SAVE_RETRY_DELAY, snapshot));
            }
        }
    }
}

/// A single writer keeps saves ordered and coalesces slider movements.
pub struct Writer(Arc<(Mutex<Saves>, Condvar)>);

impl Writer {
    pub fn start(report: impl Fn(io::Result<()>) + Send + 'static) -> Self {
        let shared = Arc::new((Mutex::new(Saves::default()), Condvar::new()));
        let worker = shared.clone();
        std::thread::spawn(move || {
            let path = file();
            let (lock, changed) = &*worker;
            let mut saves = lock.lock().unwrap();
            loop {
                let now = Instant::now();
                if let Some(snapshot) = saves.take_ready(now) {
                    saves.writing = true;
                    let retrying = saves.retrying;
                    drop(saves);
                    let result = save_to(&path, &snapshot);
                    let retry = result.is_err();
                    if !retrying || !retry {
                        report(result);
                    }
                    saves = lock.lock().unwrap();
                    saves.finish(snapshot, retry, Instant::now());
                    changed.notify_all();
                } else if let Some((due, _)) = &saves.pending {
                    let wait = due.saturating_duration_since(now);
                    saves = changed.wait_timeout(saves, wait).unwrap().0;
                } else {
                    saves = changed.wait(saves).unwrap();
                }
            }
        });
        Self(shared)
    }

    pub fn schedule(&self, snapshot: Settings, delay: Duration) {
        let (lock, changed) = &*self.0;
        lock.lock().unwrap().schedule(snapshot, Instant::now(), delay);
        changed.notify_all();
    }

    /// Try a pending snapshot immediately, leaving any further retry to the worker.
    pub fn flush(&self) -> bool {
        let (lock, changed) = &*self.0;
        let mut saves = lock.lock().unwrap();
        if let Some((due, _)) = &mut saves.pending {
            *due = Instant::now();
            saves.retrying = false;
            changed.notify_all();
        }
        let saves = changed.wait_while(saves, |saves| {
            saves.writing || (saves.pending.is_some() && !saves.retrying)
        }).unwrap();
        saves.pending.is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scheduled_pause_persists_expires_once_and_respects_off() {
        let mut schedule: Circadian = serde_json::from_str(r#"{"enabled":true}"#).unwrap();
        assert!(schedule.active(100));
        schedule.pause(100, Duration::from_secs(3600));
        let mut schedule: Circadian = serde_json::from_str(&serde_json::to_string(&schedule).unwrap()).unwrap();
        assert_eq!(schedule.paused_until(3699), Some(3700));
        assert!(!schedule.active(3699));
        assert!(schedule.active(3700));
        assert!(schedule.expire_pause(3800));
        assert!(!schedule.expire_pause(3801));

        schedule.pause(4000, Duration::from_secs(3600));
        schedule.set_enabled(false);
        assert!(!schedule.active(8000));
        assert!(!schedule.expire_pause(8000));
        schedule.set_enabled(true);
        assert!(schedule.active(4001));
    }

    pub(super) fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("detent-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn replacement_keeps_only_the_new_settings_and_cleans_failed_staging() {
        let d = tmp("atomic");
        let path = d.join("settings.json");
        let mut settings = Settings { ip: "192.168.1.1".into(), ..Settings::default() };
        save_to(&path, &settings).unwrap();
        settings.ip = "192.168.1.2".into();
        save_to(&path, &settings).unwrap();
        let loaded: Settings = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(loaded.ip, settings.ip);

        let blocked = d.join("blocked");
        std::fs::create_dir(&blocked).unwrap();
        std::fs::write(blocked.join("old"), "original").unwrap();
        assert!(save_to(&blocked, &settings).is_err());
        assert_eq!(std::fs::read_to_string(blocked.join("old")).unwrap(), "original");
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 2);
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn slider_saves_coalesce_and_an_immediate_save_keeps_its_deadline() {
        let mut saves = Saves::default();
        let now = Instant::now();
        let next = now + Duration::from_millis(200);
        let brightness = |value| Settings { user_brightness: Some(value), ..Settings::default() };
        saves.schedule(brightness(20), now, SLIDER_SAVE_DELAY);
        saves.schedule(brightness(30), next, SLIDER_SAVE_DELAY);
        assert!(saves.take_ready(now + SLIDER_SAVE_DELAY).is_none());
        assert_eq!(saves.take_ready(next + SLIDER_SAVE_DELAY).unwrap().user_brightness, Some(30));
        saves.schedule(brightness(40), next, Duration::ZERO);
        saves.schedule(brightness(50), next, SLIDER_SAVE_DELAY);
        assert_eq!(saves.take_ready(next).unwrap().user_brightness, Some(50));
    }

    #[test]
    fn backup_retry_retains_the_snapshot_unless_a_newer_save_arrived() {
        let mut saves = Saves::default();
        let now = Instant::now();
        let brightness = |value| Settings { user_brightness: Some(value), ..Settings::default() };
        saves.finish(brightness(20), true, now);
        assert!(saves.take_ready(now).is_none());
        assert!(saves.retrying);
        let retry = saves.take_ready(now + SAVE_RETRY_DELAY).unwrap();
        assert_eq!(retry.user_brightness, Some(20));

        saves.schedule(brightness(30), now, Duration::ZERO);
        saves.finish(retry, true, now);
        assert!(!saves.retrying);
        assert_eq!(saves.take_ready(now).unwrap().user_brightness, Some(30));
    }

    #[test]
    fn first_run_is_writable_but_unreadable_settings_hold_edits_until_recovery() {
        let d = tmp("recovery");
        let path = d.join("settings.json");
        let legacy = d.join("legacy.json");
        let (settings, error) = load_from(&path, || read_profile(&legacy, &path));
        assert!(error.is_none());
        assert!(Live::new(settings, false).writable().is_some());

        std::fs::write(&path, "{").unwrap();
        let (settings, error) = load_from(&path, || read_profile(&legacy, &path));
        assert!(error.is_some());
        let mut live = Live::new(settings, true);
        live.set_brightness(20);
        live.set_brightness(36);
        live.edit(true, |s| Some(s.circadian.dim = false));
        live.edit(true, |s| {
            crate::apps::add_rule(&mut s.app_modes, r"C:\Tools\New.exe").unwrap().then_some(())
        });
        assert!(live.writable().is_none());
        assert!(live.commit(Settings::default(), |_| panic!("must wait for the original")).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{");

        let mut restored = Settings { token: "original".into(), start_hidden: false, ..Settings::default() };
        restored.circadian.night_level = 19;
        crate::apps::add_rule(&mut restored.app_modes, r"C:\Tools\Existing.exe").unwrap();
        save_to(&path, &restored).unwrap();
        assert_eq!(live.recover(read_existing(&path).unwrap()), Some(true));
        save_to(&path, live.writable().unwrap()).unwrap();
        let saved = read_existing(&path).unwrap();
        assert_eq!(saved.token, restored.token);
        assert_eq!(saved.start_hidden, restored.start_hidden);
        assert_eq!((saved.circadian.dim, saved.circadian.night_level), (false, 19));
        assert_eq!(saved.app_modes.len(), restored.app_modes.len() + 1);
        assert_eq!(saved.user_brightness, Some(36));
        assert_eq!(live.recover(restored), None);
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn knob_takeover_is_replayed_against_the_recovered_auto_setting() {
        let mut live = Live::new(Settings::default(), true);
        live.set_brightness(31);
        assert!(!live.record_knob_takeover(100));
        let mut original = Settings { token: "original".into(), ..Settings::default() };
        original.circadian.enabled = true;
        assert_eq!(live.recover(original), Some(true));
        assert!(!live.circadian.enabled);
        assert_eq!(live.user_brightness, Some(31));
        assert_eq!(live.token, "original");
    }

    #[test]
    fn recovery_uses_the_takeover_time_and_keeps_later_explicit_auto_edits() {
        let mut original = Settings::default();
        original.circadian.enabled = true;
        original.circadian.pause_until = Some(110);
        let mut live = Live::new(Settings::default(), true);
        live.record_knob_takeover(100);
        assert_eq!(live.recover(original.clone()), Some(false));
        assert_eq!(live.circadian.pause_until, Some(110));

        let mut live = Live::new(Settings::default(), true);
        live.record_knob_takeover(100);
        live.record_knob_takeover(120);
        assert_eq!(live.recover(original.clone()), Some(true));
        assert!(!live.circadian.enabled);

        let mut live = Live::new(Settings::default(), true);
        live.record_knob_takeover(120);
        live.edit(true, |s| Some(s.circadian.set_enabled(true)));
        assert_eq!(live.recover(original), Some(true));
        assert!(live.circadian.enabled);
    }

    #[test]
    fn replacement_backup_blocks_migration_and_saves_until_restored() {
        let dir = tmp("backup-recovery");
        let path = dir.join("settings.json");
        let backup = dir.join(".detent-settings-100-2.bak");
        let legacy = dir.join("legacy.json");
        std::fs::write(&legacy, r#"{"token":"legacy"}"#).unwrap();
        std::fs::write(&backup, "{").unwrap();

        assert!(!migrate_from(&legacy, &path).unwrap());
        let (settings, error) = load_from(&path, || read_profile(&legacy, &path));
        assert!(error.is_some());
        let mut live = Live::new(settings, true);
        live.set_brightness(42);
        assert!(live.writable().is_none());
        assert!(save_to(&path, &Settings::default()).is_err());
        assert!(!path.exists());

        std::fs::write(&backup, serde_json::to_vec(&Settings {
            token: "original".into(), ..Settings::default()
        }).unwrap()).unwrap();
        assert_eq!(live.recover(read_existing(&path).unwrap()), Some(true));
        assert!(!backup.exists());
        assert_eq!(read_existing(&path).unwrap().token, "original");
        save_to(&path, live.writable().unwrap()).unwrap();
        assert_eq!(read_existing(&path).unwrap().user_brightness, Some(42));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn running_save_restores_a_backup_before_replacing_it() {
        let dir = tmp("save-backup-recovery");
        let path = dir.join("settings.json");
        let backup = dir.join(".detent-settings-100-2.bak");
        let mut snapshot = Settings { token: "original".into(), ..Settings::default() };
        save_to(&path, &snapshot).unwrap();
        std::fs::rename(&path, &backup).unwrap();

        snapshot.user_brightness = Some(42);
        save_to(&path, &snapshot).unwrap();
        let saved = read_existing(&path).unwrap();
        assert_eq!(saved.token, "original");
        assert_eq!(saved.user_brightness, Some(42));
        assert!(!backup.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn failed_legacy_import_holds_brightness_until_the_profile_is_readable() {
        let dir = tmp("migration-recovery");
        let old = dir.join("Monitor Lamp").join("settings.json");
        let path = dir.join("Detent").join("settings.json");
        std::fs::create_dir_all(&old).unwrap();
        let (settings, error) = load_from(&path, || read_profile(&old, &path));
        assert!(error.is_some());
        let mut live = Live::new(settings, true);
        live.set_brightness(45);
        assert!(live.writable().is_none());
        assert!(!path.exists());

        std::fs::remove_dir(&old).unwrap();
        std::fs::write(&old, r#"{"token":"legacy"}"#).unwrap();
        assert_eq!(live.recover(read_profile(&old, &path).unwrap()), Some(true));
        save_to(&path, live.writable().unwrap()).unwrap();
        let saved = read_existing(&path).unwrap();
        assert_eq!(saved.token, "legacy");
        assert_eq!(saved.user_brightness, Some(45));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn migration_publishes_only_a_complete_legacy_profile_and_runs_once() {
        let dir = tmp("migration-staging");
        let old = dir.join("legacy.json");
        let new = dir.join("Detent").join("settings.json");
        std::fs::write(&old, "{").unwrap();
        assert!(migrate_from(&old, &new).is_err());
        assert!(!new.exists());

        let original = r#"{"token":"original","futureSetting":true}"#;
        std::fs::write(&old, original).unwrap();
        assert!(migrate_from(&old, &new).unwrap());
        assert_eq!(std::fs::read_to_string(&new).unwrap(), original);
        assert_eq!(std::fs::read_dir(new.parent().unwrap()).unwrap().count(), 1);
        std::fs::write(&old, "{\"ip\":\"changed\"}").unwrap();
        assert!(!migrate_from(&old, &new).unwrap());
        assert_eq!(std::fs::read_to_string(&new).unwrap(), original);

        // An old settings file without appModes gets the default rules
        assert_eq!(read_existing(&new).unwrap().app_modes, crate::apps::default_rules());

        let none_old = dir.join("nope.json");
        let none_new = dir.join("x").join("settings.json");
        assert!(!migrate_from(&none_old, &none_new).unwrap());
        assert!(!none_new.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
