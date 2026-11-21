// Keeps one verified knob session over USB serial or opt-in Bluetooth.
// Message rules are in docs/knob-protocol.md; the session logic is in detent::link (tested on any OS).

use detent::link::{FwTimeouts, Session, Snapshot};
use detent::protocol::{Msg, MAX_VERSION, PID, VID};
use std::io::{self, Read, Write};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
const RECONNECT_INTERVAL: Duration = Duration::from_secs(2);
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(60);

pub enum Out {
    Msg(Msg),
    Wired { msg: Msg, generation: u64 },
    /// (art_id, w, h, RGB565): sent only if the knob doesn't have this cover yet
    Cover(u32, u16, u16, Vec<u8>),
    Background(u32, std::sync::Arc<[u8]>),
    /// A new knob firmware image and its version; `report` follows the update
    Firmware { image: Vec<u8>, version: String, generation: u64, report: Report },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transport {
    Usb,
    #[cfg_attr(not(any(feature = "experimental-ble", test)), allow(dead_code))]
    Bluetooth,
}

impl Transport {
    pub fn label(self) -> &'static str {
        match self {
            Self::Usb => "USB",
            Self::Bluetooth => "Bluetooth",
        }
    }

    fn sends_live_message(self, msg: &Msg) -> bool {
        self == Self::Usb || matches!(msg, Msg::NowPlaying { .. } | Msg::MediaSource { .. }
            | Msg::Lyrics { .. } | Msg::LyricsTranslated { .. } | Msg::LyricsNone
            | Msg::PcStats { .. } | Msg::AudioApps(_) | Msg::Mic { .. } | Msg::Monitor { .. }
            | Msg::Focus { .. } | Msg::DialMode { .. } | Msg::Volume { .. })
    }

    fn receives_live_message(self, msg: &Msg) -> bool {
        self == Self::Usb || matches!(msg,
            Msg::LampState { .. } | Msg::SetAppVolume { .. } | Msg::SetMic { .. }
            | Msg::SetMonitor { .. } | Msg::Turn { .. } | Msg::ScopedTurn { .. }
            | Msg::SetDialMode { .. } | Msg::Seek { .. } | Msg::MediaControl { .. })
            || matches!(msg, Msg::Log(text) if text.starts_with("BLE heap "))
    }

    fn snapshot(self, snap: &Mutex<Snapshot>) -> Snapshot {
        let mut current = snap.lock().unwrap().clone();
        if self == Self::Bluetooth {
            current.time = None;
            current.cover = None;
            current.media_background = None;
        }
        current
    }
}

pub enum FwEvent {
    Preparing,
    Progress(usize, usize),
    Rebooting { acknowledged: bool },
    Updated,
    RolledBack(String),
    Unconfirmed(String),
    Failed(String),
}

type Report = Box<dyn Fn(FwEvent) + Send>;

struct Confirmation {
    report: Report,
    previous: String,
    expected: String,
    last_seen: Option<String>,
    deadline: Instant,
}

impl Confirmation {
    fn observe(&mut self, version: &str) -> bool {
        if self.expected.len() <= MAX_VERSION && self.previous != self.expected && version == self.expected {
            return true;
        }
        self.last_seen = Some(version.into());
        false
    }

    fn expire(&self) -> FwEvent {
        if self.expected.len() > MAX_VERSION {
            return FwEvent::Unconfirmed(format!("image version {} exceeds HELLO's {MAX_VERSION}-byte limit; full build identity cannot be checked", self.expected));
        }
        match &self.last_seen {
            Some(version) if self.previous == self.expected && version == &self.expected => {
                FwEvent::Unconfirmed(format!("both builds report {version}"))
            }
            Some(version) if !version.is_empty() && version == &self.previous => FwEvent::RolledBack(version.clone()),
            Some(version) if !version.is_empty() => FwEvent::Unconfirmed(format!("the knob reported {version}")),
            _ => FwEvent::Unconfirmed("no compatible firmware version received after reconnecting".into()),
        }
    }
}

fn expire_confirmation(pending: &mut Option<Confirmation>) {
    if pending.as_ref().is_some_and(|p| Instant::now() >= p.deadline) {
        let p = pending.take().unwrap();
        crate::winutil::log(&format!("knob: confirmation timed out, expected {}, last HELLO version {:?}", p.expected, p.last_seen));
        (p.report)(p.expire());
    }
}

/// The serial port as the session sees it. Reads return at once when nothing is waiting (the link loop paces
/// itself); writes may take up to the port's 2 s timeout, enough for a whole cover and short enough to notice a
/// knob that stopped reading. No FlushFileBuffers: Windows doesn't time it out.
struct Port(Box<dyn serialport::SerialPort>);

impl std::io::Read for Port {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let waiting = self.0.bytes_to_read().map_err(std::io::Error::from)?;
        if waiting == 0 {
            return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "nothing waiting"));
        }
        let n = buf.len().min(waiting as usize);
        self.0.read(&mut buf[..n])
    }
}

impl std::io::Write for Port {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Test-only link to tools/fake_knob.py over TCP (DETENT_KNOB_PORT=tcp:host:port), for PCs where a virtual COM
/// pair can't be installed (com0com's driver is refused with Secure Boot on). Same protocol; the knob's end
/// listens. Reads time out after 1 ms (the link loop paces itself); the knob closing the socket is a disconnect.
struct Tcp(std::net::TcpStream);

impl std::io::Read for Tcp {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self.0.read(buf) {
            Ok(0) => Err(std::io::Error::new(std::io::ErrorKind::ConnectionAborted, "the knob closed the connection")),
            r => r,
        }
    }
}

impl std::io::Write for Tcp {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

fn open_tcp(addr: &str) -> std::io::Result<Tcp> {
    use std::net::ToSocketAddrs;
    let addr = addr.to_socket_addrs()?.next().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no TCP address"))?;
    let s = std::net::TcpStream::connect_timeout(&addr, RECONNECT_INTERVAL)?;
    s.set_nodelay(true)?;
    s.set_read_timeout(Some(Duration::from_millis(1)))?;
    s.set_write_timeout(Some(Duration::from_secs(2)))?;
    Ok(Tcp(s))
}

/// Throws away queued updates (the snapshot already has the latest state); a queued firmware update is
/// answered as failed rather than dropped silently
fn drain(rx: &Receiver<Out>) {
    while let Ok(o) = rx.try_recv() {
        if let Out::Firmware { report, .. } = o {
            report(FwEvent::Failed("the knob disconnected".into()));
        }
    }
}

struct Endpoint {
    name: String,
    serial: Option<String>,
}

trait LinkIo: Read + Write {}
impl<T: Read + Write> LinkIo for T {}
type WiredIo = Box<dyn LinkIo + Send>;

struct Verified<T: Read + Write> {
    session: Session<T>,
    hello: Msg,
}

impl<T: Read + Write> Verified<T> {
    fn open(io: T, deadline: Instant) -> io::Result<Self> {
        let mut session = Session::new(io)?;
        let hello = session.await_hello(deadline)?;
        Ok(Self { session, hello })
    }
}

impl Endpoint {
    fn open(&self) -> io::Result<WiredIo> {
        if let Some(addr) = self.name.strip_prefix("tcp:") {
            return Ok(Box::new(open_tcp(addr)?));
        }
        let mut port = serialport::new(&self.name, 115_200).timeout(Duration::from_secs(2)).open()?;
        // TinyUSB's CDC only sends once the host raises DTR.
        port.write_data_terminal_ready(true)
            .map_err(|e| io::Error::new(io::ErrorKind::Other, format!("couldn't raise DTR: {e}")))?;
        Ok(Box::new(Port(port)))
    }
}

struct Wired {
    endpoint: Endpoint,
    link: Verified<WiredIo>,
}

fn connect_wired(target: Option<&Endpoint>, deadline: Option<Instant>) -> Option<Wired> {
    let endpoint = find_port(target)?;
    let result = endpoint.open().and_then(|io| {
        let limit = Instant::now() + HELLO_TIMEOUT;
        Verified::open(io, deadline.map_or(limit, |end| end.min(limit)))
    });
    match result {
        Ok(link) => Some(Wired { endpoint, link }),
        Err(error) => {
            crate::winutil::log(&format!("knob: {}: {error}", endpoint.name));
            None
        }
    }
}

/// A slow or unresponsive CDC endpoint must not stop polling Bluetooth.
#[cfg(feature = "experimental-ble")]
struct UsbProbe {
    result: Option<Receiver<Option<Wired>>>,
    next: Instant,
}

#[cfg(feature = "experimental-ble")]
impl UsbProbe {
    fn new() -> Self {
        Self { result: None, next: Instant::now() + RECONNECT_INTERVAL }
    }

    fn poll(&mut self) -> Option<Wired> {
        let wired = match self.result.as_ref()?.try_recv() {
            Ok(wired) => wired,
            Err(mpsc::TryRecvError::Empty) => return None,
            Err(mpsc::TryRecvError::Disconnected) => None,
        };
        self.result = None;
        self.next = Instant::now() + RECONNECT_INTERVAL;
        wired
    }

    fn promote(&mut self) -> Option<Wired> {
        let wired = self.poll();
        if wired.is_some() || self.result.is_some() { return wired; }
        if Instant::now() >= self.next {
            let (tx, rx) = mpsc::sync_channel(1);
            let worker = thread::Builder::new().name("knob-usb-probe".into())
                .spawn(move || { let _ = tx.send(connect_wired(None, None)); });
            match worker {
                Ok(_) => self.result = Some(rx),
                Err(error) => {
                    self.next = Instant::now() + RECONNECT_INTERVAL;
                    crate::winutil::log(&format!("knob: could not start USB probe: {error}"));
                }
            }
        }
        None
    }
}

fn find_port(target: Option<&Endpoint>) -> Option<Endpoint> {
    // For testing with tools/fake_knob.py: a virtual COM port (which has no VID/PID), or tcp:host:port
    if let Some(p) = std::env::var_os("DETENT_KNOB_PORT") {
        let name = p.to_string_lossy().into_owned();
        return target.is_none_or(|t| t.name == name).then_some(Endpoint { name, serial: None });
    }
    serialport::available_ports().ok()?.into_iter().find_map(|p| match p.port_type {
        serialport::SerialPortType::UsbPort(u) if u.vid == VID && u.pid == PID => {
            // The knob uses a 12-digit hex USB serial. Windows may expose only the composite
            // interface instance instead, in which case use the original COM name.
            let serial = u.serial_number
                .filter(|s| s.len() == 12 && s.bytes().all(|b| b.is_ascii_hexdigit()))
                .map(|s| s.to_ascii_uppercase());
            let same = target.is_none_or(|t| match &t.serial {
                Some(id) => serial.as_ref() == Some(id),
                None => p.port_name == t.name,
            });
            same.then_some(Endpoint { name: p.port_name, serial })
        }
        _ => None,
    })
}

fn serve<T: Read + Write>(
    s: &mut Session<T>,
    rx: &Receiver<Out>,
    on_msg: &impl Fn(Msg),
    version_before: &str,
    generation: u64,
    transport: Transport,
    on_conn: &impl Fn(Option<Transport>, u64),
    pending: &mut Option<Confirmation>,
    promote: &mut impl FnMut() -> Option<Wired>,
) -> io::Result<Option<Wired>> {
    let poll_interval = if transport == Transport::Bluetooth { 8 } else { 40 };
    loop {
        expire_confirmation(pending);
        if let Some(wired) = promote() { return Ok(Some(wired)); }
        for m in s.poll()? {
            if transport.receives_live_message(&m) { on_msg(m); }
        }
        match rx.recv_timeout(Duration::from_millis(poll_interval)) {
            Ok(Out::Msg(m)) if transport.sends_live_message(&m) => s.send(&m)?,
            Ok(Out::Wired { msg, generation: target }) if transport == Transport::Usb && target == generation => s.send(&msg)?,
            Ok(Out::Cover(id, w, h, px)) if transport == Transport::Usb => s.send_cover(id, w, h, &px)?,
            Ok(Out::Background(id, px)) if transport == Transport::Usb => s.send_background(id, &px, Some(on_msg))?,
            Ok(Out::Firmware { image, version, generation: requested, report }) => {
                if transport != Transport::Usb {
                    report(FwEvent::Failed("connect the knob over USB to update its firmware".into()));
                    continue;
                }
                if requested != generation {
                    report(FwEvent::Failed("the knob connection changed; select the image again".into()));
                    continue;
                }
                if pending.is_some() {
                    report(FwEvent::Failed("still confirming the previous update".into()));
                    continue;
                }
                crate::winutil::log(&format!("knob: updating firmware to {version} ({} bytes)", image.len()));
                on_conn(None, generation);
                report(FwEvent::Preparing);
                let transfer = s.update_firmware(
                    &image, FwTimeouts::default(), &mut |a, b| report(FwEvent::Progress(a, b)),
                    &mut |m| on_msg(m),
                    &mut |phase, elapsed| crate::winutil::log(&format!("knob: {phase} after {} ms", elapsed.as_millis())),
                );
                if let Err(e) = &transfer {
                    crate::winutil::log(&format!("knob: firmware transfer: {}", e.text));
                }
                match transfer {
                    Err(e) if !e.unconfirmed => report(FwEvent::Failed(e.text)),
                    result => {
                        report(FwEvent::Rebooting { acknowledged: result.is_ok() });
                        *pending = Some(Confirmation {
                            report,
                            previous: version_before.into(),
                            expected: version,
                            last_seen: None,
                            deadline: Instant::now() + CONFIRM_TIMEOUT,
                        });
                    }
                }
                return Ok(None);
            }
            Ok(_) | Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Ok(None),
        }
    }
}

fn run_connection<T: Read + Write>(
    mut link: Verified<T>,
    transport: Transport,
    snap: &Mutex<Snapshot>,
    rx: &Receiver<Out>,
    on_msg: &impl Fn(Msg),
    on_conn: &impl Fn(Option<Transport>, u64),
    generation: &mut u64,
    pending: &mut Option<Confirmation>,
    promote: &mut impl FnMut() -> Option<Wired>,
) -> io::Result<Option<Wired>> {
    let Msg::Hello { version, .. } = &link.hello else { unreachable!() };
    expire_confirmation(pending);
    if transport == Transport::Usb && pending.as_mut().is_some_and(|p| p.observe(version)) {
        let p = pending.take().unwrap();
        crate::winutil::log(&format!("knob: reboot confirmed, firmware {version}"));
        (p.report)(FwEvent::Updated);
    }
    drain(rx);
    link.session.send_snapshot(&transport.snapshot(snap))?;
    *generation = generation.wrapping_add(1);
    crate::winutil::log(&format!("knob: connected over {}", transport.label()));
    on_conn(Some(transport), *generation);
    on_msg(link.hello.clone());
    let result = serve(&mut link.session, rx, on_msg, version, *generation,
                       transport, on_conn, pending, promote);
    on_conn(None, *generation);
    result
}

/// Starts the link worker and reports changes to the verified transport.
pub fn start(
    snap: Arc<Mutex<Snapshot>>,
    on_msg: impl Fn(Msg) + Send + 'static,
    on_conn: impl Fn(Option<Transport>, u64) + Send + 'static,
) -> Sender<Out> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut pending: Option<Confirmation> = None;
        let mut target = None;
        let mut replacement: Option<Wired> = None;
        let mut generation = 0u64;
        #[cfg(feature = "experimental-ble")]
        let bluetooth = std::env::var_os("DETENT_KNOB_PORT").is_none()
            && std::env::var("DETENT_KNOB_BLE").as_deref() == Ok("1");
        #[cfg(feature = "experimental-ble")]
        let bluetooth_id = std::env::var("DETENT_KNOB_BLE_ID").ok();
        #[cfg(feature = "experimental-ble")]
        let mut probe = UsbProbe::new();
        loop {
            expire_confirmation(&mut pending);
            let wired = replacement.take().or_else(|| {
                // A probe can outlive BLE. Keep its endpoint and avoid a
                // second open of the same port while it is still pending.
                #[cfg(feature = "experimental-ble")]
                if probe.result.is_some() { return probe.poll(); }
                connect_wired(target.as_ref().filter(|_| pending.is_some()), pending.as_ref().map(|p| p.deadline))
            });
            if let Some(Wired { endpoint, link }) = wired {
                let result = run_connection(link, Transport::Usb, &snap, &rx, &on_msg, &on_conn,
                                            &mut generation, &mut pending, &mut || None);
                if let Err(e) = result {
                    crate::winutil::log(&format!("knob: {}: {e}", endpoint.name));
                }
                target = Some(endpoint);
            } else {
                #[cfg(feature = "experimental-ble")]
                if probe.result.is_some() {
                    // A verified USB session may complete as the BLE session closes.
                    thread::sleep(Duration::from_millis(25));
                    continue;
                }
                #[cfg(feature = "experimental-ble")]
                if bluetooth && pending.is_none() {
                    let result = crate::knob_ble::GattPort::open(bluetooth_id.as_deref())
                        .and_then(|io| Verified::open(io, Instant::now() + HELLO_TIMEOUT));
                    match result {
                        Ok(link) => {
                            match run_connection(link, Transport::Bluetooth, &snap, &rx, &on_msg,
                                                 &on_conn, &mut generation, &mut pending,
                                                 &mut || probe.promote()) {
                                Ok(wired) => replacement = wired,
                                Err(error) => crate::winutil::log(&format!("knob: Bluetooth: {error}")),
                            }
                            if replacement.is_some() { continue; }
                        }
                        Err(error) => crate::winutil::log(&format!("knob: Bluetooth: {error}")),
                    }
                }
            }
            drain(&rx);
            let delay = pending.as_ref().map_or(RECONNECT_INTERVAL, |p| RECONNECT_INTERVAL.min(p.deadline.saturating_duration_since(Instant::now())));
            thread::sleep(delay);
        }
    });
    tx
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MemoryIo(Arc<Mutex<Vec<u8>>>);
    impl Read for MemoryIo {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::new(io::ErrorKind::TimedOut, "no incoming bytes"))
        }
    }
    impl Write for MemoryIo {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> { Ok(()) }
    }

    struct ScriptedIo(io::Cursor<Vec<u8>>);
    impl Read for ScriptedIo {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> { self.0.read(buf) }
    }
    impl Write for ScriptedIo {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> { Ok(buf.len()) }
        fn flush(&mut self) -> io::Result<()> { Ok(()) }
    }
    impl ScriptedIo {
        fn with_messages(messages: &[Msg]) -> Self {
            Self(io::Cursor::new(messages.iter().flat_map(detent::protocol::encode).collect()))
        }
    }

    fn confirmation(previous: &str, expected: &str) -> Confirmation {
        Confirmation {
            report: Box::new(|_| {}),
            previous: previous.into(), expected: expected.into(), last_seen: None,
            deadline: Instant::now() + CONFIRM_TIMEOUT,
        }
    }

    #[test]
    fn transfer_completion_waits_for_a_different_matching_boot_version() {
        let mut pending = confirmation("255dddd", "new-build");
        assert!(matches!(pending.expire(), FwEvent::Unconfirmed(_)));
        assert!(!pending.observe("255dddd"));
        assert!(matches!(pending.expire(), FwEvent::RolledBack(v) if v == "255dddd"));
        assert!(!pending.observe("other-build"));
        assert!(matches!(pending.expire(), FwEvent::Unconfirmed(_)));
        assert!(pending.observe("new-build"));
    }

    #[test]
    fn reinstalling_an_identically_named_build_cannot_prove_success() {
        let mut pending = confirmation("same-name", "same-name");
        assert!(!pending.observe("same-name"));
        assert!(matches!(pending.expire(), FwEvent::Unconfirmed(reason) if reason.contains("both builds")));
    }

    #[test]
    fn long_build_versions_cannot_be_confirmed_from_a_shared_wire_prefix() {
        let prefix = "123456789012345";
        let mut pending = confirmation(prefix, "123456789012345-build-b");
        assert!(!pending.observe(prefix));
        assert!(matches!(pending.expire(), FwEvent::Unconfirmed(reason) if reason.contains("full build identity")));
    }

    #[test]
    fn stale_picker_request_never_reaches_another_verified_session() {
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let io: Box<dyn LinkIo> = Box::new(MemoryIo(bytes.clone()));
        let mut session = Session::new(io).unwrap();
        bytes.lock().unwrap().clear(); // Disregard Detent's initial HELLO.
        let (tx, rx) = mpsc::channel();
        let result = Arc::new(Mutex::new(None));
        let reported = result.clone();
        tx.send(Out::Firmware { image: vec![], version: "new".into(), generation: 1,
            report: Box::new(move |event| *reported.lock().unwrap() = Some(event)) }).unwrap();
        drop(tx);
        serve(&mut session, &rx, &|_| {}, "old", 2, Transport::Usb, &|_, _| {}, &mut None, &mut || None).unwrap();
        assert!(bytes.lock().unwrap().is_empty());
        assert!(matches!(&*result.lock().unwrap(), Some(FwEvent::Failed(reason)) if reason.contains("connection changed")));
    }

    #[test]
    fn bluetooth_filters_wired_messages_and_art_but_preserves_text_and_volume() {
        let volume = Msg::Volume { value: Some(48), muted: false };
        let time = Msg::Time { unix: 5, tz_min: 0 };
        let snapshot = Mutex::new(Snapshot {
            volume: Some(volume.clone()), time: Some(time.clone()),
            cover: Some((1, 1, 1, vec![0, 0])),
            media_background: Some((2, Arc::from([0u8, 0]))),
            ..Default::default()
        });
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let mut session = Session::new(MemoryIo(bytes.clone())).unwrap();
        bytes.lock().unwrap().clear();
        session.send_snapshot(&Transport::Bluetooth.snapshot(&snapshot)).unwrap();
        let (tx, rx) = mpsc::channel();
        let weather = Msg::WeatherLocation { lat: "1".into(), lon: "2".into() };
        let result = Arc::new(Mutex::new(None));
        let reported = result.clone();
        for request in [
            Out::Msg(time), Out::Wired { msg: weather, generation: 1 },
            Out::Msg(Msg::Provision { ssid: "test".into(), pass: "test".into(), lamp_ip: String::new(), lamp_token: String::new() }),
            Out::Cover(1, 1, 1, vec![0, 0]), Out::Background(2, Arc::from([0u8, 0])),
            Out::Firmware { image: vec![], version: "new".into(), generation: 1,
                report: Box::new(move |event| *reported.lock().unwrap() = Some(event)) },
            Out::Msg(Msg::LyricsNone),
        ] {
            tx.send(request).unwrap();
        }
        drop(tx);
        serve(&mut session, &rx, &|_| {}, "old", 1, Transport::Bluetooth, &|_, _| {}, &mut None,
              &mut || None).unwrap();
        let messages = detent::protocol::Decoder::new().push(&bytes.lock().unwrap());
        assert_eq!(messages, [volume, detent::link::nothing_playing(), Msg::LyricsNone, Msg::LyricsNone]);
        assert!(matches!(&*result.lock().unwrap(), Some(FwEvent::Failed(reason)) if reason.contains("USB")));
        assert!(snapshot.lock().unwrap().cover.is_some());
    }

    #[test]
    fn bluetooth_ignores_pre_hello_controls_and_wired_status_frames() {
        let hello = Msg::Hello { proto: detent::protocol::PROTO_VER, version: "test".into(), caps: 0 };
        let live_turn = Msg::ScopedTurn { mode: 1, steps: 1, focus_id: 9 };
        let io = ScriptedIo::with_messages(&[
            Msg::ScopedTurn { mode: 1, steps: 5, focus_id: 9 }, hello,
            Msg::FwStatus { state: 2, offset: 1, text: "irrelevant".into() },
            Msg::Log("Weather location saved".into()), live_turn.clone(),
        ]);
        let mut link = Verified::open(io, Instant::now() + Duration::from_secs(1)).unwrap();
        let (tx, rx) = mpsc::channel();
        drop(tx);
        let seen = Mutex::new(Vec::new());
        serve(&mut link.session, &rx, &|msg| seen.lock().unwrap().push(msg), "test", 1,
              Transport::Bluetooth, &|_, _| {}, &mut None, &mut || None).unwrap();
        assert_eq!(*seen.lock().unwrap(), [live_turn]);
    }

    #[cfg(feature = "experimental-ble")]
    #[test]
    fn usb_probe_only_promotes_after_a_compatible_hello() {
        fn verify(proto: u8) -> Option<Wired> {
            let hello = Msg::Hello { proto, version: "test".into(), caps: 0 };
            let io: WiredIo = Box::new(ScriptedIo::with_messages(&[hello]));
            let link = Verified::open(io, Instant::now() + Duration::from_secs(1)).ok()?;
            Some(Wired { endpoint: Endpoint { name: "mock".into(), serial: None }, link })
        }
        let mut probe = UsbProbe::new();
        let (tx, rx) = mpsc::channel();
        probe.result = Some(rx);
        assert!(probe.promote().is_none()); // USB response is pending; continue serving Bluetooth.
        tx.send(verify(detent::protocol::PROTO_VER + 1)).unwrap();
        assert!(probe.promote().is_none());

        let (tx, rx) = mpsc::channel();
        probe.result = Some(rx);
        tx.send(verify(detent::protocol::PROTO_VER)).unwrap();
        assert_eq!(probe.promote().unwrap().endpoint.name, "mock");
    }
}
