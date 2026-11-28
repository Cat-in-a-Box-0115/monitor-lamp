use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

/// Runs `f` on a worker thread with one call in flight; values pushed meanwhile
/// replace each other, so only the newest one is sent next.
pub struct Latest<T> {
    slot: Mutex<Option<T>>,
    busy: AtomicBool,
    f: Box<dyn Fn(T) + Send + Sync>,
}

impl<T: Send + 'static> Latest<T> {
    pub fn new(f: impl Fn(T) + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Latest { slot: Mutex::new(None), busy: AtomicBool::new(false), f: Box::new(f) })
    }

    pub fn busy(&self) -> bool {
        self.busy.load(Ordering::Relaxed)
    }

    pub fn push(self: &Arc<Self>, v: T) {
        self.push_with(v, |old, new| *old = new);
    }

    pub fn push_with(self: &Arc<Self>, v: T, merge: impl FnOnce(&mut T, T)) {
        {
            let mut slot = self.slot.lock().unwrap();
            match slot.as_mut() {
                Some(old) => merge(old, v),
                None => *slot = Some(v),
            }
        }
        if self.busy.swap(true, Ordering::AcqRel) {
            return;
        }
        let me = self.clone();
        thread::spawn(move || loop {
            let next = me.slot.lock().unwrap().take();
            match next {
                Some(v) => (me.f)(v),
                None => {
                    me.busy.store(false, Ordering::Release);
                    // Something may have arrived between take() and the store above
                    if me.slot.lock().unwrap().is_some() && !me.busy.swap(true, Ordering::AcqRel) {
                        continue;
                    }
                    break;
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn burst_during_read_leaves_only_the_newest_follow_up() {
        let (started, runs) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        let blocked = Mutex::new(blocked);
        let work = Latest::new(move |seq| {
            started.send(seq).unwrap();
            if seq == 1 {
                blocked.lock().unwrap().recv().unwrap();
            }
        });
        let timeout = Duration::from_secs(2);
        work.push(1);
        assert_eq!(runs.recv_timeout(timeout).unwrap(), 1);
        for seq in 2..=100 {
            work.push(seq);
        }
        assert!(runs.try_recv().is_err());
        release.send(()).unwrap();
        assert_eq!(runs.recv_timeout(timeout).unwrap(), 100);
        drop(work);
        assert_eq!(runs.recv_timeout(timeout), Err(mpsc::RecvTimeoutError::Disconnected));
    }
}
