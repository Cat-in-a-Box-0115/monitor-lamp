use std::time::Instant;

const TICKS_PER_MS: i64 = 10_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SeekRange {
    start: i64,
    first: i64,
    last: i64,
}

impl SeekRange {
    pub fn new(start: i64, end: i64, minimum: i64, maximum: i64) -> Option<Self> {
        let range = Self { start, first: minimum.max(start), last: maximum.min(end) };
        let (first, last) = range.milliseconds();
        (first < last).then_some(range)
    }

    pub fn milliseconds(self) -> (u32, u32) {
        let ms = |ticks: i64| {
            u32::try_from(ticks.saturating_sub(self.start).max(0) / TICKS_PER_MS).unwrap_or(u32::MAX)
        };
        (ms(self.first), ms(self.last))
    }

    pub fn target(self, position_ms: u32) -> i64 {
        self.start.saturating_add(i64::from(position_ms) * TICKS_PER_MS).clamp(self.first, self.last)
    }

    fn clamp(self, position_ms: u32) -> u32 {
        let (first, last) = self.milliseconds();
        position_ms.clamp(first, last)
    }
}

#[derive(Clone, Copy)]
pub struct Timeline {
    pub track_id: u32,
    pub range: SeekRange,
    pub position_ms: u32,
    pub playing: bool,
    pub measured_at: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Seek {
    pub position_ms: u32,
    pub track_id: u32,
    pub request_id: u64,
}

impl Timeline {
    fn position_at(self, now: Instant) -> u32 {
        let elapsed = if self.playing { now.saturating_duration_since(self.measured_at).as_millis() } else { 0 };
        (u128::from(self.position_ms) + elapsed).min(u128::from(u32::MAX)) as u32
    }
}

#[derive(Default)]
pub struct Scrubber {
    current: Option<Timeline>,
    dragging: Option<Timeline>,
    pending: Option<(u64, Timeline)>,
    next_request: u64,
}

impl Scrubber {
    pub fn update(&mut self, timeline: Option<Timeline>, confirmed: Option<u64>) {
        self.current = timeline.filter(|t| t.track_id != 0);
        if self.current.is_none() { self.cancel(); }
        if let Some((id, preview)) = self.pending {
            if confirmed == Some(id) || self.current.is_none_or(|t| t.track_id != preview.track_id) {
                self.pending = None;
            }
        }
    }

    pub fn visible(&self) -> bool { self.current.is_some() }

    pub fn start(&mut self) {
        if self.dragging.is_none() { self.dragging = self.current; }
    }

    pub fn cancel(&mut self) { self.dragging = None; }

    pub fn reject(&mut self, request_id: u64) {
        if self.pending.is_some_and(|(id, _)| id == request_id) {
            self.pending = None;
        }
    }

    pub fn display(&self, now: Instant) -> Option<(SeekRange, u32)> {
        if self.dragging.is_some() { return None; }
        let timeline = self.current?;
        let position = self.pending.map_or(timeline, |(_, preview)| preview).position_at(now);
        Some((timeline.range, timeline.range.clamp(position)))
    }

    pub fn release(&mut self, position_ms: u32, now: Instant) -> Option<Seek> {
        let drag = self.dragging.take()?;
        let current = self.current.filter(|t| t.track_id == drag.track_id)?;
        let position_ms = current.range.clamp(drag.range.clamp(position_ms));
        self.next_request = self.next_request.wrapping_add(1);
        self.pending = Some((self.next_request, Timeline { position_ms, measured_at: now, ..current }));
        Some(Seek { position_ms, track_id: current.track_id, request_id: self.next_request })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn ms_range(first: u32, last: u32) -> SeekRange {
        SeekRange::new(0, 80_000_000, i64::from(first) * TICKS_PER_MS, i64::from(last) * TICKS_PER_MS).unwrap()
    }

    #[test]
    fn seek_tracks_pointer_down_and_discards_release_after_a_track_change() {
        let now = Instant::now();
        let first = Timeline { track_id: 1, range: ms_range(0, 6000), position_ms: 1000, playing: true, measured_at: now };
        let second = Timeline { track_id: 2, range: ms_range(0, 3000), playing: false, ..first };
        let mut seek = Scrubber::default();
        seek.update(Some(first), None);
        assert_eq!(seek.display(now + Duration::from_secs(2)), Some((first.range, 3000)));
        seek.start();
        seek.update(Some(second), None);
        assert_eq!(seek.display(now), None);
        assert_eq!(seek.release(2000, now), None);
        assert_eq!(seek.display(now + Duration::from_secs(5)), Some((second.range, 1000)));
        seek.start();
        assert_eq!(seek.release(5000, now).unwrap().position_ms, 3000);
        seek.start();
        seek.update(None, None);
        assert!(!seek.visible());
        seek.update(Some(second), None);
        assert_eq!(seek.release(500, now), None);
    }

    #[test]
    fn repeated_steps_build_on_the_preview_until_the_latest_readback() {
        let now = Instant::now();
        let range = ms_range(0, 6000);
        let initial = Timeline { track_id: 1, range, position_ms: 1000, playing: false, measured_at: now };
        let mut seek = Scrubber::default();
        seek.update(Some(initial), None);
        seek.start();
        let first = seek.release(2000, now).unwrap();
        assert_eq!(seek.display(now), Some((range, 2000)));
        seek.start();
        let second = seek.release(3000, now).unwrap();
        assert_ne!(first.request_id, second.request_id);
        seek.update(Some(Timeline { position_ms: 2000, ..initial }), Some(first.request_id));
        assert_eq!(seek.display(now), Some((range, 3000)));
        seek.reject(first.request_id);
        assert_eq!(seek.display(now), Some((range, 3000)));
        seek.update(Some(Timeline { position_ms: 2990, ..initial }), Some(second.request_id));
        assert_eq!(seek.display(now), Some((range, 2990)));
        seek.start();
        let rejected = seek.release(3990, now).unwrap();
        seek.reject(rejected.request_id);
        assert_eq!(seek.display(now), Some((range, 2990)));
    }

    #[test]
    fn limited_seek_range_clamps_display_release_and_dispatch() {
        let start = 100_000_000;
        let end = 180_000_000;
        let original = SeekRange::new(start, end, 115_001_000, 155_000_000).unwrap();
        assert_eq!(original.milliseconds(), (1500, 5500));
        assert_eq!(original.target(0), 115_001_000);
        assert_eq!(original.target(u32::MAX), 155_000_000);
        assert!(SeekRange::new(start, end, 200_000_000, 220_000_000).is_none());
        assert!(SeekRange::new(start, end, 0, 0).is_none());

        let now = Instant::now();
        let initial = Timeline { track_id: 1, range: original, position_ms: 300, playing: false, measured_at: now };
        let mut seek = Scrubber::default();
        seek.update(Some(initial), None);
        assert_eq!(seek.display(now), Some((original, 1500)));
        seek.start();
        let shifted = SeekRange::new(start, end, 130_000_000, 170_000_000).unwrap();
        seek.update(Some(Timeline { range: shifted, ..initial }), None);
        assert_eq!(seek.release(1700, now).unwrap().position_ms, 3000);
        assert_eq!(shifted.target(1700), 130_000_000);
    }
}
