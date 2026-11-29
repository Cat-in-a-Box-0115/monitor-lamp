//! Media commands and presentation shared by the native player watchers.

use detent::fnv1a;
use detent::media_watch::{
    position_changed, PlaybackClock, QueuedCommand, SeekPreview, TimelineClock, TimelineReading,
    TimelineSpan, TrackSelection,
};
pub use detent::media_watch::Media;
use detent::popup_seek::{Seek, SeekRange};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{mpsc, Arc, OnceLock};
use std::time::Instant;

pub use crate::platform::media::{refresh, start};

/// Cover sizes for the popup (42 px at 2x) and the knob.
pub const ART_POPUP: u32 = 84;
pub const ART_KNOB: u32 = 150;

#[derive(Clone, Copy, Debug)]
pub enum MediaKey {
    PlayPause,
    Next,
    Prev,
}

#[derive(Clone, Copy)]
pub(crate) enum MediaCommand {
    Key(MediaKey, u32),
    Seek { target: SeekTarget, track_id: u32, request_id: Option<u64> },
}

#[derive(Clone, Copy)]
pub(crate) enum Action {
    Key(MediaKey),
    Seek { target: i64, request_id: Option<u64> },
}

impl MediaCommand {
    pub(crate) fn resolve(self, range: Option<SeekRange>) -> Option<Action> {
        Some(match self {
            Self::Key(key, _) => Action::Key(key),
            Self::Seek { target, request_id, .. } => {
                let range = range?;
                let target = match target {
                    SeekTarget::RelativeMs(ms) => range.target(ms),
                    SeekTarget::AbsoluteTicks(ticks) => range.clamp_target(ticks),
                };
                Action::Seek { target, request_id }
            }
        })
    }

    fn expected_track(self) -> u32 {
        match self {
            Self::Key(_, expected) => expected,
            Self::Seek { track_id, .. } => track_id,
        }
    }

    pub(crate) fn reject(self) {
        if let Self::Seek { request_id: Some(id), .. } = self {
            crate::ui_do(move |_| crate::popup::reject_seek(id));
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum SeekTarget { RelativeMs(u32), AbsoluteTicks(i64) }

static COMMANDS: OnceLock<mpsc::SyncSender<QueuedCommand<MediaCommand>>> = OnceLock::new();

pub(crate) fn command_receiver() -> mpsc::Receiver<QueuedCommand<MediaCommand>> {
    let (tx, rx) = mpsc::sync_channel(16);
    let _ = COMMANDS.set(tx);
    rx
}

pub(crate) fn allows<S: Clone + Eq>(pending: QueuedCommand<MediaCommand>, selection: &TrackSelection<S>, now: Instant) -> bool {
    !pending.expired(now) && selection.allows(pending.command.expected_track())
}

pub fn same_popup_art(a: &Option<Arc<[u8]>>, b: &Option<Arc<[u8]>>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
        (None, None) => true,
        _ => false,
    }
}

/// Queues a media key for the track shown when the control was activated.
pub fn key_for(k: MediaKey, expected_track: u32) {
    queue_command(MediaCommand::Key(k, expected_track));
}

pub fn seek(position_ms: u32, expected_track: u32) {
    queue_command(MediaCommand::Seek { target: SeekTarget::RelativeMs(position_ms), track_id: expected_track, request_id: None });
}

pub fn seek_popup(seek: Seek) -> bool {
    queue_command(MediaCommand::Seek { target: SeekTarget::AbsoluteTicks(seek.target_ticks), track_id: seek.track_id, request_id: Some(seek.request_id) })
}

fn queue_command(command: MediaCommand) -> bool {
    if COMMANDS.get().is_some_and(|tx| tx.try_send(QueuedCommand::new(command, Instant::now())).is_ok()) {
        refresh();
        true
    } else {
        false
    }
}

/// The cover, center-cropped square: (RGBA at ART_POPUP, RGB565 LE at ART_KNOB)
#[derive(Clone)]
pub(crate) struct CoverArt { small: Arc<[u8]>, sharp: Arc<[u8]>, background: Arc<[u8]>, accent: u32, key: u64 }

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
pub(crate) struct ThumbnailCache {
    good: Option<(u64, CoverArt)>,
    rejected: Option<u64>,
}

impl ThumbnailCache {
    pub(crate) fn read(&mut self, bytes: &[u8]) -> Option<&CoverArt> {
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

#[derive(Default)]
pub(crate) struct PlaybackTimeline {
    clock: Option<TimelineClock>,
    preview: Option<SeekPreview>,
}

impl PlaybackTimeline {
    pub(crate) fn awaiting_seek(&self) -> bool {
        self.preview.as_ref().is_some_and(SeekPreview::awaiting_release)
    }

    pub(crate) fn preview_seek(&mut self, reading: &TimelineReading, target: i64, request: Option<u64>, now: Instant) {
        self.preview = Some(SeekPreview::new(self.preview.as_ref(), request, target,
            reading.timeline_stamp, reading.position_ticks, now));
    }

    pub(crate) fn observe(
        &mut self, reading: &TimelineReading, span: TimelineSpan, playing: bool, reported_rate: Option<f64>,
        delivered: Option<&Media>,
    ) -> (PlaybackClock, bool, Option<u64>) {
        let rate = if playing { reported_rate.unwrap_or(1.0) } else { 0.0 };
        let clock = reading.clock(span, rate, self.clock);
        self.clock = Some(clock);
        let (mut publish, mut readback) = (false, None);
        if let Some(seek) = self.preview.take() {
            let at = reading.measured_at;
            let sampled_ms = clock.playback.position_at(at);
            let published_ms = delivered.map_or(sampled_ms, |m| m.pos_at(at));
            (self.preview, publish, readback) = seek.observe(playing, reported_rate, reading.timeline_stamp,
                reading.position_ticks, at, (published_ms, sampled_ms));
        }
        (clock.playback, publish, readback)
    }
}

pub(crate) struct Sample {
    pub playing: bool,
    pub title: String,
    pub artist: String,
    pub source: String,
    pub seek_range: Option<SeekRange>,
    pub track_id: u32,
    pub seek_readback: Option<u64>,
    pub dur_ms: u32,
    pub clock: PlaybackClock,
    pub position_known: bool,
}

impl Sample {
    pub(crate) fn with_art(self, new_art: Option<&CoverArt>, cached_art: Option<&Media>, previous: Option<&Media>) -> Media {
        let Self { playing, title, artist, source, seek_range, track_id, seek_readback, dur_ms, clock, position_known } = self;
        let changed_art = new_art.filter(|a| {
            !cached_art.and_then(|m| m.art_rgb565.as_ref()).is_some_and(|old| Arc::ptr_eq(old, &a.sharp))
        });
        let (art_id, art_key, art_rgba, art_rgb565, background, accent) = if let Some(a) = changed_art {
            let id = fnv1a(fnv1a(0x811c_9dc5, title.as_bytes()), artist.as_bytes());
            let popup = previous.and_then(|m| m.art_rgba.as_ref())
                .filter(|old| old.as_ref() == a.small.as_ref())
                .cloned().unwrap_or_else(|| a.small.clone());
            (fnv1a(id, &a.sharp).max(1), Some(a.key), Some(popup), Some(a.sharp.clone()), Some(a.background.clone()), a.accent)
        } else if let Some(m) = cached_art {
            (m.art_id, m.art_key, m.art_rgba.clone(), m.art_rgb565.clone(), m.background.clone(), m.accent)
        } else {
            (0, None, None, None, None, 0xe0a126)
        };
        Media { playing, title, artist, source, seek_range, track_id, seek_readback,
            accent, background, dur_ms, clock, position_known, art_id, art_key, art_rgba, art_rgb565 }
    }
}

/// Compare with the last published sample so playing drift can accumulate.
pub(crate) fn changed(m: &Media, delivered: Option<&Media>, same_track: bool, at: Instant) -> bool {
    delivered.is_none_or(|l| {
        l.playing != m.playing
            || l.clock.rate != m.clock.rate
            || l.position_known != m.position_known
            || !same_track
            || l.art_id != m.art_id
            || l.art_key != m.art_key
            || !same_popup_art(&l.art_rgba, &m.art_rgba)
            || l.seek_range != m.seek_range
            || l.dur_ms != m.dur_ms
            || position_changed(m.clock.rate > 0.0, l.pos_at(at), m.pos_at(at))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
