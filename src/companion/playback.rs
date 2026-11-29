//! Publishes now playing and lyrics through the shared knob link.

use super::{c, send};
use crate::knob::Out;
use crate::logging::log;
use crate::media::{self, Media, ART_KNOB};
use detent::link::nothing_playing;
use detent::lyrics::{self, Found, TrackKey, Tracker};
use detent::protocol::Msg;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

/// What's playing and its lyrics, under one lock so a lyric line always belongs to the media it's read with
#[derive(Default)]
struct Playing {
    media: Option<Media>,
    lyrics: Tracker,
    last_position_report: Option<Instant>,
}

pub(super) struct Playback {
    playing: Mutex<Playing>,
    melodia: Mutex<lyrics::MelodiaIndex>,
    lyrics_wake: SyncSender<()>,
}

impl Playback {
    pub(super) fn new() -> (Self, Receiver<()>) {
        let (lyrics_wake, lyrics_rx) = mpsc::sync_channel(1);
        (Self {
            playing: Mutex::default(),
            melodia: Mutex::default(),
            lyrics_wake,
        }, lyrics_rx)
    }
}

pub(super) fn start(lyrics_rx: Receiver<()>) {
    media::start(on_media);
    follow_lyrics(lyrics_rx);
}

pub(super) fn control(message: &Msg) -> bool {
    match *message {
        Msg::Seek { position_ms, track_id } => media::seek(position_ms, track_id),
        Msg::MediaControl { action, track_id } => match action {
            0 => media::key_for(media::MediaKey::PlayPause, track_id),
            1 => media::key_for(media::MediaKey::Next, track_id),
            2 => media::key_for(media::MediaKey::Prev, track_id),
            _ => {}
        },
        _ => return false,
    }
    true
}

fn now_playing(m: &Media) -> Msg {
    let (pos_ms, dur_ms) = if m.position_known { (m.pos_now(), m.dur_ms) } else { (0, 0) };
    Msg::NowPlaying { playing: m.playing, pos_ms, dur_ms, title: m.title.clone(), artist: m.artist.clone() }
}

pub(super) fn refresh_position(now: Instant, reconnected: bool) {
    let co = c();
    let mut playing = co.playback.playing.lock().unwrap();
    let Some(media) = playing.media.as_ref().filter(|media| media.playing) else { return };
    // The knob advances at 1× between frames.
    let interval = Duration::from_secs(if media.clock.rate == 1.0 { 5 } else { 1 });
    if reconnected || playing.last_position_report.is_none_or(|last| now.duration_since(last) >= interval) {
        let message = now_playing(media);
        co.snap.lock().unwrap().now = Some(message.clone());
        co.tx.send_now_playing(media.track_id, message);
        playing.last_position_report = Some(now);
    }
}

fn set_lyrics(m: Msg) {
    c().snap.lock().unwrap().lyrics = m.clone();
    send(m);
}

fn key_of(m: &Option<Media>) -> Option<TrackKey> {
    m.as_ref().filter(|m| m.position_known).map(|m| TrackKey::from_millis(m.title.clone(), m.artist.clone(), m.dur_ms))
}

/// Starts a lyrics lookup for generation `generation` on its own thread; never blocks the caller
fn fetch_lyrics(generation: u64, key: TrackKey, local_only: bool, log_lookup: bool) {
    thread::spawn(move || {
        let dir = detent::settings::dir().join("lyrics");
        let cached = std::env::var_os("LOCALAPPDATA")
            .ok_or_else(|| "LOCALAPPDATA is unavailable".to_string())
            .and_then(|p| {
                let cache = std::path::PathBuf::from(p).join("Melodia/cache/lyrics/amll");
                c().playback.melodia.lock().unwrap().lookup(&cache, &key)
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
            c().playback.playing.lock().unwrap().lyrics.install_melodia(generation, local, Instant::now());
            let _ = c().playback.lyrics_wake.try_send(());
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
        c().playback.playing.lock().unwrap().lyrics.install(generation, found, Instant::now());
        let _ = c().playback.lyrics_wake.try_send(());
    });
}

/// Asks the tracker whether lyrics need clearing or fetching for what's playing now
pub(super) fn check_lyrics() {
    let mut playing = c().playback.playing.lock().unwrap();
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

fn on_media(m: Option<Media>) {
    let co = c();
    let mut playing = co.playback.playing.lock().unwrap();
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
    let _ = co.playback.lyrics_wake.try_send(());
    if let (Some(g), Some(k)) = (lyrics.fetch, key) {
        fetch_lyrics(g, k, false, lyrics.new_track);
    }
    crate::ui_do(move |ui| crate::show_media(ui, m));
}

fn follow_lyrics(wake: Receiver<()>) {
    thread::spawn(move || {
        const FALLBACK: Duration = Duration::from_secs(1);
        loop {
            let translations = crate::app().settings.lock().unwrap().lyric_translations;
            let deadline = {
                let mut playing = c().playback.playing.lock().unwrap();
                let Playing { media, lyrics, .. } = &mut *playing;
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
