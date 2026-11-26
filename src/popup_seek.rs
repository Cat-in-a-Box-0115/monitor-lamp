use std::time::Instant;

#[derive(Clone, Copy)]
pub struct Timeline {
    pub track_id: u32,
    pub duration_ms: u32,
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
        (u128::from(self.position_ms) + elapsed).min(u128::from(self.duration_ms)) as u32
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
        self.current = timeline.filter(|t| t.track_id != 0 && t.duration_ms != 0);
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

    pub fn display(&self, now: Instant) -> Option<(u32, u32)> {
        if self.dragging.is_some() { return None; }
        let timeline = self.current?;
        let position = self.pending.map_or(timeline, |(_, preview)| preview).position_at(now);
        Some((timeline.duration_ms, position.min(timeline.duration_ms)))
    }

    pub fn release(&mut self, position_ms: u32, now: Instant) -> Option<Seek> {
        let drag = self.dragging.take()?;
        let current = self.current.filter(|t| t.track_id == drag.track_id)?;
        let position_ms = position_ms.min(drag.duration_ms).min(current.duration_ms);
        self.next_request = self.next_request.wrapping_add(1);
        self.pending = Some((self.next_request, Timeline { position_ms, measured_at: now, ..current }));
        Some(Seek { position_ms, track_id: current.track_id, request_id: self.next_request })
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
        seek.update(Some(first), None);
        assert_eq!(seek.display(now + Duration::from_secs(2)), Some((6000, 3000)));
        seek.start();
        seek.update(Some(second), None);
        assert_eq!(seek.display(now), None);
        assert_eq!(seek.release(2000, now), None);
        assert_eq!(seek.display(now + Duration::from_secs(5)), Some((3000, 1000)));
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
        let initial = Timeline { track_id: 1, duration_ms: 6000, position_ms: 1000, playing: false, measured_at: now };
        let mut seek = Scrubber::default();
        seek.update(Some(initial), None);
        seek.start();
        let first = seek.release(2000, now).unwrap();
        assert_eq!(seek.display(now), Some((6000, 2000)));
        seek.start();
        let second = seek.release(3000, now).unwrap();
        assert_ne!(first.request_id, second.request_id);
        seek.update(Some(Timeline { position_ms: 2000, ..initial }), Some(first.request_id));
        assert_eq!(seek.display(now), Some((6000, 3000)));
        seek.reject(first.request_id);
        assert_eq!(seek.display(now), Some((6000, 3000)));
        seek.update(Some(Timeline { position_ms: 2990, ..initial }), Some(second.request_id));
        assert_eq!(seek.display(now), Some((6000, 2990)));
        seek.start();
        let rejected = seek.release(3990, now).unwrap();
        seek.reject(rejected.request_id);
        assert_eq!(seek.display(now), Some((6000, 2990)));
    }
}
