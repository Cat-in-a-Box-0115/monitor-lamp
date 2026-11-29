use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

/// Publish an observed brightness at startup, after writes, and when polling detects an external change.
pub fn run(
    requests: &Receiver<u8>,
    poll: Duration,
    mut read: impl FnMut() -> Option<u8>,
    mut set: impl FnMut(u8),
    mut publish: impl FnMut(Option<u8>),
) {
    let mut last = read();
    publish(last);
    loop {
        let wrote = match requests.recv_timeout(poll) {
            Ok(mut level) => {
                while let Ok(next) = requests.try_recv() {
                    level = next;
                }
                set(level.min(100));
                true
            }
            Err(RecvTimeoutError::Timeout) => false,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        let observed = read();
        if wrote || observed != last {
            last = observed;
            publish(observed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::thread;

    #[test]
    fn coalesces_writes_and_publishes_even_an_unchanged_readback() {
        let (tx, rx) = mpsc::channel();
        for level in [45, 55, 120] {
            tx.send(level).unwrap();
        }
        drop(tx);
        let mut writes = Vec::new();
        let mut published = Vec::new();
        run(&rx, Duration::ZERO, || Some(40), |b| writes.push(b), |b| published.push(b));
        assert_eq!(writes, [100]);
        assert_eq!(published, [Some(40), Some(40)]);
    }

    #[test]
    fn publishes_observed_external_changes_and_disappearance() {
        let (tx, rx) = mpsc::channel();
        let (updates, seen) = mpsc::channel();
        let worker = thread::spawn(move || {
            let mut reads = 0;
            run(&rx, Duration::from_millis(1), || {
                reads += 1;
                match reads {
                    1 | 2 => Some(40),
                    3 => Some(35),
                    _ => None,
                }
            }, |_| panic!("polling must not write"), |b| { updates.send(b).unwrap(); });
        });
        for expected in [Some(40), Some(35), None] {
            assert_eq!(seen.recv_timeout(Duration::from_secs(2)).unwrap(), expected);
        }
        drop(tx);
        worker.join().unwrap();
    }
}
