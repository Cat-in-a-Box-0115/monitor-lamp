use std::sync::{Arc, Mutex};

#[derive(Clone)]
pub struct Run(Arc<Mutex<bool>>);

impl Run {
    pub(crate) fn new() -> Self { Self(Arc::new(Mutex::new(true))) }

    pub fn active(&self) -> bool {
        *self.0.lock().unwrap()
    }

    pub fn cancel(&self) {
        *self.0.lock().unwrap() = false;
    }

    pub(crate) fn same_as(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// Delivers a frame only if this particular run is still active.
    pub fn run<T>(&self, f: impl FnOnce() -> T) -> Option<T> {
        let active = self.0.lock().unwrap();
        active.then(f)
    }
}

#[derive(Default)]
pub struct CaptureRuns(Mutex<Option<Run>>);

impl CaptureRuns {
    pub fn start(&self) -> Option<Run> {
        let mut current = self.0.lock().unwrap();
        if current.as_ref().is_some_and(Run::active) {
            return None;
        }
        let run = Run::new();
        *current = Some(run.clone());
        Some(run)
    }

    pub fn stop(&self) {
        if let Some(run) = self.0.lock().unwrap().take() {
            run.cancel();
        }
    }

    pub fn is_current(&self, run: &Run) -> bool {
        self.0.lock().unwrap().as_ref().is_some_and(|current| current.same_as(run))
    }

    pub fn active(&self) -> bool {
        self.0.lock().unwrap().as_ref().is_some_and(Run::active)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restarting_rejects_old_frames_and_old_worker_cleanup() {
        let runs = CaptureRuns::default();
        let old = runs.start().unwrap();
        assert!(runs.start().is_none());
        runs.stop();
        let new = runs.start().unwrap();
        let mut shown = 0;
        new.run(|| shown = 2);
        old.run(|| shown = 1);
        old.cancel();
        assert!(!old.active());
        assert!(runs.active());
        assert_eq!(shown, 2);
    }
}
