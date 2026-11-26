use std::collections::HashMap;
use std::time::{Duration, Instant};

const RETRY_DELAY: Duration = Duration::from_secs(5);

pub struct Identity {
    pub name: String,
    pub serial: Option<Serial>,
}

/// The knob firmware uses its factory MAC as its USB serial.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Serial(String);

impl Serial {
    pub fn parse(serial: &str) -> Option<Self> {
        let serial = serial.to_ascii_uppercase();
        (serial.len() == 12 && serial.bytes().all(|b| b.is_ascii_hexdigit())
            && serial != "000000000000" && serial != "FFFFFFFFFFFF").then_some(Self(serial))
    }
}

impl Identity {
    pub fn matches(&self, candidate: &Self) -> bool {
        match &self.serial {
            Some(serial) => candidate.serial.as_ref() == Some(serial),
            None => candidate.name == self.name,
        }
    }
}

#[derive(Default)]
pub struct PortBackoff(HashMap<String, Instant>);

impl PortBackoff {
    pub fn prune(&mut self, now: Instant) {
        self.0.retain(|_, until| *until > now);
    }

    pub fn ready(&self, name: &str, now: Instant) -> bool {
        self.0.get(name).is_none_or(|until| *until <= now)
    }

    pub fn failed(&mut self, name: String, now: Instant) {
        self.0.insert(name, now + RETRY_DELAY);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn busy_port_does_not_hold_back_other_candidates() {
        let now = Instant::now();
        let mut backoff = PortBackoff::default();
        backoff.failed("COM1".into(), now);
        assert!(!backoff.ready("COM1", now));
        assert!(backoff.ready("COM2", now));
        assert!(backoff.ready("COM1", now + RETRY_DELAY));
    }

    #[test]
    fn ota_target_follows_serial_to_new_port_without_accepting_a_different_knob() {
        let target = Identity { name: "COM1".into(), serial: Serial::parse("00112233aabb") };
        assert!(!target.matches(&Identity { name: "COM1".into(), serial: Serial::parse("00112233aabc") }));
        assert!(target.matches(&Identity { name: "COM2".into(), serial: Serial::parse("00112233AABB") }));
        let target = Identity { name: "COM1".into(), serial: None };
        assert!(!target.matches(&Identity { name: "COM2".into(), serial: None }));
        assert!(target.matches(&Identity { name: "COM1".into(), serial: None }));
    }

    #[test]
    fn missing_or_placeholder_usb_serials_are_not_device_identities() {
        for serial in ["", "0123456789", "6&2060DD35&0&0000", "000000000000", "ffffffffffff"] {
            assert!(Serial::parse(serial).is_none());
        }
    }
}
