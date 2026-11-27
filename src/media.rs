// Now playing from Windows' media controls (SMTC): Melodia, browsers (YouTube), Spotify and anything else that
// publishes a media session. Event-driven, with a 1 s resync while playing.

use detent::media_watch::{rescan_delay, SeekReadback, SeekReadbacks, SeekUpdate, Subscriptions, TimelineSpan, TrackSelection, INITIAL_ART_WAIT};
use detent::popup_seek::{Seek, SeekRange};
use detent::wake::Wake;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use windows::core::Interface;
use windows::Foundation::{
    AsyncOperationCompletedHandler, AsyncStatus, EventRegistrationToken, IAsyncOperation, TypedEventHandler,
};
use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession as Session, GlobalSystemMediaTransportControlsSessionManager as Manager,
    GlobalSystemMediaTransportControlsSessionMediaProperties as Properties,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus as Status,
    GlobalSystemMediaTransportControlsSessionTimelineProperties as TimelineProperties,
};
use windows::Media::MediaPlaybackType;
use windows::Storage::Streams::DataReader;
use windows::Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED};

/// Cover sizes: square, for the popup (42 px at 2x) and for the knob
pub const ART_POPUP: u32 = 84;
pub const ART_KNOB: u32 = 150;

#[derive(Clone, Debug)]
pub struct Media {
    pub playing: bool,
    pub title: String,
    pub artist: String,
    pub source: String,
    pub seek_range: Option<SeekRange>,
    pub track_id: u32,
    pub seek_readback: Option<u64>,
    pub accent: u32,
    pub background: Option<std::sync::Arc<[u8]>>,
    pub pos_ms: u32,
    pub dur_ms: u32,
    /// When pos_ms was true; while playing, the position now is pos_ms + at.elapsed()
    pub at: Instant,
    /// Changes whenever the track or its cover changes (0 = no cover)
    pub art_id: u32,
    /// Cover identity independent of the track using it.
    pub art_key: Option<u64>,
    pub art_rgba: Option<Arc<[u8]>>,
    pub art_rgb565: Option<std::sync::Arc<[u8]>>,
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

#[derive(Clone, Copy)]
enum MediaCommand {
    Key(MediaKey, Option<u32>),
    Seek { target: SeekTarget, track_id: u32, request_id: Option<u64> },
}

impl MediaCommand {
    fn expected_track(self) -> Option<u32> {
        match self {
            Self::Key(_, expected) => expected,
            Self::Seek { track_id, .. } => Some(track_id),
        }
    }

    fn reject(self) {
        if let Self::Seek { request_id: Some(id), .. } = self {
            crate::ui_do(move |_| crate::popup::reject_seek(id));
        }
    }
}

#[derive(Clone, Copy)]
enum SeekTarget { RelativeMs(u32), AbsoluteTicks(i64) }

static COMMANDS: OnceLock<mpsc::SyncSender<MediaCommand>> = OnceLock::new();

#[derive(Clone, Copy, PartialEq, Eq)]
enum SourceKind { Music, Browser, Other }

fn opaque_source_id(name: &str) -> bool {
    name.len() == 16 && name.bytes().all(|b| b.is_ascii_hexdigit())
}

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
    // Windows can expose an opaque AUMID instead of the player's name.
    if opaque_source_id(name) {
        return (SourceKind::Other, "Media".into());
    }
    let name = detent::apps::display_name(name);
    (SourceKind::Other, if name.is_empty() { "Media".into() } else { name })
}

fn registered_source_name(id: &str) -> Option<String> {
    use windows::core::{HSTRING, PCWSTR};
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{IShellItem, SHCreateItemFromParsingName, SIGDN_NORMALDISPLAY};

    // Only use opaque IDs as relative names inside the Windows app catalog.
    if !opaque_source_id(id) { return None; }
    let path = HSTRING::from(format!("shell:AppsFolder\\{id}"));
    // The media watcher initializes COM before it reads any sessions.
    unsafe {
        let item: IShellItem = SHCreateItemFromParsingName(PCWSTR(path.as_ptr()), None).ok()?;
        let raw = item.GetDisplayName(SIGDN_NORMALDISPLAY).ok()?;
        if raw.is_null() { return None; }
        let name = raw.to_string().ok();
        CoTaskMemFree(Some(raw.0.cast()));
        name.filter(|name| !name.is_empty())
    }
}

fn allow_media(kind: SourceKind, video: bool, prefs: &detent::settings::Settings) -> bool {
    !video && (kind != SourceKind::Browser || prefs.show_browser_media)
}

fn fnv(h: u32, bytes: &[u8]) -> u32 {
    bytes.iter().fold(h, |h, b| (h ^ *b as u32).wrapping_mul(16_777_619))
}

/// The cover, center-cropped square: (RGBA at ART_POPUP, RGB565 LE at ART_KNOB)
struct CoverArt { small: Arc<[u8]>, sharp: Arc<[u8]>, background: Arc<[u8]>, accent: u32, key: u64 }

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
    let softened = image::imageops::blur(&low, 0.85);
    let mut background = image::imageops::resize(&softened, edge, edge, image::imageops::FilterType::Triangle);
    for p in background.as_mut() { *p = (u16::from(*p) * 35 / 100) as u8; }
    let sharp = rgb565(&big);
    let mut hash = DefaultHasher::new();
    sharp.hash(&mut hash);
    accent.hash(&mut hash);
    Some(CoverArt { small: small.into(), sharp: sharp.into(), background: rgb565(&background).into(), accent, key: hash.finish() })
}

#[derive(Default)]
struct ThumbnailCache {
    good: Option<(u64, CoverArt)>,
    rejected: Option<u64>,
}

impl ThumbnailCache {
    fn read(&mut self, bytes: &[u8]) -> Option<&CoverArt> {
        let mut hasher = DefaultHasher::new();
        bytes.hash(&mut hasher);
        let fingerprint = hasher.finish();
        if self.rejected == Some(fingerprint) { return None; }
        if self.good.as_ref().is_none_or(|(old, _)| *old != fingerprint) {
            let Some(art) = decode_art(bytes) else {
                self.rejected = Some(fingerprint);
                return None;
            };
            self.good = Some((fingerprint, art));
        }
        self.good.as_ref().map(|(_, art)| art)
    }
}

const SMTC_WAIT: Duration = Duration::from_millis(750);

fn wait_smtc<T: windows_core::RuntimeType + 'static>(
    operation: IAsyncOperation<T>, deadline: Instant,
) -> Option<T> {
    if operation.Status().ok()? == AsyncStatus::Started {
        let (tx, rx) = mpsc::channel();
        operation.SetCompleted(&AsyncOperationCompletedHandler::new(move |_, _| {
            let _ = tx.send(());
            Ok(())
        })).ok()?;
        if rx.recv_timeout(deadline.saturating_duration_since(Instant::now())).is_err() {
            let _ = operation.Cancel();
            return None;
        }
    }
    operation.GetResults().ok()
}

fn read_thumbnail(props: &Properties) -> Option<Vec<u8>> {
    let deadline = Instant::now() + SMTC_WAIT;
    let stream = wait_smtc(props.Thumbnail().ok()?.OpenReadAsync().ok()?, deadline)?;
    let size = stream.Size().ok()?;
    if size == 0 || size > 8 << 20 {
        return None;
    }
    let size = size as u32;
    let reader = DataReader::CreateDataReader(&stream).ok()?;
    wait_smtc(reader.LoadAsync(size).ok()?.cast::<IAsyncOperation<u32>>().ok()?, deadline)?;
    let mut buf = vec![0u8; size as usize];
    reader.ReadBytes(&mut buf).ok()?;
    Some(buf)
}

/// 100 ns ticks since 1601, now
fn now_ticks() -> i64 {
    let d = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    (d.as_nanos() / 100) as i64 + 116_444_736_000_000_000
}

struct Reading {
    playing: bool,
    title: String,
    artist: String,
    source: String,
    pos_ms: u32,
    measured_at: Instant,
    span: TimelineSpan,
    seek_range: Option<SeekRange>,
    position_ticks: Option<i64>,
    timeline_stamp: Option<i64>,
    props: Properties,
}

fn read_basic(s: &Session, prefs: &detent::settings::Settings,
              opaque_sources: &mut std::collections::HashMap<String, (SourceKind, String)>,
              deadline: Instant) -> Option<Reading> {
    let props = wait_smtc(s.TryGetMediaPropertiesAsync().ok()?, deadline)?;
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
    let measured_at = Instant::now();
    let mut pos_ms = 0;
    let mut span = TimelineSpan::new(None, None);
    let (mut position_ticks, mut timeline_stamp, mut seek_range) = (None, None, None);
    if let Ok(t) = s.GetTimelineProperties() {
        position_ticks = t.Position().ok().map(|d| d.Duration);
        timeline_stamp = t.LastUpdatedTime().ok().map(|t| t.UniversalTime);
        let pos = position_ticks.unwrap_or(0);
        let (start, end) = timeline_bounds(&t);
        span = TimelineSpan::new(start, end);
        if let (true, Some(start), Some(end)) = (can_seek, start, end) {
            seek_range = available_seek_range(&t, start, end);
        }
        let start = start.unwrap_or(0);
        let mut pos = pos.saturating_sub(start);
        // The session reports the position as of LastUpdatedTime; move it on to now while playing
        if playing {
            if let Some(stamp) = timeline_stamp {
                let since = now_ticks().saturating_sub(stamp);
                if since > 0 && since < 6 * 3600 * 10_000_000 {
                    pos = pos.saturating_add(since);
                }
            }
        }
        pos_ms = u32::try_from(pos.max(0) / 10_000).unwrap_or(u32::MAX);
        let duration = span.duration_ms();
        if duration > 0 { pos_ms = pos_ms.min(duration); }
    }
    let id = s.SourceAppUserModelId().map(|id| id.to_string()).unwrap_or_default();
    let (kind, source) = if opaque_source_id(&id) {
        opaque_sources.entry(id.clone()).or_insert_with(|| {
            registered_source_name(&id).map_or_else(|| source_info(&id), |name| source_info(&name))
        }).clone()
    } else {
        source_info(&id)
    };
    allow_media(kind, video, prefs)
        .then_some(Reading { playing, title, artist, source, pos_ms, measured_at, span, seek_range, position_ticks, timeline_stamp, props })
}

fn timeline_bounds(t: &TimelineProperties) -> (Option<i64>, Option<i64>) {
    (t.StartTime().ok().map(|d| d.Duration), t.EndTime().ok().map(|d| d.Duration))
}

fn available_seek_range(t: &TimelineProperties, start: i64, end: i64) -> Option<SeekRange> {
    SeekRange::new(start, end, t.MinSeekTime().ok()?.Duration, t.MaxSeekTime().ok()?.Duration)
}

#[derive(Default)]
struct MediaEvents {
    wake: Wake,
    properties_changed: AtomicBool,
    selection_revision: AtomicU64,
}

impl MediaEvents {
    fn signal(&self, properties_changed: bool) {
        if properties_changed {
            self.selection_revision.fetch_add(1, Ordering::AcqRel);
            self.properties_changed.store(true, Ordering::Release);
        }
        self.wake.signal();
    }

    fn selection_changed(&self) {
        self.selection_revision.fetch_add(1, Ordering::AcqRel);
        self.signal(false);
    }
}

static EVENTS: OnceLock<Arc<MediaEvents>> = OnceLock::new();

pub fn refresh() {
    if let Some(events) = EVENTS.get() {
        events.signal(false);
    }
}

fn session_wake<A>(
    events: Arc<MediaEvents>, properties_changed: bool,
) -> impl FnMut(&Option<Session>, &Option<A>) -> windows::core::Result<()> + Send + 'static {
    move |_, _| {
        events.signal(properties_changed);
        Ok(())
    }
}

fn subscribe(session: Session, events: &Arc<MediaEvents>) -> Subscriptions<Session, EventRegistrationToken> {
    let a = session.MediaPropertiesChanged(&TypedEventHandler::new(session_wake(events.clone(), true)));
    let b = session.PlaybackInfoChanged(&TypedEventHandler::new(session_wake(events.clone(), false)));
    let c = session.TimelinePropertiesChanged(&TypedEventHandler::new(session_wake(events.clone(), false)));
    let mut handlers = Subscriptions::new(session);
    handlers.keep(a.ok(), |s, token| { let _ = s.RemoveMediaPropertiesChanged(token); });
    handlers.keep(b.ok(), |s, token| { let _ = s.RemovePlaybackInfoChanged(token); });
    handlers.keep(c.ok(), |s, token| { let _ = s.RemoveTimelinePropertiesChanged(token); });
    handlers
}

/// Watches the current media session on its own thread; `on_change` gets every change (None = nothing playing).
pub fn start(on_change: impl Fn(Option<Media>) + Send + 'static) {
    let events = EVENTS.get_or_init(|| Arc::new(MediaEvents::default())).clone();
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
        let event = events.clone();
        let current = mgr.CurrentSessionChanged(&TypedEventHandler::new(move |_, _| {
            event.selection_changed();
            Ok(())
        }));
        let event = events.clone();
        let list = mgr.SessionsChanged(&TypedEventHandler::new(move |_, _| {
            event.selection_changed();
            Ok(())
        }));
        let mut manager_handlers = Subscriptions::new(mgr.clone());
        manager_handlers.keep(current.ok(), |m, token| { let _ = m.RemoveCurrentSessionChanged(token); });
        manager_handlers.keep(list.ok(), |m, token| { let _ = m.RemoveSessionsChanged(token); });

        let (tx, commands) = mpsc::sync_channel(16);
        let _ = COMMANDS.set(tx);
        let mut selection = TrackSelection::default();
        let mut session: Option<Subscriptions<Session, EventRegistrationToken>> = None;
        let mut last: Option<Media> = None;
        let mut delivered: Option<Media> = None;
        let mut sent_none = false;
        let mut retry_art_at = None;
        let mut art_pending_until = None;
        let mut thumbnail = ThumbnailCache::default();
        let mut opaque_sources = std::collections::HashMap::new();
        let mut readback = SeekReadbacks::default();
        loop {
            // Observe and dispatch on this thread so every command sees a fresh selection
            // and successive reads contribute evidence in order.
            let command = commands.try_recv().ok();
            let revision = events.selection_revision.load(Ordering::Acquire);
            let properties_changed = command.is_none() && events.properties_changed.swap(false, Ordering::AcqRel);
            let prefs = crate::settings();
            let current = mgr.GetCurrentSession().ok();
            let deadline = Instant::now() + SMTC_WAIT;
            let mut chosen = current.clone().and_then(|s| {
                read_basic(&s, &prefs, &mut opaque_sources, deadline).map(|basic| (s, basic))
            });
            if !chosen.as_ref().is_some_and(|(_, basic)| basic.playing) {
                if let Ok(sessions) = mgr.GetSessions() {
                    for candidate in sessions {
                        if Instant::now() >= deadline { break; }
                        if current.as_ref() == Some(&candidate) { continue; }
                        if let Some(basic) = read_basic(&candidate, &prefs, &mut opaque_sources, deadline) {
                            if basic.playing || chosen.is_none() {
                                let playing = basic.playing;
                                chosen = Some((candidate, basic));
                                if playing { break; }
                            }
                        }
                    }
                }
            }
            let cur = chosen.as_ref().map(|(s, _)| s);
            if cur != session.as_ref().map(Subscriptions::source) {
                drop(session.take());
                session = cur.map(|s| subscribe(s.clone(), &events));
            }

            match chosen {
                None => {
                    selection.clear();
                    readback.reset();
                    if let Some(command) = command { command.reject(); }
                    retry_art_at = None;
                    art_pending_until = None;
                    if !sent_none {
                        last = None;
                        delivered = None;
                        sent_none = true;
                        on_change(None);
                    }
                }
                Some((s, basic)) => {
                    let track_id = selection.observe(&s, &basic.title, &basic.artist, basic.span);
                    let same_track = last.as_ref().is_some_and(|m| m.track_id == track_id);
                    if !same_track {
                        retry_art_at = None;
                        art_pending_until = Some(Instant::now() + INITIAL_ART_WAIT);
                    }
                    let (seek_update, seek_readback) =
                        readback.observe(track_id, basic.timeline_stamp, basic.position_ticks, Instant::now());
                    if let Some(command) = command {
                        // Session/metadata notifications during the read make this sample
                        // unsafe for dispatch. The next turn resolves the selection again.
                        let accepted = (selection.allows(command.expected_track()) && Instant::now() < deadline
                            && events.selection_revision.load(Ordering::Acquire) == revision)
                            .then(|| dispatch_command(&s, &basic, track_id, command)).flatten();
                        if let Some(accepted) = accepted {
                            readback.accept(accepted);
                        } else {
                            command.reject();
                        }
                    }
                    let Reading { playing, title, artist, source, pos_ms, measured_at, span, seek_range, props, .. } = basic;
                    // A player can replace a placeholder thumbnail without changing tracks.
                    let cached_art = last.as_ref().filter(|l| same_track && l.art_id != 0);
                    if properties_changed && cached_art.is_none() {
                        art_pending_until = Some(Instant::now() + INITIAL_ART_WAIT);
                    }
                    let retry_due = command.is_none() && retry_art_at.is_some_and(|at| Instant::now() >= at);
                    let new_art = if command.is_none() && (properties_changed || retry_due || cached_art.is_none()) {
                        read_thumbnail(&props).and_then(|bytes| thumbnail.read(&bytes))
                    } else {
                        None
                    };
                    if new_art.is_some() {
                        art_pending_until = None;
                    }
                    if new_art.is_some() || retry_due {
                        retry_art_at = None;
                    } else if properties_changed && cached_art.is_some() {
                        // Keep the current image and try once more after its
                        // replacement stream has had time to become readable.
                        retry_art_at.get_or_insert_with(|| Instant::now() + Duration::from_secs(1));
                    }
                    let changed_art = new_art.filter(|a| {
                        !cached_art.and_then(|m| m.art_rgb565.as_ref()).is_some_and(|old| Arc::ptr_eq(old, &a.sharp))
                    });
                    let (art_id, art_key, art_rgba, art_rgb565, background, accent) = if let Some(a) = changed_art {
                        let id = fnv(fnv(2_166_136_261, title.as_bytes()), artist.as_bytes());
                        let popup = last.as_ref().and_then(|m| m.art_rgba.as_ref())
                            .filter(|old| old.as_ref() == a.small.as_ref())
                            .cloned().unwrap_or_else(|| a.small.clone());
                        (fnv(id, &a.sharp).max(1), Some(a.key), Some(popup), Some(a.sharp.clone()), Some(a.background.clone()), a.accent)
                    } else if let Some(l) = cached_art {
                        (l.art_id, l.art_key, l.art_rgba.clone(), l.art_rgb565.clone(), l.background.clone(), l.accent)
                    } else {
                        (0, None, None, None, None, 0xe0a126)
                    };
                    let m = Media { playing, title, artist, source, seek_range, track_id, seek_readback,
                        accent, background, pos_ms, dur_ms: span.duration_ms(),
                        at: measured_at, art_id, art_key, art_rgba, art_rgb565 };
                    // Report real changes only: state, track, cover, or the position jumping (a seek).
                    // Compared with what was last *reported*, so small seeks add up and get reported too.
                    let changed = seek_update != SeekUpdate::Waiting || match &delivered {
                        None => true,
                        Some(l) => {
                            l.playing != m.playing
                                || !same_track
                                || l.art_id != m.art_id
                                || l.art_key != m.art_key
                                || !same_popup_art(&l.art_rgba, &m.art_rgba)
                                || l.seek_range != m.seek_range
                                || l.dur_ms != m.dur_ms
                                || (l.pos_now() as i64 - m.pos_now() as i64).abs() > 1500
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

            if command.is_some() { continue; }
            let playing = last.as_ref().is_some_and(|m| m.playing);
            let mut delay = rescan_delay(Instant::now(), playing, art_pending_until, retry_art_at);
            if readback.awaiting_preview() { delay = delay.min(Duration::from_millis(100)); }
            events.wake.wait(delay);
        }
    });
}

pub fn same_popup_art(a: &Option<Arc<[u8]>>, b: &Option<Arc<[u8]>>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
        (None, None) => true,
        _ => false,
    }
}

/// Sends a media key to the current session (play/pause, next, previous), off the calling thread
pub fn key(k: MediaKey) {
    key_for(k, None);
}

pub fn key_for(k: MediaKey, expected_track: Option<u32>) {
    queue_command(MediaCommand::Key(k, expected_track));
}

pub fn seek(position_ms: u32, expected_track: u32) {
    queue_command(MediaCommand::Seek { target: SeekTarget::RelativeMs(position_ms), track_id: expected_track, request_id: None });
}

pub fn seek_popup(seek: Seek) -> bool {
    queue_command(MediaCommand::Seek { target: SeekTarget::AbsoluteTicks(seek.target_ticks), track_id: seek.track_id, request_id: Some(seek.request_id) })
}

fn queue_command(command: MediaCommand) -> bool {
    if COMMANDS.get().is_some_and(|tx| tx.try_send(command).is_ok()) {
        refresh();
        true
    } else {
        false
    }
}

fn dispatch_command(s: &Session, reading: &Reading, track_id: u32, command: MediaCommand) -> Option<SeekReadback> {
    let deadline = Instant::now() + SMTC_WAIT;
    let seek = match command {
        MediaCommand::Key(key, _) => {
            let operation = match key {
                MediaKey::PlayPause => s.TryTogglePlayPauseAsync(),
                MediaKey::Next => s.TrySkipNextAsync(),
                MediaKey::Prev => s.TrySkipPreviousAsync(),
            };
            if let Ok(operation) = operation { wait_smtc(operation, deadline); }
            return None;
        }
        MediaCommand::Seek { target, request_id, .. } => {
            let range = reading.seek_range?;
            let target = match target {
                SeekTarget::RelativeMs(ms) => range.target(ms),
                SeekTarget::AbsoluteTicks(ticks) => range.clamp_target(ticks),
            };
            (target, request_id)
        }
    };
    if s.TryChangePlaybackPositionAsync(seek.0).ok().and_then(|op| wait_smtc(op, deadline)) == Some(true) {
        Some(SeekReadback::new(track_id, seek.1, reading.timeline_stamp, reading.position_ticks, seek.0, Instant::now()))
    } else {
        crate::winutil::log("media: selected player did not accept seek");
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opaque_windows_source_ids_get_a_readable_label() {
        assert_eq!(source_info("F0DC299D809B9700").1, "Media");
        assert_eq!(source_info("F0DC299D809B9700!Player").1, "Media");
        assert_eq!(source_info("Melodia.exe").1, "Melodia");
        assert!(source_info("Zen").0 == SourceKind::Browser);
    }

    #[test]
    fn background_softens_edges_at_the_same_transfer_size() {
        let thumbnail = image::RgbImage::from_fn(24, 24, |x, _| {
            image::Rgb([if x < 12 { 0 } else { 255 }; 3])
        });
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(thumbnail).write_to(&mut png, image::ImageFormat::Png).unwrap();
        let art = decode_art(png.get_ref()).unwrap();
        let edge = usize::from(detent::protocol::MEDIA_BACKGROUND_EDGE);
        assert_eq!(art.background.len(), edge * edge * 2);
        let offset = (edge / 2 * edge + 55) * 2;
        assert_ne!(art.background[offset..offset + 2], [0, 0]);
    }

    #[test]
    fn thumbnail_cache_reuses_decoded_pixels_and_accepts_a_replacement() {
        let png = |color| {
            let image = image::RgbImage::from_pixel(24, 24, image::Rgb(color));
            let mut bytes = std::io::Cursor::new(Vec::new());
            image::DynamicImage::ImageRgb8(image).write_to(&mut bytes, image::ImageFormat::Png).unwrap();
            bytes.into_inner()
        };
        let first = png([0, 0, 0]);
        let mut cache = ThumbnailCache::default();
        let popup = Some(cache.read(&first).unwrap().small.clone());
        assert!(cache.read(b"unreadable").is_none());
        assert!(cache.read(b"unreadable").is_none());
        assert!(same_popup_art(&popup, &Some(cache.read(&first).unwrap().small.clone())));
        let second = Some(cache.read(&png([255, 255, 255])).unwrap().small.clone());
        assert!(!same_popup_art(&popup, &second));
        assert!(!same_popup_art(&second, &None));
    }

    #[test]
    fn browser_policy_keeps_music_apps_and_rejects_video() {
        let mut prefs = detent::settings::Settings::default();
        let check = |id: &str, video, prefs: &detent::settings::Settings| {
            allow_media(source_info(id).0, video, prefs)
        };
        assert!(check("C:\\Apps\\Melodia.exe", false, &prefs));
        assert!(!check("Spotify.exe", true, &prefs));
        for browser in ["Chrome", "msedge", "Firefox", "Opera", "Brave"] {
            prefs.show_browser_media = false;
            assert!(!check(browser, false, &prefs));
            prefs.show_browser_media = true;
            assert!(check(browser, false, &prefs));
            assert!(!check(browser, true, &prefs));
        }
    }
}
