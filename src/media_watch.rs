use crate::popup_seek::SeekRange;
use std::sync::Arc;
use std::time::{Duration, Instant};

const ACTIVE_RESCAN: Duration = Duration::from_secs(1);
const IDLE_RESCAN: Duration = Duration::from_secs(5);
pub const SEEK_TIMEOUT: Duration = Duration::from_secs(2);
const TICKS_PER_SECOND: i64 = 10_000_000;
pub const INITIAL_ART_WAIT: Duration = Duration::from_secs(5);

pub fn reported_playback_rate(rate: f64) -> Option<f64> {
    (rate.is_finite() && rate >= 0.0).then_some(rate)
}

#[derive(Clone, Copy, Debug)]
pub struct PlaybackClock {
    pub position_ms: u32,
    pub at: Instant,
    /// Media milliseconds per wall-clock millisecond. Zero while paused or stalled.
    pub rate: f64,
}

impl PlaybackClock {
    pub fn position_at(self, now: Instant) -> u32 {
        let elapsed = now.saturating_duration_since(self.at).as_nanos() as f64;
        self.position_ms.saturating_add((elapsed * self.rate / 1_000_000.0) as u32)
    }

    pub fn instant_at(self, position_ms: u32) -> Option<Instant> {
        let delta = f64::from(position_ms.saturating_sub(self.position_ms));
        let elapsed = Duration::try_from_secs_f64(delta / (self.rate * 1_000.0)).ok()?;
        self.at.checked_add(elapsed)
    }
}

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
    pub background: Option<Arc<[u8]>>,
    pub dur_ms: u32,
    pub clock: PlaybackClock,
    pub position_known: bool,
    /// Changes whenever the track or its cover changes (0 = no cover)
    pub art_id: u32,
    /// Cover identity independent of the track using it.
    pub art_key: Option<u64>,
    pub art_rgba: Option<Arc<[u8]>>,
    pub art_rgb565: Option<Arc<[u8]>>,
}

impl Media {
    pub fn pos_now(&self) -> u32 {
        self.pos_at(Instant::now())
    }

    pub fn pos_at(&self, now: Instant) -> u32 {
        let position = self.clock.position_at(now);
        if self.dur_ms > 0 { position.min(self.dur_ms) } else { position }
    }

    pub fn same_knob_metadata(&self, previous: &Self) -> bool {
        self.track_id == previous.track_id && self.playing == previous.playing
            && self.source == previous.source && self.seek_range.is_some() == previous.seek_range.is_some()
            && self.accent == previous.accent && self.art_id == previous.art_id && self.art_key == previous.art_key
    }
}

#[derive(Clone, Copy)]
pub struct TimelineSpan {
    start: Option<i64>,
    end: Option<i64>,
}

impl TimelineSpan {
    pub fn new(start: Option<i64>, end: Option<i64>) -> Self {
        Self { start, end }
    }

    fn evidence(self) -> Self {
        match (self.start, self.end) {
            (Some(start), Some(end)) if start >= end => Self { start: None, end: None },
            _ => self,
        }
    }

    pub fn duration_ms(self) -> u32 {
        let ticks = self.end.unwrap_or(0).saturating_sub(self.start.unwrap_or(0)).max(0);
        u32::try_from(ticks / 10_000).unwrap_or(u32::MAX)
    }

    fn complete(self) -> Option<(i64, i64)> { self.start.zip(self.end) }
}

pub struct TimelineReading {
    pub elapsed_ticks: i64,
    pub measured_at: Instant,
    pub span: TimelineSpan,
    pub seek_range: Option<SeekRange>,
    pub position_ticks: Option<i64>,
    pub timeline_stamp: Option<i64>,
}

#[derive(Clone, Copy)]
pub struct TimelineClock {
    sample: Option<(i64, i64)>,
    pub playback: PlaybackClock,
}

impl TimelineReading {
    pub fn clock(&self, bounds: TimelineSpan, rate: f64, previous: Option<TimelineClock>) -> TimelineClock {
        // An empty window can still give a position origin when no bounds have been retained.
        let origin = bounds.start.or(self.span.start.filter(|start| Some(*start) == self.span.end));
        let position = self.position_ticks.zip(origin).map(|(position, start)| position.saturating_sub(start));
        let sample = self.timeline_stamp.zip(position);
        // Only a new position sample can replace the anchor. A change in rate
        // applies from this read onward when the timeline is unchanged.
        let continued = previous.filter(|prior| position.is_none() || sample.is_some() && sample == prior.sample);
        if let Some(prior) = continued.filter(|prior| prior.playback.rate == rate) {
            return prior;
        }
        let position_ms = match continued {
            Some(prior) => prior.playback.position_at(self.measured_at),
            None => {
                let ticks = position.map_or(0, |position| {
                    position.saturating_add((self.elapsed_ticks as f64 * rate) as i64)
                });
                u32::try_from(ticks.max(0) / 10_000).unwrap_or(u32::MAX)
            }
        };
        let duration = bounds.duration_ms();
        let position_ms = if duration > 0 { position_ms.min(duration) } else { position_ms };
        TimelineClock {
            sample: continued.map_or(sample, |prior| prior.sample),
            playback: PlaybackClock { position_ms, at: self.measured_at, rate },
        }
    }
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
        let span = span.evidence();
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

    pub fn bounds(&self) -> TimelineSpan {
        self.current.as_ref().map_or(TimelineSpan::new(None, None), |track| track.bounds)
    }

    pub fn allows(&self, expected: u32) -> bool {
        self.current.is_some() && expected == self.generation
    }
}

/// A timed-out operation still owns its session until the operation settles.
pub struct PendingCommands<S, O>(Vec<(S, O)>);

impl<S: Eq, O> PendingCommands<S, O> {
    pub fn new() -> Self { Self(Vec::new()) }

    pub fn is_empty(&self) -> bool { self.0.is_empty() }

    pub fn blocks(&self, session: &S) -> bool {
        self.0.iter().any(|(source, _)| source == session)
    }

    pub fn remember(&mut self, session: S, operation: O) {
        self.0.push((session, operation));
    }

    pub fn retain_unsettled(&mut self, mut is_unsettled: impl FnMut(&O) -> bool) {
        self.0.retain(|(_, operation)| is_unsettled(operation));
    }

    pub fn retain_sessions(&mut self, sessions: &[S]) {
        self.0.retain(|(session, _)| sessions.contains(session));
    }
}

#[derive(Clone, Copy)]
pub struct QueuedCommand<C> {
    pub command: C,
    expires: Instant,
}

impl<C> QueuedCommand<C> {
    pub fn new(command: C, now: Instant) -> Self {
        Self { command, expires: now + SEEK_TIMEOUT }
    }

    pub fn expired(&self, now: Instant) -> bool { now >= self.expires }

    pub fn remaining(&self, now: Instant) -> Duration { self.expires.saturating_duration_since(now) }
}

/// Re-read a timeline once if a notification arrived during the first read.
/// The caller checks the returned revision again immediately before dispatch.
pub fn read_current_timeline<T>(revision: impl Fn() -> u64, mut read: impl FnMut() -> T) -> (T, u64) {
    let mut before = revision();
    let mut value = read();
    let after = revision();
    if before != after {
        before = after;
        value = read();
    }
    (value, before)
}

/// Resume an interrupted scan at the first candidate it did not get to read.
pub fn scan_candidates<T>(
    candidates: &[T], cursor: &mut usize, mut expired: impl FnMut() -> bool,
    mut found: impl FnMut(&T) -> bool,
) {
    for _ in 0..candidates.len() {
        if expired() { break; }
        let index = *cursor % candidates.len();
        if found(&candidates[index]) { break; }
        *cursor = (index + 1) % candidates.len();
    }
}

enum SeekProgress {
    Following(Option<(Instant, i64, Option<f64>)>),
    Steady,
}

pub struct SeekPreview {
    pub request_id: Option<u64>,
    target: i64,
    stamp: Option<i64>,
    previous_position: Option<i64>,
    last_position: Option<i64>,
    progress: SeekProgress,
    deadline: Instant,
    released: bool,
}

impl SeekPreview {
    pub fn new(previous: Option<&Self>, request_id: Option<u64>, target: i64,
               stamp: Option<i64>, position: Option<i64>, now: Instant) -> Self {
        Self { request_id: request_id.or_else(|| previous.and_then(|p| p.request_id)),
            target, stamp, previous_position: position, last_position: position,
            progress: SeekProgress::Following(None), deadline: now + SEEK_TIMEOUT, released: false }
    }

    pub fn awaiting_release(&self) -> bool { !self.released }

    fn matches_target(&self, position: i64) -> bool { position.abs_diff(self.target) <= 50_000 }

    fn ready(&self, playing: bool, stamp: Option<i64>, position: Option<i64>, now: Instant) -> bool {
        // Paused reports confirm only near the target (5 ms). A moving player
        // can already be past it by the time its next timeline arrives.
        now >= self.deadline || position.is_some_and(|p| {
            self.matches_target(p)
                || (playing && stamp > self.stamp && Some(p) != self.previous_position)
        })
    }

    /// Publish settling readbacks, then wait quietly for a late correction.
    pub fn observe(
        mut self, playing: bool, rate: Option<f64>, stamp: Option<i64>, position: Option<i64>, now: Instant,
        (published_ms, sampled_ms): (u32, u32),
    ) -> (Option<Self>, bool, Option<u64>)
    {
        let moved = position.is_some() && position != self.last_position;
        let release = !self.released && self.ready(playing, stamp, position, now);
        self.released |= release;
        let request = if release { self.request_id.take() } else { None };
        let at_target = position.is_some_and(|p| self.matches_target(p));
        let settling = !matches!(self.progress, SeekProgress::Steady);
        let fresh = stamp > self.stamp;
        let publish = release || (playing && (at_target || if settling { moved } else {
            // For repeated reports, publish only if the displayed second changes.
            fresh && (moved || published_ms / 1_000 != sampled_ms / 1_000)
                && position.is_some_and(|p| p.abs_diff(self.target) < TICKS_PER_SECOND as u64)
        }));
        if self.released && (!playing || at_target) { return (None, publish, request); }
        if let Some(position) = position.filter(|_| self.released && moved) {
            self.follow(position, rate, now);
        }
        if let Some(position) = position.filter(|_| settling || fresh) {
            self.last_position = Some(position);
            if self.released { self.stamp = self.stamp.max(stamp); }
        }
        (Some(self), publish, request)
    }

    fn follow(&mut self, position: i64, rate: Option<f64>, now: Instant) {
        let SeekProgress::Following(anchor) = &mut self.progress else { return };
        let (at, start, previous_rate) = *anchor.get_or_insert((now, position, rate));
        let elapsed = now.saturating_duration_since(at);
        // Without a reported rate, forward movement is enough. Whole-second
        // reports can differ from a known playback clock by one second.
        let off_rate = rate.is_some_and(|rate| {
            let expected = (elapsed.as_secs_f64() * rate * TICKS_PER_SECOND as f64) as i64;
            position.saturating_sub(start).abs_diff(expected) > TICKS_PER_SECOND as u64
        });
        if rate != previous_rate || Some(position) < self.last_position || off_rate {
            *anchor = Some((now, position, rate));
        } else if elapsed >= SEEK_TIMEOUT {
            self.progress = SeekProgress::Steady;
        }
    }
}

/// Only extrapolated positions need a drift threshold.
pub fn position_changed(advancing: bool, previous: u32, current: u32) -> bool {
    previous.abs_diff(current) > if advancing { 1_500 } else { 0 }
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

    fn timeline(span: TimelineSpan, position_ticks: Option<i64>, measured_at: Instant) -> TimelineReading {
        TimelineReading { span, position_ticks, measured_at, elapsed_ticks: 0, timeline_stamp: None, seek_range: None }
    }

    #[test]
    fn playback_rate_scales_timeline_age_positions_and_lyric_deadlines() {
        let now = Instant::now();
        let span = TimelineSpan::new(Some(0), None);
        let reading = TimelineReading { elapsed_ticks: ticks(5_000), ..timeline(span, Some(ticks(10_000)), now) };
        for (reported, position_ms) in [
            (0.0, 10_000), (0.5, 12_500), (1.0, 15_000), (2.0, 20_000),
            (f64::NAN, 15_000), (f64::INFINITY, 15_000), (-1.0, 15_000),
        ] {
            let rate = reported_playback_rate(reported).unwrap_or(1.0);
            let clock = reading.clock(span, rate, None).playback;
            assert_eq!(clock.position_at(now), position_ms);
            let later = now + Duration::from_secs(5);
            let next = position_ms + (5_000.0 * rate) as u32;
            assert_eq!(clock.position_at(later), next);
            assert_eq!(clock.instant_at(next), (rate > 0.0).then_some(later));
        }
    }

    #[test]
    fn playback_rate_changes_preserve_position_until_the_timeline_changes() {
        let now = Instant::now();
        let span = full(0, 60);
        let mut reading = timeline(span, Some(ticks(10_000)), now);
        reading.timeline_stamp = Some(100);
        let mut clock = reading.clock(span, 1.0, None);
        for (elapsed, rate, expected) in [
            (4, 2.0, 14_000), (5, 2.0, 16_000), (6, 0.5, 18_000), (8, 0.5, 19_000),
            (8, 0.0, 19_000), (13, 0.0, 19_000), (13, 0.5, 19_000), (15, 0.5, 20_000),
        ] {
            reading.measured_at = now + Duration::from_secs(elapsed);
            reading.elapsed_ticks = ticks(elapsed as u32 * 1_000);
            clock = reading.clock(span, rate, Some(clock));
            assert_eq!(clock.playback.position_at(reading.measured_at), expected);
        }
        reading.position_ticks = None;
        clock = reading.clock(span, 0.5, Some(clock));
        reading.position_ticks = Some(ticks(10_000));
        assert_eq!(reading.clock(span, 0.5, Some(clock)).playback.position_at(reading.measured_at), 20_000);

        reading.timeline_stamp = Some(101);
        reading.elapsed_ticks = ticks(1_000);
        reading.position_ticks = Some(ticks(24_000));
        clock = reading.clock(span, 0.5, Some(clock));
        assert_eq!(clock.playback.position_at(reading.measured_at), 24_500);
        reading.position_ticks = Some(ticks(30_000));
        assert_eq!(reading.clock(span, 0.5, Some(clock)).playback.position_at(reading.measured_at), 30_500);
    }

    #[test]
    fn position_and_duration_share_the_same_knob_metadata() {
        let media = Media { position_known: true, playing: true, title: "Song".into(), artist: "Artist".into(), source: "Player".into(),
            seek_range: None, track_id: 1, seek_readback: None, accent: 1, background: None,
            dur_ms: 40_000, clock: PlaybackClock { position_ms: 0, rate: 1.0, at: Instant::now() }, art_id: 1, art_key: Some(1),
            art_rgba: None, art_rgb565: None };
        let next = Media { clock: PlaybackClock { position_ms: 800, ..media.clock }, dur_ms: 41_000, ..media.clone() };
        assert!(next.same_knob_metadata(&media));
        for changed in [
            Media { track_id: 2, ..next.clone() },
            Media { playing: false, ..next.clone() },
            Media { seek_range: SeekRange::new(0, ticks(1_000), 0, ticks(1_000)), ..next.clone() },
            Media { source: "Other".into(), ..next.clone() },
            Media { art_key: Some(2), ..next },
        ] {
            assert!(!changed.same_knob_metadata(&media));
        }
    }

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
            let displayed = watch(&mut selection, span);
            let replacement = selection.observe(&session, title, artist, span);
            let click = QueuedCommand::new(displayed, Instant::now());
            assert!(!selection.allows(click.command));
            assert!(selection.allows(replacement));
            selection.clear();
            assert!(!selection.allows(replacement));
            assert_ne!(watch(&mut selection, span), replacement);
        }
    }

    #[test]
    fn unsettled_commands_block_only_live_sessions_until_terminal() {
        let mut pending = PendingCommands::new();
        pending.remember(1, Some(false)); // Started
        assert!(!pending.blocks(&2));
        pending.remember(2, None); // Status could not be read
        pending.remember(3, Some(true)); // Terminal
        pending.retain_unsettled(|status| *status != Some(true));
        assert!(pending.blocks(&1));
        assert!(pending.blocks(&2));
        assert!(!pending.blocks(&3));

        pending.retain_unsettled(Option::is_none);
        assert!(!pending.blocks(&1));
        assert!(pending.blocks(&2));

        pending.remember(4, None);
        pending.retain_sessions(&[4, 5]);
        assert!(!pending.blocks(&2));
        assert!(pending.blocks(&4));
        assert!(!pending.blocks(&5));
        pending.retain_sessions(&[]);
        assert!(pending.is_empty());
    }

    #[test]
    fn a_command_keeps_its_deadline_through_selection_refresh() {
        let now = Instant::now();
        let mut selection = TrackSelection::default();
        let queued = QueuedCommand::new(watch(&mut selection, full(10, 50)), now);
        assert!(!queued.expired(now + Duration::from_millis(1_999)));
        watch(&mut selection, full(11, 51));
        assert!(selection.allows(queued.command));
        assert!(queued.expired(now + SEEK_TIMEOUT));
    }

    #[test]
    fn sliding_windows_keep_queued_commands_valid_across_repeated_observations() {
        let mut selection = TrackSelection::default();
        let queued = watch(&mut selection, full(10, 50));
        watch(&mut selection, full(15, 50));
        assert!(selection.allows(queued));
        for shift in 1..=64 {
            watch(&mut selection, full(15 + shift, 50 + shift));
            assert!(selection.allows(queued));
        }
    }

    #[test]
    fn missing_bounds_preserve_evidence_for_disjoint_or_touching_windows() {
        for missing in [bounds(None, None), bounds(None, Some(50)), bounds(Some(10), None), full(0, 0)] {
            for (next, same) in [(full(15, 50), true), (full(50, 90), false), (full(60, 100), false)] {
                let mut selection = TrackSelection::default();
                let queued = watch(&mut selection, full(10, 50));
                watch(&mut selection, missing);
                assert!(selection.allows(queued));
                watch(&mut selection, next);
                assert_eq!(selection.allows(queued), same);
            }
        }
    }

    #[test]
    fn timeline_notification_gets_one_revalidation_before_a_queued_command() {
        use std::cell::Cell;

        for (next, valid) in [(full(11, 51), true), (bounds(None, Some(8)), false)] {
            for changes_again in [false, true] {
                let revision = Cell::new(0);
                let mut selection = TrackSelection::default();
                let queued = watch(&mut selection, full(10, 50));
                let mut samples = [full(10, 50), next].into_iter();
                let (_, before) = read_current_timeline(|| revision.get(), || {
                    let sample = samples.next().unwrap();
                    if revision.get() == 0 || changes_again { revision.set(revision.get() + 1); }
                    watch(&mut selection, sample)
                });
                assert_eq!(before == revision.get() && selection.allows(queued), valid && !changes_again);
                assert!(samples.next().is_none());
            }
        }
    }

    #[test]
    fn fallback_scan_resumes_after_a_slow_session() {
        use std::cell::Cell;

        let mut cursor = 0;
        let expired = Cell::new(false);
        let mut tried = Vec::new();
        scan_candidates(&[1, 2, 3], &mut cursor, || expired.get(), |candidate| {
            tried.push(*candidate);
            expired.set(true);
            false
        });
        assert_eq!(tried, [1]);
        scan_candidates(&[1, 2, 3], &mut cursor, || false, |candidate| {
            tried.push(*candidate);
            *candidate == 3
        });
        assert_eq!(tried, [1, 2, 3]);
    }

    #[test]
    fn an_incompatible_partial_read_retires_the_generation_for_the_whole_queue() {
        for before in [full(10, 50), full(11, 51)] {
            for replacement in [bounds(None, Some(8)), bounds(None, Some(10)), bounds(Some(51), None)] {
                let mut selection = TrackSelection::default();
                let queued = watch(&mut selection, full(10, 50));
                watch(&mut selection, before);
                watch(&mut selection, replacement);
                assert!(!selection.allows(queued));
                // The second command can't revive that generation when its read has no bounds.
                watch(&mut selection, bounds(None, None));
                assert!(!selection.allows(queued));
            }
        }
    }

    #[test]
    fn a_new_partial_start_rules_out_both_a_disjoint_end_and_a_backward_complete_window() {
        for replacement in [bounds(None, Some(20)), bounds(Some(10), None), full(10, 50)] {
            let mut selection = TrackSelection::default();
            let queued = watch(&mut selection, full(10, 50));
            watch(&mut selection, bounds(Some(30), None));
            assert!(selection.allows(queued));
            watch(&mut selection, replacement);
            assert!(!selection.allows(queued));
        }
    }

    #[test]
    fn backward_origins_retire_the_generation_with_or_without_an_end() {
        for reset in [bounds(Some(0), None), full(0, 40), full(0, 180)] {
            let mut selection = TrackSelection::default();
            let queued = watch(&mut selection, full(10, 50));
            watch(&mut selection, reset);
            assert!(!selection.allows(queued));
            watch(&mut selection, bounds(None, Some(8)));
            assert!(!selection.allows(queued));
        }
    }

    #[test]
    fn a_new_partial_end_replaces_older_evidence() {
        let mut selection = TrackSelection::default();
        let queued = watch(&mut selection, bounds(None, Some(50)));
        watch(&mut selection, bounds(None, Some(90)));
        watch(&mut selection, full(60, 100));
        assert!(selection.allows(queued));
    }

    #[test]
    fn complete_windows_still_detect_duration_changes_after_partial_reads() {
        for (end, compatible) in [(53, true), (54, false)] {
            let mut selection = TrackSelection::default();
            let queued = watch(&mut selection, full(10, 50));
            watch(&mut selection, bounds(None, Some(53)));
            watch(&mut selection, full(10, end));
            assert_eq!(selection.allows(queued), compatible);
        }
    }

    fn ticks(ms: u32) -> i64 { i64::from(ms) * 10_000 }

    #[test]
    fn missing_position_keeps_the_same_tracks_last_position() {
        let span = full(0, 5);
        let now = Instant::now();
        let reading = |position| timeline(span, position, now);
        let paused = reading(Some(ticks(800))).clock(span, 0.0, None);
        assert_eq!(paused.playback.position_at(now), 800);
        let missing = reading(None).clock(span, 0.0, Some(paused));
        assert_eq!(missing.playback.position_at(now), 800);
        assert_eq!(reading(Some(ticks(800))).clock(span, 0.0, Some(missing)).playback.position_at(now), 800);
        assert_eq!(reading(Some(0)).clock(span, 0.0, Some(paused)).playback.position_at(now), 0);
        assert_eq!(reading(None).clock(span, 0.0, None).playback.position_at(now), 0);
    }

    #[test]
    fn missing_origin_uses_only_the_current_tracks_bounds() {
        let mut selection = TrackSelection::default();
        let position = Some(ticks(10_800));
        let now = Instant::now();
        let track = watch(&mut selection, full(10, 50));
        for span in [bounds(None, Some(50)), bounds(None, None), full(0, 0), full(10, 50)] {
            assert_eq!(watch(&mut selection, span), track);
            let reading = timeline(span, position, now);
            assert_eq!(reading.clock(selection.bounds(), 0.0, None).playback.position_at(now), 800);
            assert_eq!(selection.bounds().duration_ms(), 40_000);
        }
        let reading = timeline(full(10, 50), Some(ticks(10_000)), now);
        assert_eq!(reading.clock(selection.bounds(), 0.0, None).playback.position_at(now), 0);
        let different = bounds(None, Some(8));
        assert_ne!(watch(&mut selection, different), track);
        let reading = timeline(different, position, now);
        assert_eq!(reading.clock(selection.bounds(), 0.0, None).playback.position_at(now), 0);
        let previous = timeline(full(0, 8), Some(ticks(200)), now).clock(full(0, 8), 0.0, None);
        assert_eq!(reading.clock(selection.bounds(), 0.0, Some(previous)).playback.position_at(now), 200);
    }

    #[test]
    fn an_empty_window_can_report_position_from_zero() {
        let mut selection = TrackSelection::default();
        let empty = full(0, 0);
        let track = watch(&mut selection, empty);
        let now = Instant::now();
        let mut previous = None;
        for ms in [45_000, 46_000] {
            assert_eq!(watch(&mut selection, empty), track);
            let span = selection.bounds();
            assert_eq!(span.duration_ms(), 0);
            let clock = timeline(empty, Some(ticks(ms)), now).clock(span, 0.0, previous);
            assert_eq!(clock.playback.position_at(now), ms);
            previous = Some(clock);
        }
        assert!(SeekRange::new(0, 0, 0, 0).is_none());
    }

    #[test]
    fn paused_seek_corrections_bypass_drift_even_after_preview_timeout() {
        let now = Instant::now();
        let timeout = now + SEEK_TIMEOUT;
        let seek = SeekPreview::new(None, Some(2), ticks(11_200), Some(100), Some(ticks(11_000)), now);

        assert!(!seek.ready(false, Some(101), Some(ticks(11_000)), now));
        assert!(seek.ready(false, Some(100), Some(ticks(11_198)), now));
        let seek = SeekPreview::new(None, Some(1), ticks(12_800), Some(100), Some(ticks(11_000)), now);
        for rounded in [12_000, 13_000] {
            assert!(!seek.ready(false, Some(101), Some(ticks(rounded)), now));
            assert!(seek.ready(false, Some(101), Some(ticks(rounded)), timeout));
        }

        // A timed-out preview can fall back to a rounded value, then receive
        // the original position and a more precise readback, all while paused.
        for (previous, position) in [(12_000, 11_000), (11_000, 11_198), (11_198, 11_200)] {
            assert!(position_changed(false, previous, position));
        }
        assert!(!position_changed(false, 11_200, 11_200));
    }

    #[test]
    fn overlapping_paused_seeks_converge_with_or_without_an_intervening_readback() {
        let now = Instant::now();
        for (start, sampled, first_read) in [
            (11_000, 11_000, None),
            (11_000, 13_000, None),
            (11_000, 13_000, Some(Duration::ZERO)),
            (11_200, 13_000, Some(SEEK_TIMEOUT)),
        ] {
            let mut preview = Some(SeekPreview::new(None, Some(1), ticks(12_800), Some(100), Some(ticks(start)), now));
            if let Some(elapsed) = first_read {
                let finished = preview.take_if(|p| p.ready(false, Some(101), Some(ticks(13_000)), now + elapsed));
                assert_eq!(finished.map(|p| p.request_id), (elapsed == SEEK_TIMEOUT).then_some(Some(1)));
                assert!(position_changed(false, start, 13_000));
            }
            let latest = now + first_read.unwrap_or_default() + Duration::from_millis(100);
            preview = Some(SeekPreview::new(preview.as_ref(), Some(2), ticks(11_800), Some(101), Some(ticks(sampled)), latest));
            let deadline = latest + SEEK_TIMEOUT;
            assert!(preview.take_if(|p| p.ready(false, Some(102), Some(ticks(11_000)), latest)).is_none());
            assert_eq!(preview.take_if(|p| p.ready(false, Some(101), Some(ticks(13_000)), deadline))
                .unwrap().request_id, Some(2));

            assert!(position_changed(false, 13_000, 11_000));
            assert!(position_changed(false, 11_000, 11_800));
        }
    }

    #[test]
    fn paused_preview_depends_only_on_the_latest_seek_across_the_old_history_cutoff() {
        let now = Instant::now();
        let first = SeekPreview::new(None, Some(1), ticks(12_800), Some(100), Some(ticks(11_000)), now);
        let (previous, _, request) = first.observe(false, None, Some(101), Some(ticks(12_800)), now, (11_000, 12_800));
        assert_eq!(request, Some(1));

        let second_at = now + Duration::from_millis(1_900);
        let second = SeekPreview::new(previous.as_ref(), Some(2), ticks(13_800), Some(101), Some(ticks(13_000)), second_at);
        let last_at = now + Duration::from_millis(2_100);
        let latest = SeekPreview::new(Some(&second), Some(3), ticks(11_800), Some(101), Some(ticks(13_000)), last_at);

        let read_at = second_at + SEEK_TIMEOUT;
        let (still_pending, _, request) = latest.observe(false, None, Some(102), Some(ticks(11_000)), read_at, (13_000, 11_000));
        assert_eq!(request, None);
        let (finished, _, request) = still_pending.unwrap().observe(false, None, Some(103), Some(ticks(11_800)), read_at, (11_000, 11_800));
        assert!(finished.is_none());
        assert_eq!(request, Some(3));
    }

    #[test]
    fn knob_seek_replaces_the_target_and_releases_the_pending_popup_request() {
        let now = Instant::now();
        let popup = SeekPreview::new(None, Some(1), ticks(11_000), Some(100), Some(ticks(10_000)), now);
        let knob = SeekPreview::new(Some(&popup), None, ticks(12_000), Some(100), Some(ticks(10_000)), now);
        assert!(!knob.ready(false, Some(101), Some(ticks(11_000)), now));
        assert!(knob.ready(false, Some(102), Some(ticks(12_000)), now));
        assert_eq!(knob.request_id, Some(1));
    }

    #[test]
    fn playing_seek_can_confirm_past_its_target_on_a_fresh_timeline() {
        let now = Instant::now();
        let seek = SeekPreview::new(None, None, ticks(12_000), Some(100), Some(ticks(10_000)), now);
        assert!(!seek.ready(true, Some(100), Some(ticks(12_500)), now));
        assert!(!seek.ready(true, Some(101), Some(ticks(10_000)), now));
        assert!(seek.ready(true, Some(101), Some(ticks(12_500)), now));
        assert!(!position_changed(true, 12_000, 12_800));
        assert!(position_changed(true, 12_000, 13_600));
    }

    #[test]
    fn playing_seek_delivers_a_small_correction_after_a_superseded_echo() {
        let now = Instant::now();
        let first = SeekPreview::new(None, Some(1), ticks(12_800), Some(100), Some(ticks(11_000)), now);
        let latest = SeekPreview::new(Some(&first), Some(2), ticks(11_800), Some(100), Some(ticks(11_000)), now);
        let (readback, publish, request) = latest.observe(true, None, Some(101), Some(ticks(12_800)), now, (11_000, 12_800));
        assert!(publish);
        assert_eq!(request, Some(2));
        let (finished, publish, request) = readback.unwrap().observe(
            true, None, Some(102), Some(ticks(11_800)), now + Duration::from_millis(50), (12_850, 11_800),
        );
        assert!(!position_changed(true, 12_850, 11_800));
        assert!(publish);
        assert!(finished.is_none());
        assert_eq!(request, None);
    }

    #[test]
    fn playing_seek_delivers_a_small_correction_after_timeout() {
        let now = Instant::now();
        let seek = SeekPreview::new(None, Some(1), ticks(13_800), Some(100), Some(ticks(11_000)), now);
        let deadline = now + SEEK_TIMEOUT;
        let (readback, publish, request) = seek.observe(true, None, Some(100), Some(ticks(11_000)), deadline, (13_000, 13_000));
        assert!(publish);
        assert_eq!(request, Some(1));
        let (readback, publish, _) = readback.unwrap().observe(true, None, Some(100), None, deadline, (13_000, 13_000));
        assert!(!publish);
        let (finished, publish, _) = readback.unwrap().observe(
            true, None, Some(101), Some(ticks(13_800)), deadline + Duration::from_millis(10), (13_010, 13_800),
        );
        assert!(!position_changed(true, 13_010, 13_800));
        assert!(publish);
        assert!(finished.is_none());
    }

    #[test]
    fn playing_seek_delivers_the_final_position_after_late_rounded_echoes() {
        let now = Instant::now();
        let seek = SeekPreview::new(None, Some(1), ticks(11_800), Some(100), Some(ticks(11_000)), now);
        let deadline = now + SEEK_TIMEOUT;
        let (mut readback, _, request) = seek.observe(true, None, Some(100), Some(ticks(11_000)), deadline, (13_000, 13_000));
        assert_eq!(request, Some(1));
        for (offset, previous, ms) in [(10, 13_010, 13_000), (20, 13_010, 11_000), (30, 11_010, 11_800)] {
            let (remaining, publish, request) = readback.unwrap().observe(
                true, None, Some(100 + offset), Some(ticks(ms)), deadline + Duration::from_millis(offset as u64),
                (previous, ms),
            );
            assert!(publish);
            assert_eq!(request, None);
            readback = remaining;
        }
        assert!(readback.is_none());
    }

    #[test]
    fn rounded_playing_seek_settles_with_or_without_a_reported_rate() {
        let now = Instant::now();
        for (rate, advance, late_readback) in [
            (None, 500, Some(3)), // The fallback 1× clock has already reached 13 s.
            (None, 1_000, None), (None, 2_000, None), (Some(0.5), 500, None), (Some(2.0), 2_000, None),
        ] {
            let mut published = PlaybackClock { position_ms: 10_000, at: now, rate: rate.unwrap_or(1.0) };
            let mut readback = Some(SeekPreview::new(None, Some(1), ticks(11_800), Some(100), Some(ticks(10_000)), now));
            for seconds in 0..=3_600 {
                let position_ms = (11_000 + seconds * advance) / 1_000 * 1_000;
                let at = now + Duration::from_secs(seconds.into());
                let (remaining, publish, request) = readback.unwrap().observe(
                    true, rate, Some(101 + i64::from(seconds)), Some(ticks(position_ms)), at,
                    (published.position_at(at), position_ms),
                );
                let settling_update = seconds <= 2 && position_ms != published.position_ms;
                assert_eq!(publish, settling_update || late_readback == Some(seconds), "rate {rate:?}, elapsed {seconds}");
                assert_eq!(request, (seconds == 0).then_some(1));
                if publish { published = PlaybackClock { position_ms, at, ..published }; }
                readback = remaining;
            }
        }
    }

    #[test]
    fn playing_seek_publishes_fresh_rounded_corrections_against_the_published_clock() {
        let now = Instant::now();
        for (target, rounded, correction_at) in [(11_800, 12_000, 2_100), (13_800, 14_000, 3_850), (12_800, 13_000, 3_100)] {
            let mut readback = Some(SeekPreview::new(None, Some(1), ticks(target), Some(100), Some(ticks(10_000)), now));
            for seconds in 0..=2 {
                let (remaining, publish, request) = readback.unwrap().observe(
                    true, None, Some(101 + i64::from(seconds)), Some(ticks(11_000 + seconds * 1_000)),
                    now + Duration::from_secs(seconds.into()),
                    (11_000 + seconds * 1_000, 11_000 + seconds * 1_000),
                );
                assert!(publish);
                assert_eq!(request, (seconds == 0).then_some(1));
                readback = remaining;
            }
            let published = 11_000 + correction_at;
            assert!(!position_changed(true, published, rounded));
            for (offset, stamp, sample, displayed, expected) in [
                (0, 103, rounded, published, false), // Stale timestamp
                (0, 104, rounded, published, true),
                (25, 103, rounded - 100, rounded + 25, false), // Stale echo
                (50, 105, rounded, rounded + 50, false), // Same displayed second
                (100, 106, target, rounded + 100, true),
            ] {
                let (remaining, publish, request) = readback.unwrap().observe(
                    true, None, Some(stamp), Some(ticks(sample)), now + Duration::from_millis((correction_at + offset).into()),
                    (displayed, sample),
                );
                assert_eq!(publish, expected, "target {target}, stamp {stamp}");
                assert_eq!(request, None);
                readback = remaining;
            }
            assert!(readback.is_none());
        }
    }
}
