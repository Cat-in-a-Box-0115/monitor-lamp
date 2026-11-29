use crate::media::{self, Action, CoverArt, Media, MediaKey, PlaybackTimeline, Sample, ThumbnailCache};
use detent::media_watch::{rescan_delay, QueuedCommand, TimelineReading, TimelineSpan, TrackSelection};
use detent::popup_seek::SeekRange;
use detent::wake::Wake;
use serde::Deserialize;
use std::ffi::c_void;
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

type ReceiveBytes = unsafe extern "C" fn(*mut c_void, *const u8, usize);

extern "C" {
    fn detent_media_pid(player: i32) -> i32;
    fn detent_media_allow(player: i32, pid: i32) -> i32;
    fn detent_media_read(player: i32, pid: i32, receive: ReceiveBytes, context: *mut c_void) -> i32;
    fn detent_media_art(player: i32, pid: i32, identity: *const u8, len: usize,
                        receive: ReceiveBytes, context: *mut c_void);
    fn detent_media_command(player: i32, pid: i32, identity: *const u8, len: usize,
                            command: i32, seconds: f64, timeout: f64) -> i32;
}

// Apple Event statuses and the outcomes defined in media.m.
const NOT_RUNNING: i32 = -600;
const DENIED: i32 = -1743;
const NEEDS_PERMISSION: i32 = -1744;
const IDLE: i32 = 1;
const TRACK_CHANGED: i32 = 2;
const SEEK_UNAVAILABLE: i32 = 3;
const TICKS_PER_SECOND: f64 = 10_000_000.0;

static WAKE: OnceLock<Wake> = OnceLock::new();
static REQUESTING: [AtomicBool; 2] = [const { AtomicBool::new(false) }; 2];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
enum Player { Music, Spotify }

impl Player {
    fn name(self) -> &'static str {
        match self {
            Self::Music => "Apple Music",
            Self::Spotify => "Spotify",
        }
    }

    fn pid(self) -> i32 { unsafe { detent_media_pid(self as i32) } }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Session {
    player: Player,
    pid: i32,
    track: String,
}

#[derive(Deserialize)]
struct Reading {
    identity: [String; 3],
    playing: bool,
    duration: Option<f64>,
    position: Option<f64>,
}

impl Reading {
    fn timeline(&self, player: Player, started: Instant, measured_at: Instant) -> TimelineReading {
        // Spotify returns milliseconds despite the description in its dictionary.
        let duration = self.duration.map(|duration| match player {
            Player::Music => duration,
            Player::Spotify => duration / 1_000.0,
        }).filter(|duration| *duration > 0.0).map(ticks);
        let position_ticks = self.position.map(ticks);
        TimelineReading {
            elapsed_ticks: 0,
            measured_at,
            span: TimelineSpan::new(Some(0), duration),
            seek_range: duration.filter(|_| position_ticks.is_some()).and_then(|end| SeekRange::new(0, end, 0, end)),
            position_ticks,
            timeline_stamp: Some((measured_at.duration_since(started).as_nanos() / 100) as i64),
        }
    }
}

fn ticks(seconds: f64) -> i64 { (seconds * TICKS_PER_SECOND).round() as i64 }

unsafe extern "C" fn receive_bytes(context: *mut c_void, bytes: *const u8, len: usize) {
    // The platform calls this synchronously with a live NSData buffer.
    let buffer = unsafe { &mut *context.cast::<Vec<u8>>() };
    buffer.extend_from_slice(unsafe { std::slice::from_raw_parts(bytes, len) });
}

struct Observation {
    session: Session,
    reading: Reading,
    at: Instant,
}

fn observe(player: Player) -> Result<Observation, i32> {
    let pid = player.pid();
    if pid <= 0 { return Err(NOT_RUNNING); }
    let mut bytes = Vec::new();
    let result = unsafe { detent_media_read(player as i32, pid, receive_bytes, (&mut bytes as *mut Vec<u8>).cast()) };
    let at = Instant::now();
    if result != 0 { return Err(result); }
    let reading: Reading = serde_json::from_slice(&bytes).map_err(|_| -1)?;
    let session = Session { player, pid, track: reading.identity[0].clone() };
    Ok(Observation { session, reading, at })
}

fn choose<'a>(music: &'a Result<Observation, i32>, spotify: &'a Result<Observation, i32>,
              incumbent: Option<Player>) -> Option<&'a Observation> {
    [spotify.as_ref().ok(), music.as_ref().ok()].into_iter().flatten().min_by_key(|sample| {
        (!sample.reading.playing, Some(sample.session.player) != incumbent)
    })
}

fn status(player: Player, result: &Result<Observation, i32>) -> (&'static str, bool) {
    if REQUESTING[player as usize].load(Ordering::Acquire) {
        return ("Waiting for macOS", false);
    }
    match result {
        Ok(sample) if sample.reading.position.is_none() => ("Timeline unavailable", false),
        Ok(sample) if sample.reading.duration.is_none_or(|duration| duration <= 0.0) => ("Seeking unavailable", false),
        Ok(_) => ("Connected", false),
        Err(NOT_RUNNING) => ("Open the desktop app", false),
        Err(IDLE | TRACK_CHANGED) => ("No track", false),
        Err(NEEDS_PERMISSION) => ("Automation required", true),
        Err(DENIED) => ("Allow in Privacy & Security → Automation", false),
        Err(_) => ("Player unavailable", false),
    }
}

pub fn request_access(spotify: bool) {
    let player = if spotify { Player::Spotify } else { Player::Music };
    let requesting = &REQUESTING[player as usize];
    if requesting.swap(true, Ordering::AcqRel) { return; }
    refresh();
    thread::spawn(move || {
        // A consent dialog can stay open indefinitely. Keep the other player responsive.
        unsafe { detent_media_allow(player as i32, player.pid()); }
        requesting.store(false, Ordering::Release);
        refresh();
    });
}

pub fn refresh() {
    if let Some(wake) = WAKE.get() { wake.signal(); }
}

pub fn start(on_change: impl Fn(Option<Media>) + Send + 'static) {
    let wake = WAKE.get_or_init(Wake::default);
    let commands = media::command_receiver();
    thread::spawn(move || {
        let started = Instant::now();
        let mut selection = TrackSelection::default();
        let mut incumbent = None;
        let mut seek_unavailable = false;
        let mut delivered: Option<Media> = None;
        let mut playback = PlaybackTimeline::default();
        let mut statuses = None;
        let mut artwork = Artwork::start();
        loop {
            let pending = commands.try_recv().ok();
            let music = observe(Player::Music);
            let spotify = observe(Player::Spotify);
            let current_status = (status(Player::Music, &music), status(Player::Spotify, &spotify));
            if statuses.replace(current_status) != Some(current_status) {
                crate::ui_do(move |ui| {
                    let ((music, allow_music), (spotify, allow_spotify)) = current_status;
                    ui.set_music_status(music.into());
                    ui.set_spotify_status(spotify.into());
                    ui.set_allow_music(allow_music);
                    ui.set_allow_spotify(allow_spotify);
                });
            }

            let Some(chosen) = choose(&music, &spotify, incumbent) else {
                if let Some(pending) = pending { pending.command.reject(); }
                selection.clear();
                playback = PlaybackTimeline::default();
                incumbent = None;
                if delivered.take().is_some() { on_change(None); }
                if pending.is_none() { wake.wait(Duration::from_secs(2)); }
                continue;
            };
            let Observation { session, reading, at } = chosen;
            incumbent = Some(session.player);
            let [_, title, artist] = &reading.identity;
            let mut timeline = reading.timeline(session.player, started, *at);
            let track_id = selection.observe(session, title, artist, timeline.span);
            let same_track = delivered.as_ref().is_some_and(|m| m.track_id == track_id);
            if !same_track {
                seek_unavailable = false;
                artwork.retry_at = None;
                playback = PlaybackTimeline::default();
            }
            if seek_unavailable { timeline.seek_range = None; }
            let span = selection.bounds();
            let position_known = timeline.position_ticks.is_some();
            let rate = f64::from(reading.playing && position_known);
            let (clock, publish_seek, seek_readback) =
                playback.observe(&timeline, span, reading.playing, Some(rate), delivered.as_ref());
            if let Some(pending) = pending {
                let outcome = if media::allows(pending, &selection, Instant::now()) {
                    dispatch(chosen, &timeline, pending, &mut playback)
                } else {
                    Dispatch::Rejected
                };
                if outcome != Dispatch::Accepted { pending.command.reject(); }
                if outcome == Dispatch::SeekUnavailable {
                    seek_unavailable = true;
                    timeline.seek_range = None;
                }
            }

            let cached_art = delivered.as_ref().filter(|m| same_track && m.art_id != 0);
            let new_art = artwork.poll(chosen, track_id, cached_art.is_some(), pending.is_none());
            let m = Sample {
                playing: reading.playing, title: title.clone(), artist: artist.clone(), source: session.player.name().into(),
                seek_range: timeline.seek_range, track_id, seek_readback, dur_ms: span.duration_ms(),
                clock, position_known,
            }.with_art(new_art.as_ref(), cached_art, delivered.as_ref());
            if publish_seek || media::changed(&m, delivered.as_ref(), same_track, *at) {
                delivered = Some(m.clone());
                on_change(Some(m));
            }
            if pending.is_some() { continue; }
            let delay = if playback.awaiting_seek() {
                Duration::from_millis(100)
            } else {
                rescan_delay(Instant::now(), reading.playing, None, None).min(Duration::from_secs(2))
            };
            wake.wait(delay);
        }
    });
}

#[derive(PartialEq, Eq)]
enum Dispatch { Accepted, Rejected, SeekUnavailable }

fn dispatch(chosen: &Observation, timeline: &TimelineReading, pending: QueuedCommand<media::MediaCommand>,
            playback: &mut PlaybackTimeline) -> Dispatch {
    let Some(action) = pending.command.resolve(timeline.seek_range) else { return Dispatch::Rejected };
    let Ok(identity) = serde_json::to_vec(&chosen.reading.identity) else { return Dispatch::Rejected };
    let (command, seconds) = match action {
        Action::Key(MediaKey::PlayPause) => (0, 0.0),
        Action::Key(MediaKey::Next) => (1, 0.0),
        Action::Key(MediaKey::Prev) => (2, 0.0),
        Action::Seek { target, .. } => (3, target as f64 / TICKS_PER_SECOND),
    };
    let timeout = pending.remaining(Instant::now()).min(Duration::from_millis(600));
    if timeout.is_zero() { return Dispatch::Rejected; }
    let Session { player, pid, .. } = chosen.session;
    let result = unsafe { detent_media_command(player as i32, pid, identity.as_ptr(),
        identity.len(), command, seconds, timeout.as_secs_f64()) };
    if result != 0 {
        if matches!(action, Action::Seek { .. }) && result != TRACK_CHANGED {
            crate::logging::log(&format!("media: {} seek failed ({result})", player.name()));
        }
        return if result == SEEK_UNAVAILABLE { Dispatch::SeekUnavailable } else { Dispatch::Rejected };
    }
    if let Action::Seek { target, request_id } = action {
        playback.preview_seek(timeline, target, request_id, Instant::now());
    }
    Dispatch::Accepted
}

struct ArtRequest {
    generation: u32,
    player: Player,
    pid: i32,
    identity: [String; 3],
}

struct Artwork {
    requests: mpsc::Sender<ArtRequest>,
    results: mpsc::Receiver<(u32, Option<CoverArt>)>,
    loading: bool,
    retry_at: Option<Instant>,
}

impl Artwork {
    fn start() -> Self {
        let (requests, incoming) = mpsc::channel::<ArtRequest>();
        let (outgoing, results) = mpsc::channel();
        thread::spawn(move || {
            let http = ureq::AgentBuilder::new().timeout(Duration::from_secs(3)).redirects(0).build();
            let mut thumbnail = ThumbnailCache::default();
            for request in incoming {
                let art = read_art(&request, &http).and_then(|bytes| thumbnail.read(&bytes).cloned());
                if outgoing.send((request.generation, art)).is_err() { break; }
                refresh();
            }
        });
        Self { requests, results, loading: false, retry_at: None }
    }

    fn poll(&mut self, observation: &Observation, generation: u32, has_art: bool, can_fetch: bool) -> Option<CoverArt> {
        if let Ok((finished, art)) = self.results.try_recv() {
            self.loading = false;
            if finished == generation {
                if art.is_some() { return art; }
                self.retry_at = Some(Instant::now() + Duration::from_secs(5));
            }
        }
        if can_fetch && !has_art && !self.loading && self.retry_at.is_none_or(|at| Instant::now() >= at) {
            let Session { player, pid, .. } = observation.session;
            self.loading = self.requests.send(ArtRequest {
                generation, player, pid, identity: observation.reading.identity.clone(),
            }).is_ok();
        }
        None
    }
}

fn read_art(request: &ArtRequest, http: &ureq::Agent) -> Option<Vec<u8>> {
    let identity = serde_json::to_vec(&request.identity).ok()?;
    let mut bytes = Vec::new();
    unsafe { detent_media_art(request.player as i32, request.pid, identity.as_ptr(), identity.len(),
        receive_bytes, (&mut bytes as *mut Vec<u8>).cast()) };
    if bytes.is_empty() { return None; }
    if request.player == Player::Music { return Some(bytes); }

    let url = std::str::from_utf8(&bytes).ok()?;
    // Spotify's dictionary can omit the URL; fetch only from its HTTPS image CDN.
    if !["https://i.scdn.co/image/", "https://image-cdn-ak.spotifycdn.com/image/"].iter().any(|host| url.starts_with(host)) {
        return None;
    }
    let reply = http.get(url).call().ok()?;
    const LIMIT: u64 = 8 << 20;
    let mut image = Vec::new();
    reply.into_reader().take(LIMIT + 1).read_to_end(&mut image).ok()?;
    (image.len() as u64 <= LIMIT).then_some(image)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(player: Player, pid: i32, id: &str, playing: bool) -> Observation {
        Observation {
            session: Session { player, pid, track: id.into() },
            reading: Reading {
                identity: [id.into(), "Same song".into(), "Same artist".into()],
                playing,
                duration: Some(match player { Player::Music => 240.0, Player::Spotify => 240_000.0 }),
                position: Some(12.75),
            },
            at: Instant::now(),
        }
    }

    #[test]
    fn both_players_use_seconds_for_position_but_only_music_uses_seconds_for_duration() {
        for player in [Player::Music, Player::Spotify] {
            let mut sample = track(player, 1, "a", true);
            let timeline = sample.reading.timeline(player, sample.at, sample.at);
            assert_eq!(timeline.position_ticks, Some(127_500_000));
            assert_eq!(timeline.span.duration_ms(), 240_000);
            assert_eq!(timeline.seek_range.unwrap().milliseconds(), (0, 240_000));
            sample.reading.position = None;
            assert!(sample.reading.timeline(player, sample.at, sample.at).seek_range.is_none());
            sample.reading.duration = None;
            sample.reading.position = Some(12.75);
            assert!(sample.reading.timeline(player, sample.at, sample.at).seek_range.is_none());
        }
    }

    #[test]
    fn playing_beats_paused_and_ties_keep_the_current_player() {
        let music = Ok(track(Player::Music, 1, "a", true));
        let mut spotify = Ok(track(Player::Spotify, 2, "b", true));
        assert_eq!(choose(&music, &spotify, None).unwrap().session.player, Player::Spotify);
        assert_eq!(choose(&music, &spotify, Some(Player::Music)).unwrap().session.player, Player::Music);
        spotify.as_mut().unwrap().reading.playing = false;
        assert_eq!(choose(&music, &spotify, Some(Player::Spotify)).unwrap().session.player, Player::Music);
    }

    #[test]
    fn same_title_cannot_authorize_a_command_after_player_or_track_changes() {
        for other in [track(Player::Music, 1, "b", true), track(Player::Music, 2, "a", true),
                      track(Player::Spotify, 1, "a", true)] {
            let original = track(Player::Music, 1, "a", true);
            let mut selection = TrackSelection::default();
            let span = original.reading.timeline(Player::Music, original.at, original.at).span;
            let expected = selection.observe(&original.session, "Same song", "Same artist", span);
            let command = QueuedCommand::new(media::MediaCommand::Key(MediaKey::Next, expected), original.at);
            assert!(media::allows(command, &selection, original.at));
            assert!(!media::allows(command, &selection, original.at + detent::media_watch::SEEK_TIMEOUT));
            selection.observe(&other.session, "Same song", "Same artist", span);
            assert!(!media::allows(command, &selection, original.at));
        }
    }
}
