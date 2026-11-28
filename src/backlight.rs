use crate::power_request::Request;
use crate::protocol::BacklightChange;
use std::time::{Duration, Instant};

pub struct Write<'a> {
    pub change: BacklightChange,
    pub request: Request<'a>,
}

impl Write<'_> {
    pub fn merge(&mut self, newer: Self) {
        if !self.request.is_current() {
            self.change = BacklightChange::default();
        }
        self.change.merge(newer.change);
        self.request = newer.request;
    }
}

const QUIET: Duration = Duration::from_millis(300);
const MAX_WAIT: Duration = Duration::from_secs(1);

/// Read after the writes settle, or once per second during a continuous turn.
#[derive(Default)]
pub struct Readback(Option<(Instant, Instant)>);

impl Readback {
    /// The first write of a burst needs a timer. Later writes extend its quiet period.
    pub fn written(&mut self, now: Instant) -> bool {
        let first = self.0.is_none();
        let limit = self.0.map_or(now + MAX_WAIT, |(_, limit)| limit);
        self.0 = Some((now + QUIET, limit));
        first
    }

    pub fn remaining(&mut self, now: Instant) -> Duration {
        let delay = self.0.map_or(Duration::ZERO, |(quiet, limit)| quiet.min(limit).saturating_duration_since(now));
        if delay.is_zero() {
            self.0 = None;
        }
        delay
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::power_request::{Intent, Output, PowerRequests};

    #[test]
    fn picker_and_knob_share_the_latest_colour_and_off_cancels_it() {
        let power = PowerRequests::default();
        let on = power.begin(Output::Back, Intent::On).for_output(Output::Back);
        let mut pending = Write { request: on, change: BacklightChange { power: Some(true), rgb: Some(0x0000ff) } };
        pending.merge(Write { request: on, change: BacklightChange { power: None, rgb: Some(0xff0000) } });
        assert_eq!(pending.change, BacklightChange { power: Some(true), rgb: Some(0xff0000) });

        let off = power.begin(Output::Back, Intent::Off).for_output(Output::Back);
        pending.merge(Write { request: off, change: BacklightChange { power: Some(false), rgb: None } });
        assert_eq!(pending.change, BacklightChange { power: Some(false), rgb: None });
        assert!(pending.request.is_current());

        let on = power.begin(Output::Back, Intent::On).for_output(Output::Back);
        pending.merge(Write { request: on, change: BacklightChange { power: None, rgb: Some(0x00ff00) } });
        assert_eq!(pending.change, BacklightChange { power: None, rgb: Some(0x00ff00) });
    }

    #[test]
    fn readback_waits_for_quiet_after_the_last_write() {
        let start = Instant::now();
        let ms = Duration::from_millis;
        let mut readback = Readback::default();
        assert!(readback.written(start));
        assert!(!readback.written(start + ms(100)));
        assert!(!readback.written(start + ms(200)));
        assert_eq!(readback.remaining(start + ms(300)), ms(200));
        assert!(readback.remaining(start + ms(500)).is_zero());
        assert!(readback.written(start + ms(700)));
    }

    #[test]
    fn readback_is_bounded_during_a_continuous_turn() {
        let start = Instant::now();
        let mut readback = Readback::default();
        assert!(readback.written(start));
        for step in 1..=10 {
            assert!(!readback.written(start + Duration::from_millis(step * 100)));
        }
        assert!(readback.remaining(start + MAX_WAIT).is_zero());
        assert!(readback.written(start + MAX_WAIT + Duration::from_millis(100)));
    }
}
