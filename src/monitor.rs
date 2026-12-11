use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

/// Publish an observed brightness at startup, after writes, and when polling detects an external change.
pub fn run(
    requests: &Receiver<u8>,
    poll: Duration,
    read: impl FnMut() -> Option<u8>,
    set: impl FnMut(u8),
    publish: impl FnMut(Option<u8>),
) {
    run_with_timing(requests, poll, Duration::ZERO, Duration::ZERO, read, set, publish);
}

/// Like `run`, with a short post-write settle wait (waking early if another write arrives) and one
/// follow-up confirmation read `recheck` after the last write.
pub fn run_with_timing(
    requests: &Receiver<u8>,
    poll: Duration,
    settle: Duration,
    recheck: Duration,
    mut read: impl FnMut() -> Option<u8>,
    mut set: impl FnMut(u8),
    mut publish: impl FnMut(Option<u8>),
) {
    let mut last = read();
    publish(last);
    let mut queued: Option<u8> = None;
    let mut recheck_pending = false;
    loop {
        let mut level = queued.take();
        let mut force_publish = false;
        let mut just_wrote = false;

        if level.is_none() {
            let wait = if recheck_pending { recheck.min(poll) } else { poll };
            match requests.recv_timeout(wait) {
                Ok(next) => level = Some(next),
                Err(RecvTimeoutError::Timeout) => {
                    if recheck_pending {
                        recheck_pending = false;
                        force_publish = true;
                    }
                }
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }

        if let Some(mut target) = level {
            loop {
                while let Ok(next) = requests.try_recv() {
                    target = next;
                }
                set(target.min(100));
                if !settle.is_zero() {
                    if let Ok(next) = requests.recv_timeout(settle) {
                        target = next;
                        continue;
                    }
                } else if let Ok(next) = requests.try_recv() {
                    target = next;
                    continue;
                }
                break;
            }
            just_wrote = true;
            force_publish = true;
            recheck_pending = !recheck.is_zero();
        }

        let observed = read();
        if let Ok(next) = requests.try_recv() {
            queued = Some(next);
            continue;
        }
        if just_wrote && observed.is_none() && last.is_some() && !recheck.is_zero() {
            continue;
        }
        if force_publish || observed != last {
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

    #[test]
    fn skips_stale_readback_when_newer_request_arrives_during_read() {
        let (tx, rx) = mpsc::channel();
        let tx_read = tx.clone();
        tx.send(45).unwrap();
        let mut writes = Vec::new();
        let mut published = Vec::new();
        let mut reads = 0;
        let mut tx_opt = Some(tx);
        let mut tx_read_opt = Some(tx_read);

        run(
            &rx,
            Duration::from_secs(60),
            || {
                reads += 1;
                match reads {
                    1 => Some(40),
                    2 => {
                        // Newer request arrives while the readback for 45 is still running.
                        if let Some(s) = tx_read_opt.take() {
                            s.send(65).unwrap();
                        }
                        tx_opt.take();
                        Some(45)
                    }
                    _ => Some(65),
                }
            },
            |b| writes.push(b),
            |b| published.push(b),
        );
        assert_eq!(writes, [45, 65]);
        assert_eq!(published, [Some(40), Some(65)]);
    }

    #[test]
    fn skips_readback_when_newer_request_arrives_during_set_or_settle() {
        let (tx, rx) = mpsc::channel();
        let mut tx_set = Some(tx.clone());
        tx.send(45).unwrap();
        drop(tx);
        let mut writes = Vec::new();
        let mut published = Vec::new();
        let mut reads = 0;

        run_with_timing(
            &rx,
            Duration::from_secs(60),
            Duration::from_millis(20),
            Duration::ZERO,
            || {
                reads += 1;
                if reads == 1 { Some(40) } else { Some(65) }
            },
            |b| {
                writes.push(b);
                if b == 45 {
                    if let Some(s) = tx_set.take() {
                        s.send(65).unwrap();
                    }
                }
            },
            |b| published.push(b),
        );
        assert_eq!(writes, [45, 65]);
        assert_eq!(reads, 2);
        assert_eq!(published, [Some(40), Some(65)]);
    }

    #[test]
    fn transient_post_write_failure_holds_monitor_until_recheck_confirms() {
        let (tx, rx) = mpsc::channel();
        let (updates, seen) = mpsc::channel();
        let worker = thread::spawn(move || {
            let mut reads = 0;
            run_with_timing(
                &rx,
                Duration::from_secs(60),
                Duration::ZERO,
                Duration::from_millis(10),
                || {
                    reads += 1;
                    match reads {
                        1 => Some(40), // startup
                        2 => None,     // transient failure right after first write
                        3 => Some(45), // recheck recovers
                        4 => None,     // transient failure right after second write
                        _ => None,     // recheck confirms monitor gone
                    }
                },
                |_| {},
                |b| { updates.send(b).unwrap(); },
            );
        });
        assert_eq!(seen.recv_timeout(Duration::from_secs(2)).unwrap(), Some(40));
        tx.send(45).unwrap();
        // Should skip the transient None and publish the recovered 45 on recheck.
        assert_eq!(seen.recv_timeout(Duration::from_secs(2)).unwrap(), Some(45));
        tx.send(50).unwrap();
        // Persistent disappearance is confirmed and published on recheck.
        assert_eq!(seen.recv_timeout(Duration::from_secs(2)).unwrap(), None);
        drop(tx);
        worker.join().unwrap();
    }

    #[test]
    fn recheck_publishes_unchanged_refused_value_once_then_normal_polls_stay_quiet() {
        let (tx, rx) = mpsc::channel();
        let (updates, seen) = mpsc::channel();
        let worker = thread::spawn(move || {
            run_with_timing(
                &rx,
                Duration::from_millis(25),
                Duration::ZERO,
                Duration::from_millis(10),
                || Some(40),
                |_| {},
                |b| { updates.send(b).unwrap(); },
            );
        });
        assert_eq!(seen.recv_timeout(Duration::from_secs(2)).unwrap(), Some(40));
        tx.send(45).unwrap();
        // Immediate post-write readback + one post-write confirmation recheck.
        assert_eq!(seen.recv_timeout(Duration::from_secs(2)).unwrap(), Some(40));
        assert_eq!(seen.recv_timeout(Duration::from_secs(2)).unwrap(), Some(40));
        // Subsequent unchanged polls must stay quiet.
        assert!(seen.recv_timeout(Duration::from_millis(80)).is_err());
        drop(tx);
        worker.join().unwrap();
    }
}
