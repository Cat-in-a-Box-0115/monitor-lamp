//! USB/Bluetooth reconnect and promotion policy. Callers perform the actual opens.

use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};

pub const RECONNECT_INTERVAL: Duration = Duration::from_secs(2);

pub enum ProbeResult<W> {
    Idle,
    Pending,
    Failed,
    Verified(W),
}

/// One probe at a time. A slow wired handshake can run alongside Bluetooth.
pub struct UsbProbe<W> {
    result: Option<Receiver<Option<W>>>,
    next: Instant,
}

impl<W> UsbProbe<W> {
    pub fn new(next: Instant) -> Self {
        Self { result: None, next }
    }

    pub fn poll(&mut self, now: Instant) -> ProbeResult<W> {
        let Some(result) = &self.result else { return ProbeResult::Idle };
        let wired = match result.try_recv() {
            Ok(wired) => wired,
            Err(TryRecvError::Empty) => return ProbeResult::Pending,
            Err(TryRecvError::Disconnected) => None,
        };
        self.result = None;
        self.next = now + RECONNECT_INTERVAL;
        match wired {
            Some(wired) => ProbeResult::Verified(wired),
            None => ProbeResult::Failed,
        }
    }

    pub fn promote(&mut self, now: Instant, start_probe: impl FnOnce() -> Option<Receiver<Option<W>>>) -> Option<W> {
        match self.poll(now) {
            ProbeResult::Verified(wired) => return Some(wired),
            ProbeResult::Pending | ProbeResult::Failed => return None,
            ProbeResult::Idle => {}
        }
        if now >= self.next {
            self.result = start_probe();
            if self.result.is_none() {
                self.next = now + RECONNECT_INTERVAL;
            }
        }
        None
    }
}

pub enum Attempt<W> {
    Usb(W),
    Bluetooth,
    WaitForProbe,
    RetryLater,
}

pub enum AfterUsb {
    Reopen,
    TryBluetooth,
    RetryLater,
}

pub struct Arbiter<W> {
    bluetooth_enabled: bool,
    bluetooth_first: bool,
    reopen_wired: bool,
    replacement: Option<W>,
}

impl<W> Arbiter<W> {
    pub fn new(bluetooth_enabled: bool) -> Self {
        Self { bluetooth_enabled, bluetooth_first: false, reopen_wired: false, replacement: None }
    }

    pub fn set_bluetooth_enabled(&mut self, enabled: bool) {
        self.bluetooth_enabled = enabled;
        if !enabled { self.bluetooth_first = false; }
    }

    pub fn choose(
        &mut self, confirming: bool, poll_probe: impl FnOnce() -> ProbeResult<W>,
        connect_usb: impl FnOnce(bool) -> Option<W>,
    ) -> Attempt<W> {
        if let Some(wired) = self.replacement.take() {
            return Attempt::Usb(wired);
        }
        let wired = if std::mem::take(&mut self.bluetooth_first) {
            // A stale COM entry can still show up immediately after USB disconnects.
            None
        } else {
            match poll_probe() {
                ProbeResult::Verified(wired) => Some(wired),
                ProbeResult::Pending => return Attempt::WaitForProbe,
                ProbeResult::Failed => None,
                ProbeResult::Idle => {
                    let same_knob = std::mem::take(&mut self.reopen_wired) || confirming;
                    connect_usb(same_knob)
                }
            }
        };
        if let Some(wired) = wired {
            Attempt::Usb(wired)
        } else if self.bluetooth_enabled && !confirming {
            Attempt::Bluetooth
        } else {
            Attempt::RetryLater
        }
    }

    pub fn after_usb(&mut self, resumed: bool, confirming: bool) -> AfterUsb {
        if resumed {
            self.reopen_wired = true;
            AfterUsb::Reopen
        } else if self.bluetooth_enabled && !confirming {
            self.bluetooth_first = true;
            AfterUsb::TryBluetooth
        } else {
            AfterUsb::RetryLater
        }
    }

    /// Retain a verified USB connection until the Bluetooth open or session yields.
    pub fn promote(&mut self, probe: impl FnOnce() -> Option<W>) -> bool {
        if self.replacement.is_none() {
            self.replacement = probe();
        }
        self.replacement.is_some()
    }
}

pub fn retry_delay(now: Instant, confirmation_deadline: Option<Instant>) -> Duration {
    confirmation_deadline.map_or(RECONNECT_INTERVAL, |deadline| {
        RECONNECT_INTERVAL.min(deadline.saturating_duration_since(now))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::knob_session::Verified;
    use crate::protocol::{encode, Msg, PROTO_VER};
    use std::cell::RefCell;
    use std::io::{self, Cursor, Read, Write};
    use std::sync::mpsc;

    struct FakeIo(Cursor<Vec<u8>>);

    impl Read for FakeIo {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> { self.0.read(buf) }
    }

    impl Write for FakeIo {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> { Ok(buf.len()) }
        fn flush(&mut self) -> io::Result<()> { Ok(()) }
    }

    #[test]
    fn usb_probe_hands_off_only_after_compatible_hello_and_respects_backoff() {
        let now = Instant::now();
        let mut probe = UsbProbe::new(now);
        let mut arbiter = Arbiter::new(true);
        let verify = |proto| {
            let hello = Msg::Hello { proto, version: "fake".into(), caps: 0 };
            Verified::open(FakeIo(Cursor::new(encode(&hello))), now + Duration::from_secs(1)).ok()
        };
        let (tx, rx) = mpsc::channel();
        assert!(matches!(arbiter.choose(false, || ProbeResult::Idle, |_| None), Attempt::Bluetooth));
        assert!(!arbiter.promote(|| probe.promote(now, || Some(rx))));
        assert!(!arbiter.promote(|| probe.promote(now, || panic!("probe already pending"))));
        assert!(matches!(arbiter.choose(false, || probe.poll(now), |_| panic!("COM already open")), Attempt::WaitForProbe));

        tx.send(verify(PROTO_VER + 1)).unwrap();
        assert!(matches!(arbiter.choose(false, || probe.poll(now), |_| panic!("duplicate USB open")), Attempt::Bluetooth));
        assert!(!arbiter.promote(|| probe.promote(now, || panic!("probe was retried before its deadline"))));

        let (tx, rx) = mpsc::channel();
        let now = now + RECONNECT_INTERVAL;
        assert!(!arbiter.promote(|| probe.promote(now, || Some(rx))));
        tx.send(verify(PROTO_VER)).unwrap();
        assert!(arbiter.promote(|| probe.promote(now, || panic!("USB already verified"))));
        assert!(matches!(arbiter.choose(false, || panic!("USB already verified"), |_| None), Attempt::Usb(_)));
    }

    #[test]
    fn wired_resume_and_ota_keep_the_exact_endpoint() {
        let mut arbiter = Arbiter::new(true);
        let attempts = RefCell::new(Vec::new());
        let try_usb = |same_knob| {
            attempts.borrow_mut().push(same_knob);
            None::<()>
        };
        assert!(matches!(arbiter.choose(false, || ProbeResult::Idle, try_usb), Attempt::Bluetooth));
        assert!(matches!(arbiter.after_usb(false, false), AfterUsb::TryBluetooth));
        assert!(matches!(arbiter.choose(false, || ProbeResult::Idle, try_usb), Attempt::Bluetooth));
        assert!(matches!(arbiter.after_usb(true, false), AfterUsb::Reopen));
        assert!(matches!(arbiter.choose(false, || ProbeResult::Idle, try_usb), Attempt::Bluetooth));
        assert!(matches!(arbiter.after_usb(false, true), AfterUsb::RetryLater));
        assert!(matches!(arbiter.choose(true, || ProbeResult::Idle, try_usb), Attempt::RetryLater));
        assert_eq!(*attempts.borrow(), [false, true, true]);
    }

    #[test]
    fn retry_wait_is_shortened_by_confirmation_deadline() {
        let now = Instant::now();
        assert_eq!(retry_delay(now, None), RECONNECT_INTERVAL);
        assert_eq!(retry_delay(now, Some(now + Duration::from_millis(70))), Duration::from_millis(70));
        assert_eq!(retry_delay(now, Some(now)), Duration::ZERO);
    }

    #[test]
    fn bluetooth_selection_changes_keep_verified_usb_first() {
        let mut arbiter = Arbiter::new(false);
        let choose = |arbiter: &mut Arbiter<()>, usb| arbiter.choose(false, || ProbeResult::Idle, |_| usb);
        assert!(matches!(choose(&mut arbiter, None), Attempt::RetryLater));
        arbiter.set_bluetooth_enabled(true);
        assert!(matches!(choose(&mut arbiter, Some(())), Attempt::Usb(())));
        assert!(matches!(choose(&mut arbiter, None), Attempt::Bluetooth));
        assert!(matches!(arbiter.after_usb(false, false), AfterUsb::TryBluetooth));
        arbiter.set_bluetooth_enabled(false);
        assert!(matches!(choose(&mut arbiter, Some(())), Attempt::Usb(())));
    }
}
