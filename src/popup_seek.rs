use std::time::Instant;

const TICKS_PER_MS: i64 = 10_000;

#[derive(Debug, PartialEq, Eq)]
pub enum CommandTimeline { Matches, Mismatch, Retry(TimelineSpan) }

#[derive(Clone)]
pub struct SelectedTrack<S> {
    pub session: S,
    pub id: u32,
    pub title: String,
    pub artist: String,
    pub span: TimelineSpan,
}

impl<S> SelectedTrack<S> {
    pub fn check_command(
        selected: &mut Option<Self>, id: u32, snapshot: Option<TimelineSpan>, sample: Option<TimelineSpan>, seeking: bool,
    ) -> CommandTimeline {
        let Some(current) = selected.as_ref().filter(|track| track.id == id) else { return CommandTimeline::Mismatch; };
        let Some(snapshot) = snapshot else { return CommandTimeline::Matches; };
        if current.span != snapshot { return CommandTimeline::Retry(current.span); }
        if sample.is_some_and(|span| !snapshot.matches_track(span)) {
            // Retire this ID before another queued command can see an unavailable timeline.
            *selected = None;
            return CommandTimeline::Mismatch;
        }
        if seeking && sample.is_none() { CommandTimeline::Mismatch } else { CommandTimeline::Matches }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimelineSpan {
    start: Option<i64>,
    end: Option<i64>,
    complete: Option<(i64, i64)>,
    pub duration_ms: u32,
}

impl TimelineSpan {
    pub fn new(start: Option<i64>, end: Option<i64>) -> Self {
        let ticks = end.unwrap_or(0).saturating_sub(start.unwrap_or(0)).max(0);
        let (start, end) = match (start, end) {
            (Some(start), Some(end)) if start >= end => (None, None),
            bounds => bounds,
        };
        Self {
            start,
            end,
            complete: start.zip(end),
            duration_ms: u32::try_from(ticks / TICKS_PER_MS).unwrap_or(u32::MAX),
        }
    }

    pub fn matches_track(self, other: Self) -> bool {
        if self.start.zip(other.end).is_some_and(|(start, end)| start >= end)
            || other.start.zip(self.end).is_some_and(|(start, end)| start >= end)
        {
            return false;
        }
        let (Some((start, end)), Some((other_start, other_end))) = (self.complete, other.complete) else {
            return !self.start.zip(other.start).is_some_and(|(start, other_start)| other_start < start);
        };
        if other_start < start { return false; }
        // A live window can advance its start while keeping or advancing its end.
        if other_start > start && other_end >= end { return true; }
        self.duration_ms == 0 || other.duration_ms == 0 || self.duration_ms.abs_diff(other.duration_ms) <= 3_000
    }

    pub fn observe_track(&mut self, sample: Self) -> bool {
        if !self.matches_track(sample) { return false; }
        if sample.complete.is_some() {
            *self = sample;
        } else {
            // Keep the latest bounds and retain the last complete sample for full-window comparisons.
            self.start = sample.start.or(self.start);
            self.end = sample.end.or(self.end);
        }
        true
    }
}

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
    pub position_ms: u32,
    pub playing: bool,
    pub measured_at: Instant,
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
    playing: bool,
    measured_at: Instant,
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
    pending: Option<Preview>,
    next_request: u64,
}

impl Scrubber {
    pub fn update(&mut self, timeline: Option<Timeline>, confirmed: Option<u64>) {
        self.current = timeline.filter(|t| t.track_id != 0);
        if self.current.is_none() { self.cancel(); }
        if let Some(preview) = self.pending {
            if confirmed == Some(preview.seek.request_id) || self.current.is_none_or(|t| t.track_id != preview.seek.track_id) {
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
        if self.pending.is_some_and(|p| p.seek.request_id == request_id) {
            self.pending = None;
        }
    }

    pub fn display(&self, now: Instant) -> Option<(SeekRange, u32)> {
        if self.dragging.is_some() { return None; }
        let timeline = self.current?;
        let range = timeline.range;
        let position = if let Some(preview) = self.pending {
            let elapsed = if preview.playing { now.saturating_duration_since(preview.measured_at).as_millis() } else { 0 };
            let elapsed_ticks = i64::try_from(elapsed * TICKS_PER_MS as u128).unwrap_or(i64::MAX);
            range.position_ms(range.clamp_target(preview.seek.target_ticks.saturating_add(elapsed_ticks)))
        } else {
            range.clamp(timeline.position_at(now))
        };
        Some((range, position))
    }

    pub fn release(&mut self, position_ms: u32, now: Instant) -> Option<Seek> {
        let drag = self.dragging.take()?;
        let current = self.current.filter(|t| t.track_id == drag.track_id)?;
        self.next_request = self.next_request.wrapping_add(1);
        let seek = Seek { target_ticks: drag.range.target(position_ms), track_id: current.track_id, request_id: self.next_request };
        self.pending = Some(Preview { seek, playing: current.playing, measured_at: now });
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
    fn sliding_origin_preserves_the_selected_absolute_time() {
        let now = Instant::now();
        let ticks = |ms: i64| ms * TICKS_PER_MS;
        let original = SeekRange::new(ticks(10_000), ticks(50_000), ticks(12_000), ticks(50_000)).unwrap();
        let slid = SeekRange::new(ticks(20_000), ticks(60_000), ticks(20_000), ticks(60_000)).unwrap();
        let initial = Timeline { track_id: 1, range: original, position_ms: 4000, playing: false, measured_at: now };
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
    fn advancing_only_the_start_preserves_an_overlapping_drag() {
        let now = Instant::now();
        let ticks = |ms: i64| ms * TICKS_PER_MS;
        let original = SeekRange::new(ticks(10_000), ticks(50_000), ticks(10_000), ticks(50_000)).unwrap();
        let fresh = SeekRange::new(ticks(20_000), ticks(50_000), ticks(20_000), ticks(50_000)).unwrap();
        let span = |start, end| TimelineSpan::new(Some(ticks(start)), Some(ticks(end)));
        let previous = span(10_000, 50_000);
        let current = span(20_000, 50_000);
        let initial = Timeline { track_id: 1, range: original, position_ms: 4000, playing: false, measured_at: now };
        let mut scrubber = Scrubber::default();
        scrubber.update(Some(initial), None);
        scrubber.start();
        let track_id = if previous.matches_track(current) { 1 } else { 2 };
        scrubber.update(Some(Timeline { track_id, range: fresh, ..initial }), None);
        let seek = scrubber.release(25_000, now).unwrap();
        assert_eq!(fresh.clamp_target(seek.target_ticks), ticks(35_000));
        assert_eq!(scrubber.display(now), Some((fresh, 15_000)));

        assert!(!previous.matches_track(span(10_000, 60_000)));
        assert!(!previous.matches_track(span(50_000, 60_000)));
    }

    #[test]
    fn resetting_the_origin_discards_the_drag_even_with_the_same_duration() {
        let now = Instant::now();
        let ticks = |ms: i64| ms * TICKS_PER_MS;
        let original = SeekRange::new(ticks(10_000), ticks(50_000), ticks(10_000), ticks(50_000)).unwrap();
        let previous = TimelineSpan::new(Some(ticks(10_000)), Some(ticks(50_000)));
        let initial = Timeline { track_id: 1, range: original, position_ms: 4000, playing: false, measured_at: now };
        for end in [40_000, 180_000] {
            let reset = SeekRange::new(0, ticks(end), 0, ticks(end)).unwrap();
            let current = TimelineSpan::new(Some(0), Some(ticks(end)));
            let mut scrubber = Scrubber::default();
            scrubber.update(Some(initial), None);
            scrubber.start();
            let track_id = if previous.matches_track(current) { 1 } else { 2 };
            scrubber.update(Some(Timeline { track_id, range: reset, ..initial }), None);
            assert_eq!(scrubber.release(25_000, now), None, "reset to 0-{end} ms");
            assert!(!previous.matches_track(current));
        }
    }

    #[test]
    fn disjoint_forward_windows_discard_the_drag_even_with_the_same_duration() {
        let now = Instant::now();
        let ticks = |ms: i64| ms * TICKS_PER_MS;
        let previous = TimelineSpan::new(Some(ticks(10_000)), Some(ticks(50_000)));
        let original = SeekRange::new(ticks(10_000), ticks(50_000), ticks(10_000), ticks(50_000)).unwrap();
        let initial = Timeline { track_id: 1, range: original, position_ms: 4000, playing: false, measured_at: now };
        for start in [60_000, 50_000] {
            let (first, last) = (ticks(start), ticks(start + 40_000));
            let current = TimelineSpan::new(Some(first), Some(last));
            let range = SeekRange::new(first, last, first, last).unwrap();
            let mut scrubber = Scrubber::default();
            scrubber.update(Some(initial), None);
            scrubber.start();
            let track_id = if previous.matches_track(current) { 1 } else { 2 };
            scrubber.update(Some(Timeline { track_id, range, ..initial }), None);
            assert_eq!(scrubber.release(25_000, now), None, "replacement starts at {start} ms");
        }
    }

    #[test]
    fn missing_bounds_do_not_erase_the_last_known_track_window() {
        let ticks = |seconds: i64| seconds * 1000 * TICKS_PER_MS;
        let span = |start, end| TimelineSpan::new(Some(ticks(start)), Some(ticks(end)));
        let original = span(10, 50);
        let replacement = span(60, 100);
        let overlap = span(15, 50);

        for missing in [TimelineSpan::new(None, None), TimelineSpan::new(None, Some(ticks(50))),
            TimelineSpan::new(Some(ticks(10)), None), span(0, 0)] {
            let mut selected = original;
            assert!(selected.observe_track(missing));
            assert!(!selected.matches_track(replacement));
            assert!(!selected.observe_track(replacement));
            assert!(selected.observe_track(overlap));
            assert!(!selected.matches_track(original));

            let mut selected = missing;
            assert!(selected.observe_track(original));
            assert!(!selected.matches_track(replacement));
        }
    }

    #[test]
    fn partial_timeline_endpoints_can_rule_out_the_selected_track() {
        let ticks = |seconds: i64| seconds * 1000 * TICKS_PER_MS;
        let full = TimelineSpan::new(Some(ticks(10)), Some(ticks(50)));
        let missing = TimelineSpan::new(None, None);
        for partial in [
            TimelineSpan::new(None, Some(ticks(8))),
            TimelineSpan::new(None, Some(ticks(10))),
            TimelineSpan::new(Some(ticks(50)), None),
            TimelineSpan::new(Some(ticks(60)), None),
        ] {
            let mut selected = full;
            assert!(selected.observe_track(missing));
            assert!(!selected.observe_track(partial), "{partial:?}");

            let mut selected = missing;
            assert!(selected.observe_track(partial));
            assert!(selected.observe_track(missing));
            assert!(!selected.observe_track(full), "{partial:?}");
        }

        let mut selected = full;
        assert!(selected.observe_track(TimelineSpan::new(None, Some(ticks(40)))));
        assert!(selected.observe_track(TimelineSpan::new(Some(ticks(15)), None)));
        assert!(selected.observe_track(TimelineSpan::new(Some(ticks(12)), Some(ticks(50)))));
    }

    #[test]
    fn a_partial_origin_reset_cannot_hide_an_incompatible_end() {
        let ticks = |seconds: i64| seconds * 1000 * TICKS_PER_MS;
        let mut selected = TimelineSpan::new(Some(ticks(10)), Some(ticks(50)));
        let reset = TimelineSpan::new(Some(0), None);
        let short = TimelineSpan::new(None, Some(ticks(8)));

        assert!(!selected.observe_track(reset));
        assert!(!selected.observe_track(short));

        assert!(selected.observe_track(TimelineSpan::new(Some(ticks(20)), None)));
        assert!(!selected.observe_track(TimelineSpan::new(Some(ticks(15)), None)));
    }

    #[test]
    fn newer_partial_endpoints_replace_older_ones() {
        let ticks = |seconds: i64| seconds * 1000 * TICKS_PER_MS;
        let start = |seconds| TimelineSpan::new(Some(ticks(seconds)), None);
        let end = |seconds| TimelineSpan::new(None, Some(ticks(seconds)));
        let span = |first, last| TimelineSpan::new(Some(ticks(first)), Some(ticks(last)));
        let mut selected = span(10, 50);
        assert!(selected.observe_track(start(30)));
        assert!(!selected.observe_track(end(20)));

        let mut selected = end(50);
        assert!(selected.observe_track(end(90)));
        assert!(selected.observe_track(span(60, 100)));

        let mut selected = span(10, 50);
        assert!(selected.observe_track(start(20)));
        assert!(!selected.observe_track(span(10, 60)));
        assert!(selected.observe_track(span(20, 60)));
    }

    #[test]
    fn track_bound_keys_reject_a_disjoint_live_timeline() {
        use CommandTimeline::*;
        let ticks = |seconds: i64| seconds * 1000 * TICKS_PER_MS;
        let span = TimelineSpan::new(Some(ticks(10)), Some(ticks(50)));
        let replacement = TimelineSpan::new(None, Some(ticks(8)));
        let overlap = TimelineSpan::new(None, Some(ticks(40)));
        let mut selected = Some(selected_track(span));

        assert_eq!(SelectedTrack::check_command(&mut selected, 1, Some(span), Some(overlap), false), Matches);
        assert_eq!(SelectedTrack::check_command(&mut selected, 1, Some(span), None, false), Matches);
        assert_eq!(SelectedTrack::check_command(&mut selected, 1, Some(span), None, true), Mismatch);
        assert_eq!(SelectedTrack::check_command(&mut selected, 1, Some(span), Some(replacement), false), Mismatch);
    }

    #[test]
    fn commands_reread_the_timeline_if_the_watcher_advanced_it() {
        use CommandTimeline::*;
        let ticks = |seconds: i64| seconds * 1000 * TICKS_PER_MS;
        let span = |start, end| TimelineSpan::new(Some(ticks(start)), Some(ticks(end)));
        let before = span(10, 50);
        let current = span(11, 51);

        for seeking in [false, true] {
            let mut selected = Some(selected_track(current));
            assert_eq!(SelectedTrack::check_command(&mut selected, 1, Some(before), Some(before), seeking), Retry(current));
            assert_eq!(SelectedTrack::check_command(&mut selected, 1, Some(current), Some(span(12, 52)), seeking), Matches);
            assert_eq!(SelectedTrack::check_command(&mut selected, 1, Some(current), Some(span(0, 8)), seeking), Mismatch);
        }
    }

    #[test]
    fn a_replaced_selection_blocks_the_next_queued_key_even_without_a_timeline() {
        use CommandTimeline::*;
        let ticks = |seconds: i64| seconds * 1000 * TICKS_PER_MS;
        let snapshot = TimelineSpan::new(Some(ticks(10)), Some(ticks(50)));
        let replacement = TimelineSpan::new(None, Some(ticks(8)));
        let track = selected_track(snapshot);
        let mut selected = Some(track.clone());

        assert_eq!(SelectedTrack::check_command(&mut selected, 1, Some(snapshot), Some(replacement), false), Mismatch);
        assert_eq!(SelectedTrack::check_command(&mut selected, 1, Some(snapshot), None, false), Mismatch);
        assert!(selected.is_none());

        selected = Some(SelectedTrack { id: 2, span: replacement, ..track });
        assert_eq!(SelectedTrack::check_command(&mut selected, 1, Some(snapshot), Some(replacement), false), Mismatch);
        assert_eq!(SelectedTrack::check_command(&mut selected, 2, Some(replacement), None, true), Mismatch);
        assert_eq!(SelectedTrack::check_command(&mut selected, 2, Some(replacement), None, false), Matches);
    }

    fn selected_track(span: TimelineSpan) -> SelectedTrack<()> {
        SelectedTrack { session: (), id: 1, title: "Song".into(), artist: "Artist".into(), span }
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
        let target = seek.release(1700, now).unwrap().target_ticks;
        assert_eq!(target, 117_000_000);
        assert_eq!(shifted.clamp_target(target), 130_000_000);
        assert_eq!(seek.display(now), Some((shifted, 3000)));
    }
}
