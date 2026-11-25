use std::sync::{Condvar, Mutex};
use std::time::Duration;

/// One pending wake is enough when the worker checks all its sources each time.
#[derive(Default)]
pub struct Wake {
    pending: Mutex<bool>,
    ready: Condvar,
}

impl Wake {
    pub fn signal(&self) {
        *self.pending.lock().unwrap() = true;
        self.ready.notify_one();
    }

    pub fn wait(&self, timeout: Duration) -> bool {
        let pending = self.pending.lock().unwrap();
        let (mut pending, _) = self.ready.wait_timeout_while(pending, timeout, |p| !*p).unwrap();
        std::mem::take(&mut *pending)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wakes_before_wait_are_retained_and_coalesced() {
        let wake = Wake::default();
        wake.signal();
        wake.signal();
        assert!(wake.wait(Duration::ZERO));
        assert!(!wake.wait(Duration::ZERO));
    }
}
