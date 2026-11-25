use crate::protocol::{Msg, MAX_PASS, MAX_SSID, MAX_TOKEN};
use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetupKind { Wifi, Weather }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetupResult { Saved, Failed, TimedOut, Disconnected, Busy }

pub struct SetupReply {
    kind: SetupKind,
    deadline: Instant,
}

impl SetupKind {
    pub fn of(message: &Msg) -> Option<Self> {
        match message {
            Msg::Provision { .. } => Some(Self::Wifi),
            Msg::WeatherLocation { .. } => Some(Self::Weather),
            _ => None,
        }
    }
}

impl SetupReply {
    pub fn new(kind: SetupKind, now: Instant) -> Self {
        Self { kind, deadline: now + Duration::from_secs(5) }
    }

    pub fn expired(&self, now: Instant) -> bool { now >= self.deadline }

    pub fn observe(&self, message: &Msg) -> Option<SetupResult> {
        let Msg::Log(text) = message else { return None };
        match (self.kind, text.as_str()) {
            (SetupKind::Wifi, "Provisioning saved") |
            (SetupKind::Weather, "Weather location saved") => Some(SetupResult::Saved),
            (SetupKind::Wifi, "Provisioning failed" | "Provisioning contains an invalid NUL") |
            (SetupKind::Weather, "Weather location save failed" | "Invalid weather coordinates") => Some(SetupResult::Failed),
            _ => None,
        }
    }
}

pub fn lamp_credentials(ip: &str, token: &str) -> Result<(String, String), &'static str> {
    let ip: Ipv4Addr = ip.trim().parse().map_err(|_| "Enter a valid IPv4 address.")?;
    let token = token.trim();
    if token.len() != MAX_TOKEN || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("Enter the lamp’s 32-character hexadecimal token.");
    }
    Ok((ip.to_string(), token.to_ascii_lowercase()))
}

pub fn provision(ssid: String, pass: String, ip: &str, token: &str) -> Result<Msg, &'static str> {
    if ssid.is_empty() {
        return Err("Enter the Wi-Fi name.");
    }
    if ssid.len() > MAX_SSID || ssid.contains('\0') {
        return Err("The Wi-Fi name must fit in 32 UTF-8 bytes and cannot contain a NUL.");
    }
    if pass.contains('\0') || pass.len() > MAX_PASS {
        return Err("The Wi-Fi password must fit in 64 UTF-8 bytes and cannot contain a NUL.");
    }
    if !pass.is_empty() && pass.len() < 8 {
        return Err("Use at least 8 bytes for a password, or leave it blank for an open network.");
    }
    if pass.len() == MAX_PASS && !pass.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("A 64-byte Wi-Fi password must be a hexadecimal key.");
    }
    let (lamp_ip, lamp_token) = lamp_credentials(ip, token)
        .map_err(|_| "Add a valid lamp IP address and token on the Lamp page first.")?;
    Ok(Msg::Provision { ssid, pass, lamp_ip, lamp_token })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{encode, Decoder};

    const IP: &str = "192.168.1.5";
    const TOKEN: &str = "0123456789ABCDEF0123456789ABCDEF";

    #[test]
    fn setup_matches_only_the_operation_and_expires_at_its_deadline() {
        let now = Instant::now();
        let wifi = SetupReply::new(SetupKind::Wifi, now);
        let weather = SetupReply::new(SetupKind::Weather, now);
        let log = |s: &str| Msg::Log(s.into());
        assert_eq!(wifi.observe(&log("Weather location saved")), None);
        assert_eq!(weather.observe(&log("Provisioning saved")), None);
        assert_eq!(wifi.observe(&log("Provisioning saved")), Some(SetupResult::Saved));
        assert_eq!(wifi.observe(&log("Provisioning failed")), Some(SetupResult::Failed));
        assert_eq!(weather.observe(&log("Weather location saved")), Some(SetupResult::Saved));
        assert_eq!(weather.observe(&log("Invalid weather coordinates")), Some(SetupResult::Failed));
        assert!(!weather.expired(now + Duration::from_millis(4999)));
        assert!(weather.expired(now + Duration::from_secs(5)));
    }

    #[test]
    fn validates_lamp_ipv4_and_hex_token() {
        assert_eq!(lamp_credentials(IP, TOKEN).unwrap(), (IP.into(), TOKEN.to_ascii_lowercase()));
        for ip in ["", "192.168.1.256", "localhost", "::1"] {
            assert!(lamp_credentials(ip, TOKEN).is_err());
        }
        for token in [&TOKEN[..31], "z123456789ABCDEF0123456789ABCDEF", &"é".repeat(16)] {
            assert!(lamp_credentials(IP, token).is_err());
        }
    }

    #[test]
    fn provision_preserves_ssid_bytes_and_rejects_wire_overflow() {
        let ssid = format!(" {} ", "é".repeat(15));
        let pass = "f".repeat(MAX_PASS);
        let msg = provision(ssid.clone(), pass.clone(), IP, TOKEN).unwrap();
        assert_eq!(Decoder::new().push(&encode(&msg)), [Msg::Provision {
            ssid, pass, lamp_ip: IP.into(), lamp_token: TOKEN.to_ascii_lowercase(),
        }]);
        assert!(provision("é".repeat(17), "".into(), IP, TOKEN).is_err());
        assert!(provision("home".into(), "é".repeat(33), IP, TOKEN).is_err());
        assert!(provision("home".into(), "é".repeat(32), IP, TOKEN).is_err());
        assert!(provision("home\0extra".into(), "".into(), IP, TOKEN).is_err());
        assert!(provision("home".into(), "".into(), IP, TOKEN).is_ok());
    }
}
