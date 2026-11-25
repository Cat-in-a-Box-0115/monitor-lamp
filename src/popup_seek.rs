use std::time::Instant;

#[derive(Clone, Copy)]
pub struct Timeline {
    pub track_id: u32,
    pub duration_ms: u32,
    pub position_ms: u32,
    pub playing: bool,
    pub measured_at: Instant,
}

impl Timeline {
    fn position_at(self, now: Instant) -> u32 {
        let elapsed = if self.playing { now.saturating_duration_since(self.measured_at).as_millis() } else { 0 };
        (u128::from(self.position_ms) + elapsed).min(u128::from(self.duration_ms)) as u32
    }
}

#[derive(Default)]
pub struct Scrubber {
    current: Option<Timeline>,
    dragging: Option<Timeline>,
}

impl Scrubber {
    pub fn update(&mut self, timeline: Option<Timeline>) {
        self.current = timeline.filter(|t| t.track_id != 0 && t.duration_ms != 0);
        if self.current.is_none() { self.cancel(); }
    }

    pub fn visible(&self) -> bool { self.current.is_some() }

    pub fn start(&mut self) {
        if self.dragging.is_none() { self.dragging = self.current; }
    }

    pub fn cancel(&mut self) { self.dragging = None; }

    pub fn display(&self, now: Instant) -> Option<(u32, u32)> {
        if self.dragging.is_some() { return None; }
        self.current.map(|timeline| (timeline.duration_ms, timeline.position_at(now)))
    }

    pub fn release(&mut self, position_ms: u32) -> Option<(u32, u32)> {
        let drag = self.dragging.take()?;
        let current = self.current.filter(|t| t.track_id == drag.track_id)?;
        Some((position_ms.min(drag.duration_ms).min(current.duration_ms), drag.track_id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn seek_tracks_pointer_down_and_discards_release_after_a_track_change() {
        let now = Instant::now();
        let first = Timeline { track_id: 1, duration_ms: 6000, position_ms: 1000, playing: true, measured_at: now };
        let second = Timeline { track_id: 2, duration_ms: 3000, playing: false, ..first };
        let mut seek = Scrubber::default();
        seek.update(Some(first));
        assert_eq!(seek.display(now + Duration::from_secs(2)), Some((6000, 3000)));
        seek.start();
        seek.update(Some(second));
        assert_eq!(seek.display(now), None);
        assert_eq!(seek.release(2000), None);
        assert_eq!(seek.display(now + Duration::from_secs(5)), Some((3000, 1000)));
        seek.start();
        assert_eq!(seek.release(5000), Some((3000, 2)));
        seek.start();
        seek.update(None);
        assert!(!seek.visible());
        seek.update(Some(second));
        assert_eq!(seek.release(500), None);
    }
}
