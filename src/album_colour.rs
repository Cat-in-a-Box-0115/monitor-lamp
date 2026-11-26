use crate::capture_run::Run;

#[derive(Default)]
pub struct AlbumColour {
    active: bool,
    applied: Option<u64>,
    failed: Option<u64>,
    in_flight: Option<(u64, Run)>,
    current: Option<(u64, u32)>,
}

impl AlbumColour {
    pub fn running(&self) -> bool { self.active }

    pub fn start(&mut self) -> Option<(Run, u32)> {
        self.active = true;
        self.failed = None;
        self.transition()
    }

    pub fn stop(&mut self) {
        self.active = false;
        self.cancel_send();
        self.applied = None;
        self.failed = None;
    }

    pub fn update(&mut self, playing: bool, art: Option<u64>, accent: u32) -> Option<(Run, u32)> {
        self.current = art.filter(|_| playing).map(|key| (key, accent));
        self.transition()
    }

    pub fn sent(&mut self, run: &Run, success: bool) {
        if let Some((art, _)) = self.in_flight.as_ref().filter(|(_, sent)| sent.same_as(run)) {
            if success {
                self.applied = Some(*art);
            } else {
                self.failed = Some(*art);
            }
            self.cancel_send();
        }
    }

    fn cancel_send(&mut self) {
        if let Some((_, run)) = self.in_flight.take() { run.cancel(); }
    }

    fn transition(&mut self) -> Option<(Run, u32)> {
        let (art, accent) = self.current?;
        if self.in_flight.as_ref().is_some_and(|(key, _)| *key != art) {
            self.cancel_send();
        }
        if !self.active || self.applied == Some(art) || self.failed == Some(art) || self.in_flight.is_some() { return None; }
        // The lamp may apply this write even if its reply is lost or superseded.
        self.applied = None;
        self.failed = None;
        let run = Run::new();
        self.in_flight = Some((art, run.clone()));
        Some((run, accent))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changes_once_per_artwork_and_holds_when_paused_or_missing() {
        let mut mode = AlbumColour::default();
        assert!(mode.update(true, Some(1), 10).is_none());
        let (first, rgb) = mode.start().unwrap();
        assert_eq!(rgb, 10);
        mode.sent(&first, true);
        assert!(mode.update(true, Some(1), 10).is_none());
        assert!(mode.update(false, Some(2), 20).is_none());
        assert!(mode.update(true, None, 30).is_none());
        assert!(mode.update(true, Some(1), 10).is_none());
        let (second, rgb) = mode.update(true, Some(2), 20).unwrap();
        assert_eq!(rgb, 20);
        mode.stop();
        assert!(second.run(|| panic!("switched away")).is_none());
        assert_eq!(mode.start().unwrap().1, 20);
        assert!(mode.update(true, Some(2), 20).is_none());
        assert!(!first.active());
    }

    #[test]
    fn failed_cover_is_retried_on_recovery_and_obsolete_results_are_ignored() {
        let mut mode = AlbumColour::default();
        mode.start();
        let (first, _) = mode.update(true, Some(1), 10).unwrap();
        assert!(mode.start().is_none());
        mode.sent(&first, false);
        assert!(mode.update(true, Some(1), 10).is_none());
        let (retry, rgb) = mode.start().unwrap();
        assert_eq!(rgb, 10);
        let (next, rgb) = mode.update(true, Some(2), 20).unwrap();
        assert_eq!(rgb, 20);
        assert!(!retry.active());
        mode.sent(&retry, true);
        assert!(mode.start().is_none());
        mode.sent(&next, false);
        let (pending, rgb) = mode.start().unwrap();
        assert_eq!(rgb, 20);
        mode.sent(&pending, true);
        assert!(mode.start().is_none());
        let (old, _) = mode.update(true, Some(1), 10).unwrap();
        assert_eq!(mode.update(true, Some(2), 20).unwrap().1, 20);
        assert!(!old.active());
        mode.stop();
        assert!(mode.update(true, Some(2), 20).is_none());
    }
}
