use std::time::{Duration, Instant};

const ACTIVE_RESCAN: Duration = Duration::from_secs(1);
const IDLE_RESCAN: Duration = Duration::from_secs(5);
const SEEK_TIMEOUT: Duration = Duration::from_secs(2);
const TICKS_PER_SECOND: i64 = 10_000_000;
pub const INITIAL_ART_WAIT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy)]
pub struct TimelineSpan {
    start: Option<i64>,
    end: Option<i64>,
}

impl TimelineSpan {
    pub fn new(start: Option<i64>, end: Option<i64>) -> Self {
        match (start, end) {
            (Some(start), Some(end)) if start >= end => Self { start: None, end: None },
            _ => Self { start, end },
        }
    }

    pub fn duration_ms(self) -> u32 {
        let ticks = self.end.unwrap_or(0).saturating_sub(self.start.unwrap_or(0)).max(0);
        u32::try_from(ticks / 10_000).unwrap_or(u32::MAX)
    }

    fn complete(self) -> Option<(i64, i64)> { self.start.zip(self.end) }
}

struct Track<S> {
    session: S,
    title: String,
    artist: String,
    bounds: TimelineSpan,
    complete: Option<(i64, i64)>,
}

impl<S> Track<S> {
    fn observe_bounds(&mut self, sample: TimelineSpan) -> bool {
        let previous = self.bounds;
        if sample.start.zip(previous.start).is_some_and(|(new, old)| new < old)
            || sample.start.zip(previous.end).is_some_and(|(start, end)| start >= end)
            || previous.start.zip(sample.end).is_some_and(|(start, end)| start >= end)
        {
            return false;
        }
        if let (Some((start, end)), Some((new_start, new_end))) = (self.complete, sample.complete()) {
            // A live window can advance its start while keeping or advancing its end.
            let sliding = new_start > start && new_end >= end;
            if !sliding && end.abs_diff(start).abs_diff(new_end.abs_diff(new_start)) > 3 * TICKS_PER_SECOND as u64 {
                return false;
            }
        }
        self.bounds.start = sample.start.or(previous.start);
        self.bounds.end = sample.end.or(previous.end);
        self.complete = sample.complete().or(self.complete);
        true
    }
}

/// The watcher applies every observation here, in read order, before dispatching a command.
pub struct TrackSelection<S> {
    generation: u32,
    current: Option<Track<S>>,
}

impl<S> Default for TrackSelection<S> {
    fn default() -> Self { Self { generation: 0, current: None } }
}

impl<S: Clone + Eq> TrackSelection<S> {
    pub fn observe(&mut self, session: &S, title: &str, artist: &str, span: TimelineSpan) -> u32 {
        let same = self.current.as_mut().is_some_and(|track| {
            &track.session == session && track.title == title && track.artist == artist && track.observe_bounds(span)
        });
        if !same {
            self.generation = self.generation.wrapping_add(1).max(1);
            self.current = Some(Track { session: session.clone(), title: title.into(), artist: artist.into(),
                bounds: span, complete: span.complete() });
        }
        self.generation
    }

    pub fn clear(&mut self) { self.current = None; }

    pub fn allows(&self, expected: Option<u32>) -> bool {
        self.current.is_some() && expected.is_none_or(|id| id == self.generation)
    }
}

pub struct SeekReadback {
    pub track_id: u32,
    pub request_id: Option<u64>,
    previous_stamp: Option<i64>,
    initial_position: Option<i64>,
    last_published_position: Option<i64>,
    target: i64,
    superseded: Vec<SupersededSeek>,
    first_accepted_at: Instant,
    deadline: Option<Instant>,
}

struct SupersededSeek {
    target: i64,
    initial_position: Option<i64>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum SeekUpdate { Waiting, Intermediate, TimedOut, Readback }

#[derive(Default)]
pub struct SeekReadbacks {
    latest: Option<SeekReadback>,
    confirmed_at: Option<Instant>,
}

impl SeekReadbacks {
    pub fn accept(&mut self, seek: SeekReadback) {
        // A merged group can begin while confirmed history is still recent.
        if self.confirmed_at.take().is_some_and(|at| seek.first_accepted_at.saturating_duration_since(at) > SEEK_TIMEOUT) {
            self.latest = None;
        }
        self.latest = Some(seek.after(self.latest.take()));
    }

    pub fn reset(&mut self) { *self = Self::default(); }

    pub fn awaiting_preview(&self) -> bool {
        self.latest.as_ref().is_some_and(SeekReadback::awaiting_preview)
    }

    pub fn observe(&mut self, track_id: u32, stamp: Option<i64>, position: Option<i64>, now: Instant) -> (SeekUpdate, Option<u64>) {
        if self.latest.as_ref().is_some_and(|seek| seek.track_id != track_id) { self.reset(); }
        if self.confirmed_at.is_some() { return (SeekUpdate::Waiting, None); }
        let Some(seek) = self.latest.as_mut() else { return (SeekUpdate::Waiting, None); };
        let update = seek.observe(stamp, position, now);
        let request_id = match update {
            SeekUpdate::Readback => {
                self.confirmed_at = Some(now);
                seek.deadline = None;
                seek.request_id.take()
            }
            SeekUpdate::TimedOut => seek.request_id.take(),
            SeekUpdate::Waiting | SeekUpdate::Intermediate => None,
        };
        (update, request_id)
    }
}

// Some players truncate or round fractional positions to whole seconds.
fn readback_distance(position: i64, reference: i64) -> u64 {
    if position % TICKS_PER_SECOND != 0 { return position.abs_diff(reference); }
    let second = position / TICKS_PER_SECOND;
    let truncated = reference.div_euclid(TICKS_PER_SECOND);
    let rounded = truncated + i64::from(reference.rem_euclid(TICKS_PER_SECOND) >= TICKS_PER_SECOND / 2);
    second.abs_diff(truncated).min(second.abs_diff(rounded))
}

impl SeekReadback {
    pub fn new(track_id: u32, request_id: Option<u64>, previous_stamp: Option<i64>, initial_position: Option<i64>, target: i64, now: Instant) -> Self {
        Self { track_id, request_id, previous_stamp, initial_position, last_published_position: initial_position,
            target, superseded: Vec::new(), first_accepted_at: now, deadline: Some(now + SEEK_TIMEOUT) }
    }

    pub fn awaiting_preview(&self) -> bool {
        self.deadline.is_some()
    }

    pub fn observe(&mut self, stamp: Option<i64>, position: Option<i64>, now: Instant) -> SeekUpdate {
        let fits_superseded = |position: i64| {
            self.superseded.iter().any(|old| {
                let distance = readback_distance(position, old.target);
                old.target != self.target && (distance == 0 || distance < readback_distance(position, self.target))
            })
        };
        if position == Some(self.target) && !fits_superseded(self.target) { return SeekUpdate::Readback; }
        // A timeout releases the preview, but a late position still bypasses the drift filter.
        let mut update = SeekUpdate::Waiting;
        if let Some(position) = position.filter(|&p| Some(p) != self.last_published_position) {
            if self.deadline.is_none() || stamp > self.previous_stamp {
                // The pre-seek position and echoes of superseded seeks can be displayed
                // while we continue waiting for evidence of the latest seek.
                let matches_start = |start: Option<i64>| start.is_some_and(|start| readback_distance(position, start) == 0);
                let starting_position = matches_start(self.initial_position)
                    || self.superseded.iter().any(|old| matches_start(old.initial_position));
                if !starting_position && !fits_superseded(position) {
                    return SeekUpdate::Readback;
                }
                self.last_published_position = Some(position);
                self.previous_stamp = self.previous_stamp.max(stamp);
                update = SeekUpdate::Intermediate;
            }
        }
        if self.deadline.is_some_and(|deadline| now >= deadline) {
            self.deadline = None;
            // The watcher publishes this position when it releases the preview.
            self.last_published_position = position;
            SeekUpdate::TimedOut
        } else {
            update
        }
    }

    /// A seek from the knob can advance the timeline while a popup seek is awaiting readback.
    pub fn after(mut self, previous: Option<Self>) -> Self {
        if let Some(mut previous) = previous.filter(|p| p.track_id == self.track_id) {
            self.request_id = self.request_id.or(previous.request_id);
            self.first_accepted_at = self.first_accepted_at.min(previous.first_accepted_at);
            previous.superseded.push(SupersededSeek {
                target: previous.target,
                initial_position: previous.initial_position,
            });
            previous.superseded.append(&mut self.superseded);
            // Bound the history to the size of a burst in the media command queue.
            let excess = previous.superseded.len().saturating_sub(16);
            previous.superseded.drain(..excess);
            self.superseded = previous.superseded;
        }
        self
    }
}

pub fn rescan_delay(
    now: Instant, playing: bool, art_pending_until: Option<Instant>, art_retry: Option<Instant>,
) -> Duration {
    let interval = if playing || art_pending_until.is_some_and(|until| until > now) {
        ACTIVE_RESCAN
    } else {
        IDLE_RESCAN
    };
    art_retry.map_or(interval, |retry| interval.min(retry.saturating_duration_since(now)))
}

/// Keeps each successful registration even when other handlers fail to attach.
pub struct Subscriptions<S, T> {
    source: S,
    handlers: Vec<(T, fn(&S, T))>,
}

impl<S, T> Subscriptions<S, T> {
    pub fn new(source: S) -> Self {
        Self { source, handlers: Vec::new() }
    }

    pub fn source(&self) -> &S {
        &self.source
    }

    pub fn keep(&mut self, token: Option<T>, remove: fn(&S, T)) {
        if let Some(token) = token {
            self.handlers.push((token, remove));
        }
    }
}

impl<S, T> Drop for Subscriptions<S, T> {
    fn drop(&mut self) {
        for (token, remove) in self.handlers.drain(..) {
            remove(&self.source, token);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    #[test]
    fn drops_every_successful_partial_registration() {
        let removed = Rc::new(RefCell::new(Vec::new()));
        let mut subscriptions = Subscriptions::new(removed.clone());
        subscriptions.keep(Some(1), |removed, token| removed.borrow_mut().push(token));
        subscriptions.keep(None, |_, _| panic!("failed registration must not be removed"));
        subscriptions.keep(Some(3), |removed, token| removed.borrow_mut().push(token));
        assert!(removed.borrow().is_empty());
        drop(subscriptions);
        assert_eq!(*removed.borrow(), [1, 3]);
    }

    #[test]
    fn waits_longer_only_when_idle_without_pending_art() {
        let now = Instant::now();
        assert_eq!(rescan_delay(now, false, None, None), IDLE_RESCAN);
        assert_eq!(rescan_delay(now, true, None, None), ACTIVE_RESCAN);
        let initial_art = now + INITIAL_ART_WAIT;
        assert_eq!(rescan_delay(now, false, Some(initial_art), None), ACTIVE_RESCAN);
        assert_eq!(rescan_delay(initial_art, false, Some(initial_art), None), IDLE_RESCAN);
        let retry = Duration::from_millis(350);
        assert_eq!(rescan_delay(now, false, None, Some(now + retry)), retry);
    }

    fn bounds(start: Option<i64>, end: Option<i64>) -> TimelineSpan {
        TimelineSpan::new(start.map(|s| s * TICKS_PER_SECOND), end.map(|s| s * TICKS_PER_SECOND))
    }

    fn full(start: i64, end: i64) -> TimelineSpan { bounds(Some(start), Some(end)) }

    fn watch(selection: &mut TrackSelection<u8>, span: TimelineSpan) -> u32 {
        selection.observe(&1, "Song", "Artist", span)
    }

    #[test]
    fn session_or_metadata_replacement_invalidates_queued_commands_even_with_the_same_bounds() {
        let span = full(10, 50);
        for (session, title, artist) in [(2, "Song", "Artist"), (1, "New song", "Artist"), (1, "Song", "New artist")] {
            let mut selection = TrackSelection::default();
            let queued = watch(&mut selection, span);
            let replacement = selection.observe(&session, title, artist, span);
            assert!(!selection.allows(Some(queued)));
            assert!(selection.allows(Some(replacement)));
            selection.clear();
            assert!(!selection.allows(None));
            assert_ne!(watch(&mut selection, span), replacement);
        }
    }

    #[test]
    fn sliding_windows_keep_queued_commands_valid_across_repeated_observations() {
        let mut selection = TrackSelection::default();
        let queued = watch(&mut selection, full(10, 50));
        watch(&mut selection, full(15, 50));
        assert!(selection.allows(Some(queued)));
        for shift in 1..=64 {
            watch(&mut selection, full(15 + shift, 50 + shift));
            assert!(selection.allows(Some(queued)));
        }
    }

    #[test]
    fn missing_bounds_preserve_evidence_for_disjoint_or_touching_windows() {
        for missing in [bounds(None, None), bounds(None, Some(50)), bounds(Some(10), None), full(0, 0)] {
            for replacement in [full(50, 90), full(60, 100)] {
                let mut selection = TrackSelection::default();
                let queued = watch(&mut selection, full(10, 50));
                watch(&mut selection, missing);
                assert!(selection.allows(Some(queued)));
                watch(&mut selection, full(15, 50));
                assert!(selection.allows(Some(queued)));
                watch(&mut selection, replacement);
                assert!(!selection.allows(Some(queued)));
            }
        }
    }

    #[test]
    fn an_incompatible_partial_read_retires_the_generation_for_the_whole_queue() {
        for before in [full(10, 50), full(11, 51)] {
            for replacement in [bounds(None, Some(8)), bounds(None, Some(10)), bounds(Some(51), None)] {
                let mut selection = TrackSelection::default();
                let queued = watch(&mut selection, full(10, 50));
                watch(&mut selection, before);
                watch(&mut selection, replacement);
                assert!(!selection.allows(Some(queued)));
                // The second command can't revive that generation when its read has no bounds.
                watch(&mut selection, bounds(None, None));
                assert!(!selection.allows(Some(queued)));
            }
        }
    }

    #[test]
    fn a_new_partial_start_rules_out_both_a_disjoint_end_and_a_backward_complete_window() {
        for replacement in [bounds(None, Some(20)), bounds(Some(10), None), full(10, 50)] {
            let mut selection = TrackSelection::default();
            let queued = watch(&mut selection, full(10, 50));
            watch(&mut selection, bounds(Some(30), None));
            assert!(selection.allows(Some(queued)));
            watch(&mut selection, replacement);
            assert!(!selection.allows(Some(queued)));
        }
    }

    #[test]
    fn backward_origins_retire_the_generation_with_or_without_an_end() {
        for reset in [bounds(Some(0), None), full(0, 40), full(0, 180)] {
            let mut selection = TrackSelection::default();
            let queued = watch(&mut selection, full(10, 50));
            watch(&mut selection, reset);
            assert!(!selection.allows(Some(queued)));
            watch(&mut selection, bounds(None, Some(8)));
            assert!(!selection.allows(Some(queued)));
        }
    }

    #[test]
    fn a_new_partial_end_replaces_older_evidence() {
        let mut selection = TrackSelection::default();
        let queued = watch(&mut selection, bounds(None, Some(50)));
        watch(&mut selection, bounds(None, Some(90)));
        watch(&mut selection, full(60, 100));
        assert!(selection.allows(Some(queued)));
    }

    #[test]
    fn complete_windows_still_detect_duration_changes_after_partial_reads() {
        for (end, compatible) in [(53, true), (54, false)] {
            let mut selection = TrackSelection::default();
            let queued = watch(&mut selection, full(10, 50));
            watch(&mut selection, bounds(None, Some(53)));
            watch(&mut selection, full(10, end));
            assert_eq!(selection.allows(Some(queued)), compatible);
        }
    }

    #[test]
    fn delayed_paused_seek_still_delivers_the_next_changed_position() {
        let now = Instant::now();
        let old = 10_000_000;
        let target = old + 10_000_000;
        let mut pending = SeekReadback::new(7, Some(2), Some(100), Some(old), target, now);
        let timeout = now + Duration::from_secs(2);
        assert_eq!(pending.observe(Some(101), Some(old), now), SeekUpdate::Waiting);
        assert_eq!(pending.observe(Some(100), Some(old), timeout), SeekUpdate::TimedOut);
        assert!(!pending.awaiting_preview());
        assert_eq!(pending.observe(Some(101), Some(old), timeout), SeekUpdate::Waiting);
        assert_eq!(pending.observe(Some(100), Some(target - 20_000), timeout), SeekUpdate::Readback);
    }

    #[test]
    fn overlapping_paused_seeks_wait_for_the_latest_position() {
        let now = Instant::now();
        let seconds = |s: i64| s * 10_000_000;
        let timeout = now + Duration::from_secs(2);

        let newest = || SeekReadback::new(7, Some(2), Some(100), Some(seconds(10)), seconds(12), now)
            .after(Some(SeekReadback::new(7, Some(1), Some(100), Some(seconds(10)), seconds(11), now)));
        let mut second = newest();
        assert_eq!(second.observe(Some(101), Some(seconds(11)), now), SeekUpdate::Intermediate);
        assert_eq!(second.observe(Some(102), Some(seconds(12)), now), SeekUpdate::Readback);
        assert_eq!(second.request_id, Some(2));

        let mut delayed = newest();
        assert_eq!(delayed.observe(Some(100), Some(seconds(10)), timeout), SeekUpdate::TimedOut);
        assert_eq!(delayed.observe(Some(101), Some(seconds(11) + 20_000), timeout), SeekUpdate::Intermediate);
        assert_eq!(delayed.observe(Some(102), Some(seconds(12) - 20_000), timeout), SeekUpdate::Readback);
    }

    #[test]
    fn overlapping_fractional_seeks_handle_whole_second_readbacks() {
        let now = Instant::now();
        let timeout = now + Duration::from_secs(2);
        let ms = |ms: i64| ms * 10_000;
        let newest = || SeekReadback::new(7, Some(2), Some(100), Some(ms(10_000)), ms(11_900), now)
            .after(Some(SeekReadback::new(7, Some(1), Some(100), Some(ms(10_000)), ms(12_900), now)));

        let mut pending = newest();
        assert_eq!(pending.observe(Some(101), Some(ms(12_000)), now), SeekUpdate::Intermediate);
        assert!(pending.awaiting_preview());
        assert_eq!(pending.observe(Some(102), Some(ms(11_000)), now), SeekUpdate::Readback);
        assert_eq!(pending.request_id, Some(2));

        let mut delayed = newest();
        assert_eq!(delayed.observe(Some(100), Some(ms(10_000)), timeout), SeekUpdate::TimedOut);
        assert_eq!(delayed.observe(Some(100), Some(ms(12_000)), timeout), SeekUpdate::Intermediate);
        assert_eq!(delayed.observe(Some(100), Some(ms(11_000)), timeout), SeekUpdate::Readback);
    }

    #[test]
    fn whole_second_readbacks_keep_ambiguous_seeks_pending() {
        let now = Instant::now();
        let timeout = now + Duration::from_secs(2);
        let ms = |ms: i64| ms * 10_000;
        for (old, target, first, last, last_update) in [
            (12_000, 12_900, 12_000, 12_900, SeekUpdate::Readback),
            (11_800, 11_200, 12_000, 11_000, SeekUpdate::Intermediate),
            (11_800, 11_000, 11_000, 11_010, SeekUpdate::Readback),
        ] {
            for delayed in [false, true] {
                let mut pending = SeekReadback::new(7, Some(2), Some(100), Some(ms(10_000)), ms(target), now)
                    .after(Some(SeekReadback::new(7, Some(1), Some(100), Some(ms(10_000)), ms(old), now)));
                let (observed_at, first_stamp, last_stamp) = if delayed {
                    assert_eq!(pending.observe(Some(100), Some(ms(10_000)), timeout), SeekUpdate::TimedOut);
                    (timeout, 100, 100)
                } else {
                    (now, 101, 102)
                };
                assert_eq!(pending.observe(Some(first_stamp), Some(ms(first)), observed_at), SeekUpdate::Intermediate,
                    "first report for {old} -> {target}, delayed={delayed}");
                assert_eq!(pending.observe(Some(last_stamp), Some(ms(last)), observed_at), last_update,
                    "last report for {old} -> {target}, delayed={delayed}");
                if !delayed && last_update == SeekUpdate::Intermediate {
                    assert!(pending.awaiting_preview());
                    assert_eq!(pending.observe(Some(last_stamp), Some(ms(last)), timeout), SeekUpdate::TimedOut);
                }
            }
        }
    }

    #[test]
    fn a_timed_out_seek_can_correct_back_to_its_initial_position() {
        let now = Instant::now();
        let timeout = now + Duration::from_secs(2);
        let initial = 11 * TICKS_PER_SECOND;
        let rounded = 12 * TICKS_PER_SECOND;
        let first = SeekReadback::new(7, Some(1), Some(100), Some(initial), 118_000_000, now);
        let mut pending = SeekReadback::new(7, Some(2), Some(100), Some(initial), 112_000_000, now)
            .after(Some(first));

        assert_eq!(pending.observe(Some(100), Some(rounded), timeout), SeekUpdate::TimedOut);
        assert_eq!(pending.observe(Some(101), Some(initial), timeout), SeekUpdate::Intermediate);
        assert_eq!(pending.observe(Some(101), Some(initial), timeout), SeekUpdate::Waiting);
    }

    #[test]
    fn a_late_initial_position_does_not_retire_a_fractional_seek() {
        let now = Instant::now();
        let timeout = now + Duration::from_secs(2);
        let initial = 110_000_000;
        let target = 118_000_000;
        let first = SeekReadback::new(7, Some(1), Some(100), Some(initial), 128_000_000, now);
        let mut pending = SeekReadback::new(7, Some(2), Some(100), Some(initial), target, now)
            .after(Some(first));

        assert_eq!(pending.observe(Some(100), Some(130_000_000), timeout), SeekUpdate::TimedOut);
        assert_eq!(pending.observe(Some(101), Some(initial), timeout), SeekUpdate::Intermediate);
        assert_eq!(pending.observe(Some(101), Some(initial), timeout), SeekUpdate::Waiting);
        assert_eq!(pending.observe(Some(102), Some(target), timeout), SeekUpdate::Readback);
    }

    #[test]
    fn merged_seeks_keep_starting_positions_from_earlier_requests() {
        let now = Instant::now();
        let timeout = now + Duration::from_secs(2);
        let ms = |ms: i64| ms * 10_000;
        let first = SeekReadback::new(7, Some(1), Some(100), Some(ms(11_000)), ms(12_800), now);
        let mut pending = SeekReadback::new(7, Some(2), Some(101), Some(ms(13_000)), ms(11_800), now)
            .after(Some(first));

        assert_eq!(pending.observe(Some(101), Some(ms(13_000)), timeout), SeekUpdate::TimedOut);
        assert_eq!(pending.observe(Some(102), Some(ms(11_000)), timeout), SeekUpdate::Intermediate);
        assert_eq!(pending.observe(Some(102), Some(ms(11_000)), timeout), SeekUpdate::Waiting);
        assert_eq!(pending.observe(Some(103), Some(ms(11_800)), timeout), SeekUpdate::Readback);
    }

    #[test]
    fn confirmed_seeks_preserve_recent_starting_positions_for_the_next_seek() {
        let now = Instant::now();
        let second_accepted = now + Duration::from_millis(100);
        let timeout = second_accepted + Duration::from_secs(2);
        let ms = |ms: i64| ms * 10_000;
        let mut readbacks = SeekReadbacks::default();
        readbacks.accept(SeekReadback::new(7, Some(1), Some(100), Some(ms(11_000)), ms(12_800), now));
        assert_eq!(readbacks.observe(7, Some(101), Some(ms(13_000)), second_accepted), (SeekUpdate::Readback, Some(1)));
        assert!(!readbacks.awaiting_preview());
        assert_eq!(readbacks.observe(7, Some(101), Some(ms(13_000)), second_accepted), (SeekUpdate::Waiting, None));

        readbacks.accept(SeekReadback::new(7, Some(2), Some(101), Some(ms(13_000)), ms(11_800), second_accepted));
        assert_eq!(readbacks.observe(7, Some(101), Some(ms(13_000)), timeout), (SeekUpdate::TimedOut, Some(2)));
        assert_eq!(readbacks.observe(7, Some(102), Some(ms(11_000)), timeout), (SeekUpdate::Intermediate, None));
        assert_eq!(readbacks.observe(7, Some(103), Some(ms(11_800)), timeout), (SeekUpdate::Readback, None));
    }

    #[test]
    fn merged_seeks_overlap_confirmed_history_from_the_first_acceptance() {
        let confirmed_at = Instant::now();
        let second_at = confirmed_at + Duration::from_millis(1_900);
        let third_at = confirmed_at + Duration::from_millis(2_100);
        let echo_at = second_at + SEEK_TIMEOUT;
        let ms = |ms: i64| ms * 10_000;

        for merged in [false, true] {
            let mut readbacks = SeekReadbacks::default();
            readbacks.accept(SeekReadback::new(7, Some(1), Some(100), Some(ms(11_000)), ms(12_800), confirmed_at));
            assert_eq!(readbacks.observe(7, Some(101), Some(ms(13_000)), confirmed_at), (SeekUpdate::Readback, Some(1)));

            let second = SeekReadback::new(7, Some(2), Some(101), Some(ms(13_000)), ms(13_800), second_at);
            let third = SeekReadback::new(7, Some(3), Some(101), Some(ms(13_000)), ms(11_800), third_at);
            if merged {
                readbacks.accept(third.after(Some(second)));
            } else {
                readbacks.accept(second);
                assert_eq!(readbacks.observe(7, Some(101), Some(ms(13_000)), second_at), (SeekUpdate::Waiting, None));
                readbacks.accept(third);
            }

            assert_eq!(readbacks.observe(7, Some(102), Some(ms(11_000)), echo_at), (SeekUpdate::Intermediate, None), "merged={merged}");
            assert!(readbacks.awaiting_preview());
            assert_eq!(readbacks.observe(7, Some(103), Some(ms(11_800)), echo_at), (SeekUpdate::Readback, Some(3)));
        }
    }

    #[test]
    fn confirmed_seek_history_expires_and_stays_with_its_track() {
        let now = Instant::now();
        let ms = |ms: i64| ms * 10_000;
        for (track_id, delay) in [(7, SEEK_TIMEOUT + Duration::from_millis(1)), (8, Duration::ZERO)] {
            let mut readbacks = SeekReadbacks::default();
            readbacks.accept(SeekReadback::new(7, Some(1), Some(100), Some(ms(11_000)), ms(12_800), now));
            assert_eq!(readbacks.observe(7, Some(101), Some(ms(13_000)), now), (SeekUpdate::Readback, Some(1)));

            let next = now + delay;
            readbacks.accept(SeekReadback::new(track_id, None, Some(101), Some(ms(13_000)), ms(11_800), next));
            assert_eq!(readbacks.observe(track_id, Some(102), Some(ms(11_000)), next), (SeekUpdate::Readback, None));
        }
    }

    #[test]
    fn a_rounded_starting_echo_does_not_confirm_a_merged_seek() {
        let now = Instant::now();
        let timeout = now + Duration::from_secs(2);
        let ms = |ms: i64| ms * 10_000;
        let first = SeekReadback::new(7, Some(1), Some(100), Some(ms(11_200)), ms(12_800), now);
        let mut pending = SeekReadback::new(7, Some(2), Some(101), Some(ms(13_000)), ms(11_800), now)
            .after(Some(first));

        assert_eq!(pending.observe(Some(101), Some(ms(13_000)), timeout), SeekUpdate::TimedOut);
        assert_eq!(pending.observe(Some(102), Some(ms(11_000)), timeout), SeekUpdate::Intermediate);
        assert_eq!(pending.observe(Some(103), Some(ms(11_800)), timeout), SeekUpdate::Readback);
    }

    #[test]
    fn small_confirmed_seek_is_ready_even_below_the_drift_threshold() {
        let now = Instant::now();
        let target = 20_000_000;
        let mut seek = SeekReadback::new(7, Some(2), Some(100), Some(10_000_000), target, now);
        assert_eq!(seek.observe(Some(100), Some(10_000_000), now), SeekUpdate::Waiting);
        assert_eq!(seek.observe(Some(100), Some(target), now), SeekUpdate::Readback);
        assert_eq!(seek.observe(Some(101), Some(target - 20_000), now), SeekUpdate::Readback);
        let knob_seek = SeekReadback::new(7, None, Some(101), Some(10_000_000), target, now).after(Some(seek));
        assert_eq!(knob_seek.request_id, Some(2));
    }
}
