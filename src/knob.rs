// The knob over USB serial: finds it by VID/PID, keeps one session open, reconnects when it's replugged.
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
    /// (art_id, w, h, RGB565): sent only if the knob doesn't have this cover yet
    Cover(u32, u16, u16, Vec<u8>),
    Background(u32, std::sync::Arc<[u8]>),
    /// A new knob firmware image and its version; `report` follows the update
    Firmware { image: Vec<u8>, version: String, generation: u64, report: Report },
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

impl Endpoint {
    fn open(&self) -> io::Result<Box<dyn LinkIo>> {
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

fn serve(
    s: &mut Session<Box<dyn LinkIo>>,
    rx: &Receiver<Out>,
    on_msg: &impl Fn(Msg),
    version_before: &str,
    generation: u64,
    on_conn: &impl Fn(bool, u64),
    pending: &mut Option<Confirmation>,
) -> io::Result<()> {
    loop {
        expire_confirmation(pending);
        for m in s.poll()? {
            on_msg(m);
        }
        match rx.recv_timeout(Duration::from_millis(40)) {
            Ok(Out::Msg(m)) => s.send(&m)?,
            Ok(Out::Cover(id, w, h, px)) => s.send_cover(id, w, h, &px)?,
            Ok(Out::Background(id, px)) => s.send_background(id, &px, Some(on_msg))?,
            Ok(Out::Firmware { image, version, generation: requested, report }) => {
                if requested != generation {
                    report(FwEvent::Failed("the knob connection changed; select the image again".into()));
                    continue;
                }
                if pending.is_some() {
                    report(FwEvent::Failed("still confirming the previous update".into()));
                    continue;
                }
                crate::winutil::log(&format!("knob: updating firmware to {version} ({} bytes)", image.len()));
                on_conn(false, generation);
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
                return Ok(());
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        }
    }
}

/// Starts the link thread. Send live updates through the returned sender; keep `snap` current so a
/// reconnect can send everything again. `on_conn(true/false)` reports the knob coming and going.
pub fn start(
    snap: Arc<Mutex<Snapshot>>,
    on_msg: impl Fn(Msg) + Send + 'static,
    on_conn: impl Fn(bool, u64) + Send + 'static,
) -> Sender<Out> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut pending: Option<Confirmation> = None;
        let mut target = None;
        let mut generation = 0u64;
        loop {
            expire_confirmation(&mut pending);
            if let Some(port) = find_port(target.as_ref().filter(|_| pending.is_some())) {
                let mut run = || -> io::Result<()> {
                    let mut s = Session::new(port.open()?)?;
                    let deadline = Instant::now() + HELLO_TIMEOUT;
                    let hello = s.await_hello(pending.as_ref().map_or(deadline, |p| p.deadline.min(deadline)))?;
                    let Msg::Hello { version, .. } = &hello else { unreachable!() };
                    expire_confirmation(&mut pending);
                    if pending.as_mut().is_some_and(|p| p.observe(version)) {
                        let p = pending.take().unwrap();
                        crate::winutil::log(&format!("knob: reboot confirmed, firmware {version}"));
                        (p.report)(FwEvent::Updated);
                    }
                    drain(&rx);
                    let current = snap.lock().unwrap().clone();
                    s.send_snapshot(&current)?;
                    crate::winutil::log(&format!("knob: connected on {}", port.name));
                    generation = generation.wrapping_add(1);
                    on_conn(true, generation);
                    on_msg(hello.clone());
                    let result = serve(&mut s, &rx, &on_msg, version, generation, &on_conn, &mut pending);
                    on_conn(false, generation);
                    result
                };
                if let Err(e) = run() {
                    crate::winutil::log(&format!("knob: {}: {e}", port.name));
                }
                target = Some(port);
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
        serve(&mut session, &rx, &|_| {}, "old", 2, &|_, _| {}, &mut None).unwrap();
        assert!(bytes.lock().unwrap().is_empty());
        assert!(matches!(&*result.lock().unwrap(), Some(FwEvent::Failed(reason)) if reason.contains("connection changed")));
    }
}
