use std::time::{Duration, Instant};

const ACTIVE_RESCAN: Duration = Duration::from_secs(1);
const IDLE_RESCAN: Duration = Duration::from_secs(5);
pub const INITIAL_ART_WAIT: Duration = Duration::from_secs(5);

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
}
