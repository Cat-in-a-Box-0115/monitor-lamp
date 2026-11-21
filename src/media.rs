// Now playing from Windows' media controls (SMTC): Melodia, browsers (YouTube), Spotify and anything else that
// publishes a media session. Event-driven, with a 1 s resync while playing.

use std::sync::{mpsc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use windows::Foundation::TypedEventHandler;
use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession as Session, GlobalSystemMediaTransportControlsSessionManager as Manager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus as Status,
};
use windows::Media::MediaPlaybackType;
use windows::Storage::Streams::DataReader;
use windows::Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED};

/// Cover sizes: square, for the popup (42 px at 2x) and for the knob
pub const ART_POPUP: u32 = 84;
pub const ART_KNOB: u32 = 180;

#[derive(Clone, Debug)]
pub struct Media {
    pub playing: bool,
    pub title: String,
    pub artist: String,
    pub source: String,
    pub can_seek: bool,
    pub track_id: u32,
    pub accent: u32,
    pub background: Option<std::sync::Arc<[u8]>>,
    pub pos_ms: u32,
    pub dur_ms: u32,
    /// When pos_ms was true; while playing, the position now is pos_ms + at.elapsed()
    pub at: Instant,
    /// Changes whenever the track or its cover changes (0 = no cover)
    pub art_id: u32,
    pub art_rgba: Option<Vec<u8>>,
    pub art_rgb565: Option<Vec<u8>>,
}

impl Media {
    pub fn pos_now(&self) -> u32 {
        if self.playing {
            let p = self.pos_ms as u64 + self.at.elapsed().as_millis() as u64;
            p.min(if self.dur_ms > 0 { self.dur_ms as u64 } else { u64::MAX }).min(u32::MAX as u64) as u32
        } else {
            self.pos_ms
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum MediaKey {
    PlayPause,
    Next,
    Prev,
}

#[derive(Clone)]
struct SelectedTrack {
    session: Session,
    id: u32,
    title: String,
    artist: String,
    duration_ms: u32,
}

static SELECTED: Mutex<Option<SelectedTrack>> = Mutex::new(None);

enum MediaCommand {
    Key(MediaKey, Option<u32>),
    Seek(u32, u32),
}

static COMMANDS: OnceLock<mpsc::SyncSender<MediaCommand>> = OnceLock::new();

#[derive(Clone, Copy, PartialEq, Eq)]
enum SourceKind { Music, Browser, Other }

fn source_info(id: &str) -> (SourceKind, String) {
    let key = id.to_ascii_lowercase();
    let apps = [
        ("youtube music", "YouTube Music"), ("youtubemusic", "YouTube Music"),
        ("applemusic", "Apple Music"), ("apple music", "Apple Music"),
        ("spotify", "Spotify"), ("melodia", "Melodia"),
        ("foobar2000", "foobar2000"), ("aimp", "AIMP"),
    ];
    if let Some((_, name)) = apps.iter().find(|(token, _)| key.contains(token)) {
        return (SourceKind::Music, (*name).into());
    }
    let browsers = [
        ("msedge", "Edge"), ("microsoftedge", "Edge"), ("chrome", "Chrome"),
        ("chromium", "Chromium"), ("firefox", "Firefox"), ("brave", "Brave"),
        ("zen", "Zen"), ("vivaldi", "Vivaldi"), ("opera", "Opera"),
    ];
    if let Some((_, name)) = browsers.iter().find(|(token, _)| key.contains(token)) {
        return (SourceKind::Browser, (*name).into());
    }
    let file = id.rsplit(['\\', '/']).next().unwrap_or("");
    let name = file.split(['!', '_']).next().unwrap_or("");
    let name = detent::apps::display_name(name);
    (SourceKind::Other, if name.is_empty() { "Media".into() } else { name })
}

fn allow_media(id: &str, name: &str, kind: SourceKind, video: bool, artist: &str, dur_ms: u32,
               prefs: &detent::settings::Settings) -> bool {
    if video { return false; }
    if kind == SourceKind::Music { return true; }
    let allowed = prefs.media_allow_list.iter()
        .any(|entry| entry.eq_ignore_ascii_case(id) || entry.eq_ignore_ascii_case(name));
    if kind != SourceKind::Browser || allowed { return true; }
    prefs.show_browser_media && !artist.trim().is_empty() && (90_000..=1_200_000).contains(&dur_ms)
}

fn fnv(h: u32, bytes: &[u8]) -> u32 {
    bytes.iter().fold(h, |h, b| (h ^ *b as u32).wrapping_mul(16_777_619))
}

/// The cover, center-cropped square: (RGBA at ART_POPUP, RGB565 LE at ART_KNOB)
struct CoverArt { small: Vec<u8>, sharp: Vec<u8>, background: std::sync::Arc<[u8]>, accent: u32 }

fn rgb565(pixels: &image::RgbImage) -> Vec<u8> {
    let mut out = Vec::with_capacity(pixels.as_raw().len() / 3 * 2);
    for p in pixels.pixels() {
        let v = ((p[0] as u16 >> 3) << 11) | ((p[1] as u16 >> 2) << 5) | (p[2] as u16 >> 3);
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

fn decode_art(bytes: &[u8]) -> Option<CoverArt> {
    let img = image::load_from_memory(bytes).ok()?;
    let side = img.width().min(img.height());
    let sq = img.crop_imm((img.width() - side) / 2, (img.height() - side) / 2, side, side);
    let small = sq.resize_exact(ART_POPUP, ART_POPUP, image::imageops::FilterType::Triangle).to_rgba8().into_raw();
    let big = sq.resize_exact(ART_KNOB, ART_KNOB, image::imageops::FilterType::Triangle).to_rgb8();
    let low = sq.resize_exact(24, 24, image::imageops::FilterType::Triangle).to_rgb8();
    let accent = low.pixels().filter_map(|p| {
        let min = *p.0.iter().min()?;
        let max = *p.0.iter().max()?;
        (max >= 130 && max <= 245 && max - min >= 55)
            .then_some((max - min, u32::from_be_bytes([0, p[0], p[1], p[2]])))
    }).max_by_key(|(score, _)| *score).map_or(0xe0a126, |(_, color)| color);
    let edge = u32::from(detent::protocol::MEDIA_BACKGROUND_EDGE);
    let mut background = image::imageops::resize(&low, edge, edge, image::imageops::FilterType::Triangle);
    for p in background.as_mut() { *p = (u16::from(*p) * 35 / 100) as u8; }
    Some(CoverArt { small, sharp: rgb565(&big), background: rgb565(&background).into(), accent })
}

fn read_thumbnail(props: &windows::Media::Control::GlobalSystemMediaTransportControlsSessionMediaProperties) -> Option<Vec<u8>> {
    let stream = props.Thumbnail().ok()?.OpenReadAsync().ok()?.get().ok()?;
    let size = stream.Size().ok()? as u32;
    if size == 0 || size > 8 << 20 {
        return None;
    }
    let reader = DataReader::CreateDataReader(&stream).ok()?;
    reader.LoadAsync(size).ok()?.get().ok()?;
    let mut buf = vec![0u8; size as usize];
    reader.ReadBytes(&mut buf).ok()?;
    Some(buf)
}

/// 100 ns ticks since 1601, now
fn now_ticks() -> i64 {
    let d = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    (d.as_nanos() / 100) as i64 + 116_444_736_000_000_000
}

/// Everything except the cover, which is only read when the track changes
fn read_basic(s: &Session, prefs: &detent::settings::Settings) -> Option<(bool, String, String, String, u32, u32, bool)> {
    let props = s.TryGetMediaPropertiesAsync().ok()?.get().ok()?;
    let title = props.Title().map(|t| t.to_string()).unwrap_or_default();
    let artist = props.Artist().map(|t| t.to_string()).unwrap_or_default();
    if title.is_empty() {
        return None;
    }
    let playback = s.GetPlaybackInfo().ok();
    let playing = playback.as_ref().and_then(|p| p.PlaybackStatus().ok()) == Some(Status::Playing);
    let can_seek = playback.as_ref().and_then(|p| p.Controls().and_then(|c| c.IsPlaybackPositionEnabled()).ok()) == Some(true);
    let video = props.PlaybackType().and_then(|p| p.Value()).ok() == Some(MediaPlaybackType::Video)
        || playback.as_ref().and_then(|p| p.PlaybackType().and_then(|p| p.Value()).ok()) == Some(MediaPlaybackType::Video);
    let (mut pos_ms, mut dur_ms) = (0u32, 0u32);
    if let Ok(t) = s.GetTimelineProperties() {
        let pos = t.Position().map(|d| d.Duration).unwrap_or(0);
        let end = t.EndTime().map(|d| d.Duration).unwrap_or(0);
        let start = t.StartTime().map(|d| d.Duration).unwrap_or(0);
        let mut pos = pos - start;
        // The session reports the position as of LastUpdatedTime; move it on to now while playing
        if playing {
            if let Ok(u) = t.LastUpdatedTime() {
                let since = now_ticks() - u.UniversalTime;
                if since > 0 && since < 6 * 3600 * 10_000_000 {
                    pos += since;
                }
            }
        }
        dur_ms = ((end - start).max(0) / 10_000) as u32;
        pos_ms = (pos.max(0) / 10_000) as u32;
        if dur_ms > 0 {
            pos_ms = pos_ms.min(dur_ms);
        }
    }
    let id = s.SourceAppUserModelId().map(|id| id.to_string()).unwrap_or_default();
    let (kind, source) = source_info(&id);
    allow_media(&id, &source, kind, video, &artist, dur_ms, prefs)
        .then_some((playing, title, artist, source, pos_ms, dur_ms, can_seek))
}

/// An event handler that only wakes the watcher
fn wake<A>(tx: mpsc::Sender<()>) -> impl FnMut(&Option<Session>, &Option<A>) -> windows::core::Result<()> + Send + 'static {
    move |_, _| {
        let _ = tx.send(());
        Ok(())
    }
}

/// Watches the current media session on its own thread; `on_change` gets every change (None = nothing playing).
pub fn start(on_change: impl Fn(Option<Media>) + Send + 'static) {
    start_commands();
    thread::spawn(move || {
        unsafe {
            let _ = RoInitialize(RO_INIT_MULTITHREADED);
        }
        let mgr = loop {
            match Manager::RequestAsync().and_then(|op| op.get()) {
                Ok(m) => break m,
                Err(e) => {
                    crate::winutil::log(&format!("media: no session manager ({e}), retrying"));
                    thread::sleep(Duration::from_secs(30));
                }
            }
        };
        let (tx, rx) = mpsc::channel::<()>();
        let t = tx.clone();
        let _ = mgr.CurrentSessionChanged(&TypedEventHandler::new(move |_, _| {
            let _ = t.send(());
            Ok(())
        }));
        let t = tx.clone();
        let _ = mgr.SessionsChanged(&TypedEventHandler::new(move |_, _| {
            let _ = t.send(());
            Ok(())
        }));

        let mut session: Option<Session> = None;
        let mut tokens = None;
        let mut last: Option<Media> = None;
        let mut delivered: Option<Media> = None;
        let mut sent_none = false;
        let mut track_id = 0u32;
        loop {
            let prefs = crate::settings();
            let current = mgr.GetCurrentSession().ok();
            let mut chosen = current.clone().and_then(|s| read_basic(&s, &prefs).map(|basic| (s, basic)));
            if !chosen.as_ref().is_some_and(|(_, basic)| basic.0) {
                if let Ok(sessions) = mgr.GetSessions() {
                    for candidate in sessions {
                        if current.as_ref() == Some(&candidate) { continue; }
                        if let Some(basic) = read_basic(&candidate, &prefs) {
                            if basic.0 || chosen.is_none() {
                                let playing = basic.0;
                                chosen = Some((candidate, basic));
                                if playing { break; }
                            }
                        }
                    }
                }
            }
            let (cur, basic) = chosen.map_or((None, None), |(s, b)| (Some(s), Some(b)));
            let source_changed = cur != session;
            if source_changed {
                if let (Some(s), Some((a, b, c))) = (&session, tokens.take()) {
                    let _ = s.RemoveMediaPropertiesChanged(a);
                    let _ = s.RemovePlaybackInfoChanged(b);
                    let _ = s.RemoveTimelinePropertiesChanged(c);
                }
                if let Some(s) = &cur {
                    let a = s.MediaPropertiesChanged(&TypedEventHandler::new(wake(tx.clone())));
                    let b = s.PlaybackInfoChanged(&TypedEventHandler::new(wake(tx.clone())));
                    let c = s.TimelinePropertiesChanged(&TypedEventHandler::new(wake(tx.clone())));
                    if let (Ok(a), Ok(b), Ok(c)) = (a, b, c) {
                        tokens = Some((a, b, c));
                    }
                }
                session = cur;
            }

            match basic {
                None => {
                    if !sent_none {
                        *SELECTED.lock().unwrap() = None;
                        last = None;
                        delivered = None;
                        sent_none = true;
                        on_change(None);
                    }
                }
                Some((playing, title, artist, source, pos_ms, dur_ms, can_seek)) => {
                    let same_track = !source_changed && last.as_ref().is_some_and(|l| {
                        l.title == title && l.artist == artist
                            && (l.dur_ms == 0 || dur_ms == 0 || l.dur_ms.abs_diff(dur_ms) <= 3_000)
                    });
                    if !same_track {
                        track_id = track_id.wrapping_add(1).max(1);
                        *SELECTED.lock().unwrap() = session.clone().map(|session| SelectedTrack {
                            session, id: track_id, title: title.clone(), artist: artist.clone(), duration_ms: dur_ms,
                        });
                    } else if dur_ms != 0 {
                        if let Some(track) = SELECTED.lock().unwrap().as_mut() {
                            track.duration_ms = dur_ms;
                        }
                    }
                    // Reuse the cover for the same track, unless it had none yet (browsers often publish
                    // the cover a moment after the title)
                    let (art_id, art_rgba, art_rgb565, background, accent) = if same_track && last.as_ref().is_some_and(|l| l.art_id != 0) {
                        let l = last.as_ref().unwrap();
                        (l.art_id, l.art_rgba.clone(), l.art_rgb565.clone(), l.background.clone(), l.accent)
                    } else {
                        let props = session.as_ref().and_then(|s| s.TryGetMediaPropertiesAsync().ok()?.get().ok());
                        let thumb = props.as_ref().and_then(read_thumbnail);
                        let art = thumb.as_deref().and_then(decode_art);
                        let id = fnv(fnv(2_166_136_261, title.as_bytes()), artist.as_bytes());
                        match art {
                            Some(a) => (fnv(id, &a.sharp).max(1), Some(a.small), Some(a.sharp), Some(a.background), a.accent),
                            None => (0, None, None, None, 0xe0a126),
                        }
                    };
                    let m = Media { playing, title, artist, source, can_seek, track_id, accent, background, pos_ms, dur_ms, at: Instant::now(), art_id, art_rgba, art_rgb565 };
                    // Report real changes only: state, track, cover, or the position jumping (a seek).
                    // Compared with what was last *reported*, so small seeks add up and get reported too.
                    let changed = match &delivered {
                        None => true,
                        Some(l) => {
                            l.playing != m.playing
                                || !same_track
                                || l.art_id != m.art_id
                                || l.can_seek != m.can_seek
                                || l.dur_ms != m.dur_ms
                                || (l.pos_now() as i64 - m.pos_ms as i64).abs() > 1500
                        }
                    };
                    sent_none = false;
                    if changed {
                        delivered = Some(m.clone());
                        on_change(Some(m.clone()));
                    }
                    last = Some(m);
                }
            }

            // Wait for an event; while playing, re-check every second (covers that arrive late, seeks
            // some players don't announce)
            let _ = rx.recv_timeout(Duration::from_secs(1));
            while rx.try_recv().is_ok() {}
        }
    });
}

/// Sends a media key to the current session (play/pause, next, previous), off the calling thread
pub fn key(k: MediaKey) {
    key_for(k, None);
}

pub fn key_for(k: MediaKey, expected_track: Option<u32>) {
    queue_command(MediaCommand::Key(k, expected_track));
}

pub fn seek(position_ms: u32, expected_track: u32) {
    queue_command(MediaCommand::Seek(position_ms, expected_track));
}

fn queue_command(command: MediaCommand) {
    if let Some(tx) = COMMANDS.get() {
        let _ = tx.try_send(command);
    }
}

fn start_commands() {
    COMMANDS.get_or_init(|| {
        let (tx, rx) = mpsc::sync_channel(16);
        thread::spawn(move || {
            unsafe { let _ = RoInitialize(RO_INIT_MULTITHREADED); }
            while let Ok(command) = rx.recv() {
                dispatch_command(command);
            }
        });
        tx
    });
}

fn dispatch_command(command: MediaCommand) {
    let expected = match command {
        MediaCommand::Key(_, expected) => expected,
        MediaCommand::Seek(_, id) => Some(id),
    };
    let Some(track) = SELECTED.lock().unwrap().clone() else { return };
    if expected.is_some_and(|id| id != track.id) { return; }
    let s = &track.session;
    if expected.is_some() {
        let Ok(props) = s.TryGetMediaPropertiesAsync().and_then(|op| op.get()) else { return };
        if props.Title().map(|t| t.to_string()).as_deref() != Ok(&track.title)
            || props.Artist().map(|a| a.to_string()).unwrap_or_default() != track.artist
        {
            return;
        }
    }
    let mut target = None;
    if let MediaCommand::Seek(position_ms, _) = command {
        let Ok(t) = s.GetTimelineProperties() else { return };
        let (Ok(start), Ok(end)) = (t.StartTime(), t.EndTime()) else { return };
        let span = end.Duration.saturating_sub(start.Duration);
        if span <= 0 || (track.duration_ms != 0 &&
            u64::from(track.duration_ms).abs_diff(span as u64 / 10_000) > 3_000)
        {
            return;
        }
        target = Some(start.Duration.saturating_add(i64::from(position_ms) * 10_000).min(end.Duration));
    }
    let selected = SELECTED.lock().unwrap();
    if !selected.as_ref().is_some_and(|current| current.id == track.id) { return; }
    let operation = match command {
        MediaCommand::Key(MediaKey::PlayPause, _) => s.TryTogglePlayPauseAsync(),
        MediaCommand::Key(MediaKey::Next, _) => s.TrySkipNextAsync(),
        MediaCommand::Key(MediaKey::Prev, _) => s.TrySkipPreviousAsync(),
        MediaCommand::Seek(_, _) => s.TryChangePlaybackPositionAsync(target.unwrap()),
    };
    drop(selected);
    if matches!(command, MediaCommand::Seek(_, _)) {
        if !matches!(operation.and_then(|op| op.get()), Ok(true)) {
            crate::winutil::log("media: selected player rejected knob seek");
        }
    } else {
        let _ = operation.and_then(|op| op.get());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_policy_keeps_music_apps_and_rejects_video() {
        let mut prefs = detent::settings::Settings::default();
        let check = |id: &str, video, artist: &str, duration, prefs: &detent::settings::Settings| {
            let (kind, name) = source_info(id);
            allow_media(id, &name, kind, video, artist, duration, prefs)
        };
        assert!(check("C:\\Apps\\Melodia.exe", false, "", 0, &prefs));
        assert!(!check("Chrome.exe", false, "Artist", 180_000, &prefs));
        assert!(!check("Spotify.exe", true, "Artist", 180_000, &prefs));
        prefs.show_browser_media = true;
        assert!(check("Chrome.exe", false, "Artist", 90_000, &prefs));
        assert!(!check("Chrome.exe", false, "", 180_000, &prefs));
        assert!(!check("Chrome.exe", false, "Artist", 89_999, &prefs));
        assert!(!check("Chrome.exe", false, "Artist", 1_200_001, &prefs));
        prefs.show_browser_media = false;
        prefs.media_allow_list.push("chrome".into());
        assert!(check("Chrome.exe", false, "", 0, &prefs));
        assert!(!check("Chrome.exe", true, "Artist", 180_000, &prefs));
    }
}
