use crate::capture_run::Run;

#[derive(Default)]
pub struct AlbumColour {
    run: Option<Run>,
    last_art: Option<u64>,
    current: Option<(u64, u32)>,
}

impl AlbumColour {
    pub fn running(&self) -> bool { self.run.is_some() }

    pub fn start(&mut self) -> Option<(Run, u32)> {
        self.run.get_or_insert_with(Run::new);
        self.transition()
    }

    pub fn stop(&mut self) {
        if let Some(run) = self.run.take() { run.cancel(); }
        self.last_art = None;
    }

    pub fn update(&mut self, playing: bool, art: Option<u64>, accent: u32) -> Option<(Run, u32)> {
        self.current = art.filter(|_| playing).map(|key| (key, accent));
        self.transition()
    }

    fn transition(&mut self) -> Option<(Run, u32)> {
        let run = self.run.as_ref()?;
        let (art, accent) = self.current?;
        if self.last_art == Some(art) { return None; }
        self.last_art = Some(art);
        Some((run.clone(), accent))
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
        assert!(mode.update(true, Some(1), 10).is_none());
        assert!(mode.update(false, Some(2), 20).is_none());
        assert!(mode.update(true, None, 30).is_none());
        assert!(mode.update(true, Some(1), 10).is_none());
        assert_eq!(mode.update(true, Some(2), 20).unwrap().1, 20);
        mode.stop();
        assert!(first.run(|| panic!("switched away")).is_none());
        assert_eq!(mode.start().unwrap().1, 20);
        assert!(mode.update(true, Some(2), 20).is_none());
        assert!(!first.active());
    }
}
