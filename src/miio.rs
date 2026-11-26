// Xiaomi miIO protocol client (UDP 54321). Unlike Yeelight's LAN protocol it has no
// per-minute command quota, which is what makes real-time screen sync possible.

use crate::capture_run::Run;
use crate::power_request::Request;
use aes::cipher::{block_padding::Pkcs7, BlockDecryptMut, BlockEncryptMut, KeyIvInit};
use md5::{Digest, Md5};
use serde_json::{json, Value};
use std::fmt;
use std::net::{SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

type Enc = cbc::Encryptor<aes::Aes128>;
type Dec = cbc::Decryptor<aes::Aes128>;

const PORT: u16 = 54321;
const HEADER: usize = 32;
const MAX_REPLY: usize = 4096;

#[derive(Debug, Clone)]
pub enum Error {
    /// No (matching) reply in time; worth retrying
    Timeout(String),
    /// The lamp answered with an error; retrying won't help
    Lamp(String),
    NotSetUp,
    Superseded,
    SocketReplaced,
}

impl Error {
    pub(crate) fn retryable(&self) -> bool {
        matches!(self, Self::Timeout(_) | Self::SocketReplaced)
    }
}

#[derive(Clone, Copy)]
pub enum Guard<'a> {
    Power(Request<'a>),
    Schedule(Request<'a>, Request<'a>),
    Stream(&'a Run),
}

impl Guard<'_> {
    fn run<T>(self, f: impl FnOnce() -> T) -> Option<T> {
        match self {
            Guard::Power(request) => request.run(f),
            Guard::Schedule(power, schedule) => power.run(|| schedule.run(f)).flatten(),
            Guard::Stream(run) => run.run(f),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Error::Timeout(m) | Error::Lamp(m) => f.write_str(m),
            Error::Superseded => f.write_str("Lamp command superseded"),
            Error::SocketReplaced => f.write_str("Lamp socket was replaced"),
            Error::NotSetUp => f.write_str("Lamp not set up — add its IP and token in Settings"),
        }
    }
}

fn md5(parts: &[&[u8]]) -> [u8; 16] {
    let mut h = Md5::new();
    for p in parts {
        h.update(p);
    }
    h.finalize().into()
}

#[derive(Clone, Copy)]
struct Handshake {
    dev_id: [u8; 4],
    stamp: u32,
    at: Instant,
}

fn valid_header(packet: &[u8]) -> bool {
    packet.len() >= HEADER && packet[..2] == [0x21, 0x31]
        && usize::from(u16::from_be_bytes([packet[2], packet[3]])) == packet.len()
}

fn parse_hello(packet: &[u8]) -> Option<Handshake> {
    if packet.len() != HEADER || !valid_header(packet) {
        return None;
    }
    let dev_id: [u8; 4] = packet[8..12].try_into().ok()?;
    if matches!(dev_id, [0, 0, 0, 0] | [0xff, 0xff, 0xff, 0xff]) {
        return None;
    }
    Some(Handshake {
        dev_id,
        stamp: u32::from_be_bytes(packet[12..16].try_into().ok()?),
        at: Instant::now(),
    })
}

pub struct Miio {
    endpoint: SocketAddrV4,
    token: [u8; 16],
    key: [u8; 16],
    iv: [u8; 16],
    sock: Mutex<UdpSocket>, // request/response; one call at a time
    // A connected socket, used by send_now() while Windows is ending the
    // session: the packet is on the wire before the call returns.
    fast: Option<UdpSocket>,
    hs: Mutex<Option<Handshake>>,
    next_id: AtomicU32,
}

impl Miio {
    pub fn new(ip: &str, token_hex: &str) -> Option<Miio> {
        Self::at(SocketAddrV4::new(ip.parse().ok()?, PORT), token_hex)
    }

    fn at(endpoint: SocketAddrV4, token_hex: &str) -> Option<Miio> {
        let token: [u8; 16] = hex::decode(token_hex).ok()?.try_into().ok()?;
        let key = md5(&[&token]);
        let iv = md5(&[&key, &token]);
        let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
        let fast = UdpSocket::bind("0.0.0.0:0").ok().filter(|s| s.connect(endpoint).is_ok());
        let seed = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0);
        Some(Miio {
            endpoint,
            token,
            key,
            iv,
            sock: Mutex::new(sock),
            fast,
            hs: Mutex::new(None),
            next_id: AtomicU32::new(1 + seed % 10_000),
        })
    }

    /// Fire-and-forget; uses the last handshake, so it only works if the lamp was
    /// reached recently. Returns false if it couldn't send.
    pub fn send_now(&self, method: &str, params: Value) -> bool {
        let Some(fast) = &self.fast else { return false };
        let Some(hs) = *self.hs.lock().unwrap() else { return false };
        if hs.at.elapsed() > Duration::from_secs(600) {
            return false;
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        fast.send(&self.packet(&hs, id, method, &params)).is_ok()
    }

    pub fn call(&self, method: &str, params: Value, timeout: Duration, retries: u32, request: Option<Guard<'_>>) -> Result<Value, Error> {
        let sock = self.sock.lock().unwrap();
        let mut err = Error::Timeout(self.no_reply());
        for _ in 0..=retries {
            if request.is_some_and(|r| r.run(|| ()).is_none()) {
                return Err(Error::Superseded);
            }
            match self.try_call(&sock, method, &params, timeout, request) {
                Ok(v) => return Ok(v),
                Err(e @ (Error::Lamp(_) | Error::Superseded)) => return Err(e),
                Err(e) => err = e,
            }
        }
        Err(err)
    }

    fn no_reply(&self) -> String {
        format!("No reply from lamp at {}", self.endpoint.ip())
    }

    fn try_call(&self, sock: &UdpSocket, method: &str, params: &Value, timeout: Duration, request: Option<Guard<'_>>) -> Result<Value, Error> {
        let hs = self.handshake(sock, timeout)?;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let packet = self.packet(&hs, id, method, params);
        let send = || sock.send_to(&packet, self.endpoint);
        match request {
            Some(r) => r.run(send).ok_or(Error::Superseded)?,
            None => send(),
        }.map_err(|e| Error::Timeout(e.to_string()))?;
        let deadline = Instant::now() + timeout;
        loop {
            let Some(msg) = self.recv(sock, deadline) else {
                *self.hs.lock().unwrap() = None; // force a fresh handshake next time
                return Err(Error::Timeout(self.no_reply()));
            };
            let Some(resp) = self.decode(&msg, hs.dev_id) else { continue };
            if resp["id"].as_u64() != Some(id as u64) {
                continue; // a late answer to an earlier, timed-out request
            }
            if let Some(e) = resp.get("error") {
                let m = e["message"].as_str().map(str::to_string).unwrap_or_else(|| e.to_string());
                return Err(Error::Lamp(format!("Lamp error: {m}")));
            }
            return Ok(resp["result"].clone());
        }
    }

    fn handshake(&self, sock: &UdpSocket, timeout: Duration) -> Result<Handshake, Error> {
        if let Some(hs) = *self.hs.lock().unwrap() {
            if hs.at.elapsed() < Duration::from_secs(60) {
                return Ok(hs);
            }
        }
        let mut hello = [0xffu8; HEADER];
        hello[..4].copy_from_slice(&[0x21, 0x31, 0x00, 0x20]);
        sock.send_to(&hello, self.endpoint).map_err(|e| Error::Timeout(e.to_string()))?;
        let deadline = Instant::now() + timeout;
        while let Some(msg) = self.recv(sock, deadline) {
            if let Some(hs) = parse_hello(&msg) {
                *self.hs.lock().unwrap() = Some(hs);
                return Ok(hs);
            }
        }
        Err(Error::Timeout(self.no_reply()))
    }

    /// Next miIO packet before the deadline, or None
    fn recv(&self, sock: &UdpSocket, deadline: Instant) -> Option<Vec<u8>> {
        // An extra byte distinguishes a truncated UDP datagram from a maximum-size reply.
        let mut buf = [0u8; MAX_REPLY + 1];
        loop {
            let left = deadline.checked_duration_since(Instant::now())?;
            if left.is_zero() {
                return None;
            }
            sock.set_read_timeout(Some(left)).ok()?;
            match sock.recv_from(&mut buf) {
                Ok((n, source)) if source == SocketAddr::V4(self.endpoint) && (HEADER..=MAX_REPLY).contains(&n) =>
                    return Some(buf[..n].to_vec()),
                Ok(_) => continue,
                // WouldBlock/TimedOut when the timeout runs out; on Windows an ICMP
                // "port unreachable" also lands here as ConnectionReset
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => continue,
                #[cfg(windows)]
                Err(e) if e.raw_os_error() == Some(10040) => continue, // WSAEMSGSIZE
                Err(_) => return None,
            }
        }
    }

    fn packet(&self, hs: &Handshake, id: u32, method: &str, params: &Value) -> Vec<u8> {
        let text = json!({ "id": id, "method": method, "params": params }).to_string();
        let body = Enc::new(&self.key.into(), &self.iv.into()).encrypt_padded_vec_mut::<Pkcs7>(text.as_bytes());
        let mut head = [0u8; HEADER];
        head[0..2].copy_from_slice(&0x2131u16.to_be_bytes());
        head[2..4].copy_from_slice(&((HEADER + body.len()) as u16).to_be_bytes());
        head[8..12].copy_from_slice(&hs.dev_id);
        let stamp = hs.stamp.wrapping_add(1 + hs.at.elapsed().as_secs() as u32);
        head[12..16].copy_from_slice(&stamp.to_be_bytes());
        // Checksum = md5(header with the token in the checksum field + body)
        head[16..32].copy_from_slice(&self.token);
        let sum = md5(&[&head, &body]);
        head[16..32].copy_from_slice(&sum);
        [head.as_slice(), &body].concat()
    }

    fn decode(&self, msg: &[u8], dev_id: [u8; 4]) -> Option<Value> {
        if !valid_header(msg) || msg[8..12] != dev_id {
            return None;
        }
        let body = &msg[HEADER..];
        if body.is_empty() || body.len() % 16 != 0 {
            return None;
        }
        let sum = md5(&[&msg[..16], &self.token, body]);
        let diff = sum.iter().zip(&msg[16..HEADER]).fold(0, |diff, (expected, actual)| diff | (expected ^ actual));
        if diff != 0 {
            return None;
        }
        let plain = Dec::new(&self.key.into(), &self.iv.into()).decrypt_padded_vec_mut::<Pkcs7>(body).ok()?;
        // Some miIO firmware includes terminal NULs inside the padding.
        let end = plain.iter().rposition(|&byte| byte != 0)? + 1;
        serde_json::from_slice(&plain[..end]).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scheduled_send_requires_current_power_and_auto_state() {
        let power = crate::power_request::PowerRequests::default();
        let schedule = crate::power_request::PowerRequests::default();
        let resume = Guard::Schedule(power.current(), schedule.current());
        assert_eq!(resume.run(|| "apply"), Some("apply"));
        schedule.next(); // Auto Off
        assert_eq!(resume.run(|| "apply"), None);
        let resume = Guard::Schedule(power.current(), schedule.current());
        power.next(); // Desk Off
        assert_eq!(resume.run(|| "apply"), None);
    }

    const TOKEN: &str = "00112233445566778899aabbccddeeff";
    const ID: [u8; 4] = [0x12, 0x34, 0x56, 0x78];

    fn hello() -> [u8; HEADER] {
        let mut bytes = [0; HEADER];
        bytes[..4].copy_from_slice(&[0x21, 0x31, 0x00, 0x20]);
        bytes[8..12].copy_from_slice(&ID);
        bytes[12..16].copy_from_slice(&1234u32.to_be_bytes());
        bytes
    }

    #[test]
    fn handshake_checks_magic_length_and_device_id() {
        let reply = hello();
        let hs = parse_hello(&reply).unwrap();
        assert_eq!(hs.dev_id, ID);
        assert_eq!(hs.stamp, 1234);
        for (offset, byte) in [(0, 0), (3, 33)] {
            let mut invalid = reply;
            invalid[offset] = byte;
            assert!(parse_hello(&invalid).is_none());
        }
        for invalid_id in [[0; 4], [0xff; 4]] {
            let mut invalid = reply;
            invalid[8..12].copy_from_slice(&invalid_id);
            assert!(parse_hello(&invalid).is_none());
        }
        assert!(parse_hello(&reply[..31]).is_none());
    }

    #[test]
    fn data_validation_rejects_wrong_device_length_or_checksum() {
        let miio = Miio::new("127.0.0.1", TOKEN).unwrap();
        let hs = parse_hello(&hello()).unwrap();
        let msg = miio.packet(&hs, 42, "get_prop", &json!(["power"]));
        assert_eq!(miio.decode(&msg, ID).unwrap()["id"], 42);
        assert!(miio.decode(&msg, [0, 0, 0, 1]).is_none());
        assert!(miio.decode(&msg[..msg.len() - 1], ID).is_none());
        for offset in [0, 3, 8, 16, HEADER] {
            let mut corrupt = msg.clone();
            corrupt[offset] ^= 1;
            assert!(miio.decode(&corrupt, ID).is_none());
        }
        let wrong_token = Miio::new("127.0.0.1", &"00".repeat(16)).unwrap();
        assert!(wrong_token.decode(&msg, ID).is_none());
        assert!(miio.decode(&hello(), ID).is_none());
    }

    #[test]
    fn receiver_ignores_datagrams_from_another_port() {
        let lamp = UdpSocket::bind("127.0.0.1:0").unwrap();
        let wrong_peer = UdpSocket::bind("127.0.0.1:0").unwrap();
        let SocketAddr::V4(endpoint) = lamp.local_addr().unwrap() else { unreachable!() };
        let miio = Miio::at(endpoint, TOKEN).unwrap();
        let sock = miio.sock.lock().unwrap();
        let port = sock.local_addr().unwrap().port();
        let mut wrong = hello();
        wrong[15] ^= 1;
        wrong_peer.send_to(&wrong, ("127.0.0.1", port)).unwrap();
        lamp.send_to(&hello(), ("127.0.0.1", port)).unwrap();
        let got = miio.recv(&sock, Instant::now() + Duration::from_secs(1)).unwrap();
        assert_eq!(got, hello());
    }
}
