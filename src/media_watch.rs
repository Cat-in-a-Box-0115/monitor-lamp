use std::time::{Duration, Instant};

const ACTIVE_RESCAN: Duration = Duration::from_secs(1);
const IDLE_RESCAN: Duration = Duration::from_secs(5);
pub const INITIAL_ART_WAIT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy)]
pub struct SeekReadback {
    pub track_id: u32,
    pub request_id: Option<u64>,
    previous_stamp: Option<i64>,
    previous_position: Option<i64>,
    target: i64,
    deadline: Option<Instant>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum SeekUpdate { Waiting, TimedOut, Readback }

impl SeekReadback {
    pub fn new(track_id: u32, request_id: Option<u64>, previous_stamp: Option<i64>, previous_position: Option<i64>, target: i64, now: Instant) -> Self {
        Self { track_id, request_id, previous_stamp, previous_position, target, deadline: Some(now + Duration::from_secs(2)) }
    }

    pub fn awaiting_preview(&self) -> bool {
        self.deadline.is_some()
    }

    pub fn observe(&mut self, stamp: Option<i64>, position: Option<i64>, now: Instant) -> SeekUpdate {
        let moved = position.is_some() && position != self.previous_position;
        let Some(deadline) = self.deadline else {
            // A timeout releases the preview, but a late position still bypasses the drift filter.
            return if moved { SeekUpdate::Readback } else { SeekUpdate::Waiting };
        };
        if position == Some(self.target) || (moved && stamp > self.previous_stamp) {
            SeekUpdate::Readback
        } else if now >= deadline {
            self.deadline = None;
            SeekUpdate::TimedOut
        } else {
            SeekUpdate::Waiting
        }
    }

    /// A seek from the knob can advance the timeline while a popup seek is awaiting readback.
    pub fn after(mut self, previous: Option<Self>) -> Self {
        if self.request_id.is_none() {
            self.request_id = previous.filter(|p| p.track_id == self.track_id).and_then(|p| p.request_id);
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
