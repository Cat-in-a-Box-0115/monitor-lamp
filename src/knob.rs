// Keeps one verified knob session over USB serial or opt-in Bluetooth.
// Message rules are in docs/knob-protocol.md; the session logic is in detent::link (tested on any OS).

use detent::knob_session::{drain, expire_confirmation, run_connection, Confirmation, Runtime, Verified};
pub use detent::knob_session::{FwEvent, Out, Transport};
use detent::knob_transport::{retry_delay, AfterUsb, Arbiter, Attempt, RECONNECT_INTERVAL};
#[cfg(not(feature = "experimental-ble"))]
use detent::knob_transport::ProbeResult;
#[cfg(feature = "experimental-ble")]
use detent::knob_transport::UsbProbe;
use detent::link::{Snapshot, UsbResumed};
use detent::protocol::{Msg, PID, VID};
use std::io::{self, Read, Write};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const HELLO_TIMEOUT: Duration = Duration::from_secs(5);

/// The serial port as the session sees it. Reads return at once when nothing is waiting (the link loop paces
/// itself); writes may take up to the port's 2 s timeout. No FlushFileBuffers: Windows doesn't time it out.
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
trait LinkIo: Read + Write {}
impl<T: Read + Write> LinkIo for T {}
type WiredIo = Box<dyn LinkIo + Send>;

struct Endpoint {
    name: String,
    serial: Option<String>,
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

#[cfg(feature = "experimental-ble")]
fn start_usb_probe() -> Option<Receiver<Option<Wired>>> {
    let (tx, rx) = mpsc::sync_channel(1);
    let worker = thread::Builder::new().name("knob-usb-probe".into())
        .spawn(move || { let _ = tx.send(connect_wired(None, None)); });
    match worker {
        Ok(_) => Some(rx),
        Err(error) => {
            crate::winutil::log(&format!("knob: could not start USB probe: {error}"));
            None
        }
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

struct WindowsRuntime;

impl Runtime for WindowsRuntime {
    fn now(&self) -> Instant { Instant::now() }

    fn receive(&self, rx: &Receiver<Out>, transport: Transport, art_pending: bool) -> Result<Out, TryRecvError> {
        if art_pending {
            return rx.try_recv();
        }
        let interval = if transport == Transport::Bluetooth { 8 } else { 40 };
        rx.recv_timeout(Duration::from_millis(interval)).map_err(|error| match error {
            RecvTimeoutError::Timeout => TryRecvError::Empty,
            RecvTimeoutError::Disconnected => TryRecvError::Disconnected,
        })
    }

    fn log(&self, message: &str) { crate::winutil::log(message); }
}

/// Starts the link worker and reports changes to the verified transport.
pub fn start(
    snap: Arc<Mutex<Snapshot>>,
    on_msg: impl Fn(Msg) + Send + 'static,
    on_conn: impl Fn(Option<Transport>, u64) + Send + 'static,
) -> Sender<Out> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let runtime = WindowsRuntime;
        let mut pending: Option<Confirmation> = None;
        let mut target = None;
        let mut generation = 0u64;
        #[cfg(feature = "experimental-ble")]
        let bluetooth = std::env::var_os("DETENT_KNOB_PORT").is_none()
            && std::env::var("DETENT_KNOB_BLE").as_deref() == Ok("1");
        #[cfg(feature = "experimental-ble")]
        let bluetooth_id = std::env::var("DETENT_KNOB_BLE_ID").ok();
        #[cfg(not(feature = "experimental-ble"))]
        let bluetooth = false;
        let mut arbiter = Arbiter::new(bluetooth);
        #[cfg(feature = "experimental-ble")]
        let mut probe = UsbProbe::new(runtime.now() + RECONNECT_INTERVAL);
        loop {
            expire_confirmation(&runtime, &mut pending);
            let deadline = pending.as_ref().map(|p| p.deadline);
            let attempt = arbiter.choose(pending.is_some(), || {
                #[cfg(feature = "experimental-ble")]
                return probe.poll(runtime.now());
                #[cfg(not(feature = "experimental-ble"))]
                ProbeResult::Idle
            }, |same_knob| {
                connect_wired(target.as_ref().filter(|_| same_knob), deadline)
            });
            match attempt {
                Attempt::Usb(Wired { endpoint, link }) => {
                    let result = run_connection(&runtime, link, Transport::Usb, &snap, &rx, &on_msg, &on_conn,
                                                &mut generation, &mut pending, &mut || None::<Wired>);
                    let resumed = result.as_ref().is_err_and(|error| {
                        error.get_ref().is_some_and(|inner| inner.is::<UsbResumed>())
                    });
                    if let Err(e) = result {
                        crate::winutil::log(&format!("knob: {}: {e}", endpoint.name));
                    }
                    target = Some(endpoint);
                    match arbiter.after_usb(resumed, pending.is_some()) {
                        AfterUsb::Reopen => continue,
                        AfterUsb::TryBluetooth => {
                            #[cfg(feature = "experimental-ble")]
                            {
                                probe = UsbProbe::new(runtime.now() + RECONNECT_INTERVAL);
                            }
                            continue;
                        }
                        AfterUsb::RetryLater => {}
                    }
                }
                #[cfg(feature = "experimental-ble")]
                Attempt::WaitForProbe => {
                    thread::sleep(Duration::from_millis(25));
                    continue;
                }
                #[cfg(feature = "experimental-ble")]
                Attempt::Bluetooth => {
                    let started = runtime.now();
                    let result = crate::knob_ble::GattPort::open(bluetooth_id.as_deref())
                        .and_then(|io| Verified::open(io, runtime.now() + HELLO_TIMEOUT));
                    match result {
                        Ok(link) => {
                            crate::winutil::log(&format!("knob: Bluetooth HELLO after {} ms", started.elapsed().as_millis()));
                            match run_connection(&runtime, link, Transport::Bluetooth, &snap, &rx, &on_msg,
                                                 &on_conn, &mut generation, &mut pending,
                                                 &mut || probe.promote(runtime.now(), start_usb_probe)) {
                                Ok(wired) => {
                                    if arbiter.promote(|| wired) { continue; }
                                }
                                Err(error) => crate::winutil::log(&format!("knob: Bluetooth: {error}")),
                            }
                        }
                        Err(error) => crate::winutil::log(&format!("knob: Bluetooth after {} ms: {error}", started.elapsed().as_millis())),
                    }
                }
                #[cfg(not(feature = "experimental-ble"))]
                Attempt::Bluetooth | Attempt::WaitForProbe => unreachable!(),
                Attempt::RetryLater => {}
            }
            drain(&rx);
            thread::sleep(retry_delay(runtime.now(), pending.as_ref().map(|p| p.deadline)));
        }
    });
    tx
}
