use crate::media_watch::PlaybackClock;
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
        (self.position_ms(self.first), self.position_ms(self.last))
    }

    pub fn target(self, position_ms: u32) -> i64 {
        self.clamp_target(self.start.saturating_add(i64::from(position_ms) * TICKS_PER_MS))
    }

    pub fn clamp_target(self, target_ticks: i64) -> i64 {
        target_ticks.clamp(self.first, self.last)
    }

    fn position_ms(self, ticks: i64) -> u32 {
        u32::try_from(ticks.saturating_sub(self.start).max(0) / TICKS_PER_MS).unwrap_or(u32::MAX)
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
    pub clock: PlaybackClock,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Seek {
    pub target_ticks: i64,
    pub track_id: u32,
    pub request_id: u64,
}

#[derive(Clone, Copy)]
struct Preview {
    seek: Seek,
    clock: PlaybackClock,
}

#[derive(Default)]
pub struct Scrubber {
    current: Option<Timeline>,
    dragging: Option<Timeline>,
    pending: Option<Preview>,
    next_request: u64,
}

impl Scrubber {
    pub fn update(&mut self, timeline: Option<Timeline>, confirmed: Option<u64>) {
        self.current = timeline.filter(|t| t.track_id != 0);
        if self.current.is_none() { self.cancel(); }
        self.pending = self.pending.and_then(|mut preview| {
            let timeline = self.current.filter(|t| {
                t.track_id == preview.seek.track_id && confirmed != Some(preview.seek.request_id)
            })?;
            if preview.clock.rate != timeline.clock.rate {
                let at = timeline.clock.at.max(preview.clock.at);
                preview.clock = PlaybackClock { position_ms: preview.clock.position_at(at), at, rate: timeline.clock.rate };
            }
            Some(preview)
        });
    }

    pub fn visible(&self) -> bool { self.current.is_some() }

    pub fn start(&mut self) {
        if self.dragging.is_none() { self.dragging = self.current; }
    }

    pub fn cancel(&mut self) { self.dragging = None; }

    pub fn reject(&mut self, request_id: u64) {
        if self.pending.is_some_and(|p| p.seek.request_id == request_id) {
            self.pending = None;
        }
    }

    pub fn display(&self, now: Instant) -> Option<(SeekRange, u32)> {
        if self.dragging.is_some() { return None; }
        let timeline = self.current?;
        let range = timeline.range;
        let position = if let Some(preview) = self.pending {
            let elapsed_ticks = i64::from(preview.clock.position_at(now)) * TICKS_PER_MS;
            range.position_ms(range.clamp_target(preview.seek.target_ticks.saturating_add(elapsed_ticks)))
        } else {
            range.clamp(timeline.clock.position_at(now))
        };
        Some((range, position))
    }

    pub fn release(&mut self, position_ms: u32, now: Instant) -> Option<Seek> {
        let drag = self.dragging.take()?;
        let current = self.current.filter(|t| t.track_id == drag.track_id)?;
        self.next_request = self.next_request.wrapping_add(1);
        let seek = Seek { target_ticks: drag.range.target(position_ms), track_id: current.track_id, request_id: self.next_request };
        self.pending = Some(Preview { seek, clock: PlaybackClock { position_ms: 0, at: now, ..current.clock } });
        Some(seek)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn ms_range(first: u32, last: u32) -> SeekRange {
        SeekRange::new(0, 80_000_000, i64::from(first) * TICKS_PER_MS, i64::from(last) * TICKS_PER_MS).unwrap()
    }

    fn clock(position_ms: u32, rate: f64, at: Instant) -> PlaybackClock { PlaybackClock { position_ms, rate, at } }

    #[test]
    fn seek_tracks_pointer_down_and_discards_release_after_a_track_change() {
        let now = Instant::now();
        let first = Timeline { track_id: 1, range: ms_range(0, 6000), clock: clock(1000, 2.0, now) };
        let second = Timeline { track_id: 2, range: ms_range(0, 3000), clock: clock(1000, 0.0, now) };
        let mut seek = Scrubber::default();
        seek.update(Some(first), None);
        let later = now + Duration::from_secs(1);
        assert_eq!(seek.display(later), Some((first.range, 3000)));
        seek.start();
        assert!(seek.release(2000, now).is_some());
        assert_eq!(seek.display(later), Some((first.range, 4000)));
        seek.start();
        seek.update(Some(second), None);
        assert_eq!(seek.display(now), None);
        assert_eq!(seek.release(2000, now), None);
        assert_eq!(seek.display(now + Duration::from_secs(5)), Some((second.range, 1000)));
        seek.start();
        assert_eq!(seek.release(5000, now).unwrap().target_ticks, 3000 * TICKS_PER_MS);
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
        let initial = Timeline { track_id: 1, range, clock: clock(1000, 0.0, now) };
        let mut seek = Scrubber::default();
        seek.update(Some(initial), None);
        seek.start();
        let first = seek.release(2000, now).unwrap();
        assert_eq!(seek.display(now), Some((range, 2000)));
        seek.start();
        let second = seek.release(3000, now).unwrap();
        assert_ne!(first.request_id, second.request_id);
        seek.update(Some(Timeline { clock: clock(2000, 0.0, now), ..initial }), Some(first.request_id));
        assert_eq!(seek.display(now), Some((range, 3000)));
        seek.reject(first.request_id);
        assert_eq!(seek.display(now), Some((range, 3000)));
        seek.update(Some(Timeline { clock: clock(2990, 0.0, now), ..initial }), Some(second.request_id));
        assert_eq!(seek.display(now), Some((range, 2990)));
        seek.start();
        let rejected = seek.release(3990, now).unwrap();
        seek.reject(rejected.request_id);
        assert_eq!(seek.display(now), Some((range, 2990)));
    }

    #[test]
    fn pending_preview_holds_through_buffering_and_resumes_at_the_new_rate() {
        let released = Instant::now();
        let range = ms_range(0, 6000);
        let initial = Timeline { track_id: 1, range, clock: clock(1000, 1.0, released) };
        let mut seek = Scrubber::default();
        seek.update(Some(initial), None);
        seek.start();
        let request = seek.release(3000, released).unwrap();

        let stalled = released + Duration::from_millis(100);
        let resumed = released + Duration::from_millis(1900);
        seek.update(Some(Timeline { clock: clock(1100, 0.0, stalled), ..initial }), None);
        assert_eq!(seek.display(stalled), Some((range, 3100)));
        assert_eq!(seek.display(resumed), Some((range, 3100)));

        seek.update(Some(Timeline { clock: clock(1100, 2.0, resumed), ..initial }), None);
        assert_eq!(seek.display(resumed), Some((range, 3100)));
        let readback = resumed + Duration::from_millis(50);
        assert_eq!(seek.display(readback), Some((range, 3200)));
        seek.update(Some(Timeline { clock: clock(2980, 2.0, readback), ..initial }), Some(request.request_id));
        assert_eq!(seek.display(readback), Some((range, 2980)));
    }

    #[test]
    fn sliding_origin_preserves_the_selected_absolute_time() {
        let now = Instant::now();
        let ticks = |ms: i64| ms * TICKS_PER_MS;
        let original = SeekRange::new(ticks(10_000), ticks(50_000), ticks(12_000), ticks(50_000)).unwrap();
        let slid = SeekRange::new(ticks(20_000), ticks(60_000), ticks(20_000), ticks(60_000)).unwrap();
        let initial = Timeline { track_id: 1, range: original, clock: clock(4000, 0.0, now) };
        let mut scrubber = Scrubber::default();
        scrubber.update(Some(initial), None);
        scrubber.start();
        scrubber.update(Some(Timeline { range: slid, ..initial }), None);
        let seek = scrubber.release(25_000, now).unwrap();
        assert_eq!(slid.clamp_target(seek.target_ticks), ticks(35_000));
        assert_eq!(scrubber.display(now), Some((slid, 15_000)));
        let advanced = SeekRange::new(ticks(21_000), ticks(61_000), ticks(37_000), ticks(61_000)).unwrap();
        scrubber.update(Some(Timeline { range: advanced, ..initial }), None);
        assert_eq!(advanced.clamp_target(seek.target_ticks), ticks(37_000));
        assert_eq!(scrubber.display(now), Some((advanced, 16_000)));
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
        let initial = Timeline { track_id: 1, range: original, clock: clock(300, 0.0, now) };
        let mut seek = Scrubber::default();
        seek.update(Some(initial), None);
        assert_eq!(seek.display(now), Some((original, 1500)));
        seek.start();
        let shifted = SeekRange::new(start, end, 130_000_000, 170_000_000).unwrap();
        seek.update(Some(Timeline { range: shifted, ..initial }), None);
        let target = seek.release(1700, now).unwrap().target_ticks;
        assert_eq!(target, 117_000_000);
        assert_eq!(shifted.clamp_target(target), 130_000_000);
        assert_eq!(seek.display(now), Some((shifted, 3000)));
    }
}
