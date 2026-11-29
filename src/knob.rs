// Keeps one verified knob session over USB serial or opt-in Bluetooth.
// Message rules are in docs/knob-protocol.md; the session logic is in detent::link (tested on any OS).

use detent::knob_session::{drain, expire_confirmation, run_connection, Confirmation, Runtime, SetupTimedOut, Verified};
pub use detent::knob_session::{FwEvent, Out, Outbox, Transport};
use detent::knob_transport::{retry_delay, AfterUsb, Arbiter, Attempt, RECONNECT_INTERVAL};
#[cfg(not(all(windows, feature = "experimental-ble")))]
use detent::knob_transport::ProbeResult;
#[cfg(all(windows, feature = "experimental-ble"))]
use detent::knob_transport::UsbProbe;
#[cfg(all(windows, feature = "experimental-ble"))]
use detent::ble_selection::{preference, Preference};
use detent::link::{Snapshot, UsbResumed};
use detent::protocol::{Msg, PID, VID};
use detent::usb_discovery::{Identity as Endpoint, PortBackoff, Serial};
use detent::wake::Wake;
use std::io::{self, Read, Write};
#[cfg(all(windows, feature = "experimental-ble"))]
use std::sync::mpsc;
use std::sync::mpsc::{Receiver, TryRecvError};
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

fn open_wired(endpoint: &Endpoint) -> io::Result<WiredIo> {
    if let Some(addr) = endpoint.name.strip_prefix("tcp:") {
        return Ok(Box::new(open_tcp(addr)?));
    }
    let mut port = serialport::new(&endpoint.name, 115_200).timeout(Duration::from_secs(2)).open()?;
    if endpoint.serial.is_some() && !usb_mapping_is_current(endpoint) {
        return Err(io::Error::new(io::ErrorKind::NotConnected, "USB device changed while opening the serial port"));
    }
    // TinyUSB's CDC only sends once the host raises DTR.
    port.write_data_terminal_ready(true)
        .map_err(|e| io::Error::new(io::ErrorKind::Other, format!("couldn't raise DTR: {e}")))?;
    Ok(Box::new(Port(port)))
}

struct Wired {
    endpoint: Endpoint,
    link: Verified<WiredIo>,
}

fn connect_wired(
    target: Option<&Endpoint>, deadline: Option<Instant>, backoff: &Mutex<PortBackoff>,
) -> Option<Wired> {
    let mut backoff = backoff.lock().unwrap();
    backoff.prune(Instant::now());
    for endpoint in find_ports(target) {
        let now = Instant::now();
        if deadline.is_some_and(|end| end <= now) {
            break;
        }
        if !backoff.ready(&endpoint.name, now) {
            continue;
        }
        let result = open_wired(&endpoint).and_then(|io| {
            let limit = Instant::now() + HELLO_TIMEOUT;
            Verified::open(io, deadline.map_or(limit, |end| end.min(limit)))
        });
        match result {
            Ok(link) => return Some(Wired { endpoint, link }),
            Err(error) => {
                crate::logging::log(&format!("knob: {}: {error}", endpoint.name));
                backoff.failed(endpoint.name, Instant::now());
            }
        }
    }
    None
}

#[cfg(all(windows, feature = "experimental-ble"))]
fn start_usb_probe(backoff: &Arc<Mutex<PortBackoff>>, wake: &Arc<Wake>) -> Option<Receiver<Option<Wired>>> {
    let (tx, rx) = mpsc::sync_channel(1);
    let backoff = backoff.clone();
    let wake = wake.clone();
    let worker = thread::Builder::new().name("knob-usb-probe".into()).spawn(move || {
        let _ = tx.send(connect_wired(None, None, &backoff));
        wake.signal();
    });
    match worker {
        Ok(_) => Some(rx),
        Err(error) => {
            crate::logging::log(&format!("knob: could not start USB probe: {error}"));
            None
        }
    }
}

fn find_ports(target: Option<&Endpoint>) -> Vec<Endpoint> {
    // For testing with tools/fake_knob.py: a virtual COM port (which has no VID/PID), or tcp:host:port
    if let Some(p) = std::env::var_os("DETENT_KNOB_PORT") {
        let name = p.to_string_lossy().into_owned();
        let endpoint = Endpoint { name, serial: None };
        return target.is_none_or(|t| t.matches(&endpoint)).then_some(endpoint).into_iter().collect();
    }
    serialport::available_ports().unwrap_or_default().into_iter().filter_map(|p| {
        let serial = usb_serial(knob_usb_info(&p.port_type)?);
        let endpoint = Endpoint { name: p.port_name, serial };
        target.is_none_or(|t| t.matches(&endpoint)).then_some(endpoint)
    }).collect()
}

fn knob_usb_info(port: &serialport::SerialPortType) -> Option<&serialport::UsbPortInfo> {
    match port {
        serialport::SerialPortType::UsbPort(u) if u.vid == VID && u.pid == PID => Some(u),
        _ => None,
    }
}

fn usb_serial(info: &serialport::UsbPortInfo) -> Option<Serial> {
    // Windows can expose a composite interface instance instead of the knob's
    // hardware serial. Such ports can still be used without OTA confirmation.
    info.serial_number.as_deref().and_then(Serial::parse)
}

fn usb_mapping_is_current(endpoint: &Endpoint) -> bool {
    let Ok(ports) = serialport::available_ports() else { return false };
    endpoint.still_maps_to(ports.into_iter().map(|p| Endpoint {
        name: p.port_name,
        serial: knob_usb_info(&p.port_type).and_then(usb_serial),
    }))
}

#[cfg(all(windows, feature = "experimental-ble"))]
struct BleEnvironment {
    enabled: bool,
    id: Option<String>,
    wired_override: bool,
}

#[cfg(all(windows, feature = "experimental-ble"))]
impl BleEnvironment {
    fn with_preference<T>(&self, read: impl FnOnce(Preference<'_>) -> T) -> T {
        let settings = crate::app().settings.lock().unwrap();
        read(preference(settings.ble_device_id.as_deref(), self.id.as_deref(), self.enabled, self.wired_override))
    }

    fn selects(&self, id: Option<&str>) -> bool {
        self.with_preference(|choice| choice == id.map_or(Preference::Automatic, Preference::Exact))
    }
}

struct HostRuntime<'a> {
    wake: &'a Wake,
    keep_running: Option<&'a dyn Fn() -> bool>,
    usb_endpoint: Option<&'a Endpoint>,
}

impl Runtime for HostRuntime<'_> {
    fn now(&self) -> Instant { Instant::now() }

    fn keep_running(&self) -> bool { self.keep_running.is_none_or(|check| check()) }

    fn usb_identity_current(&self) -> bool {
        self.usb_endpoint.is_some_and(usb_mapping_is_current)
    }

    fn receive(&self, rx: &Receiver<Out>, transport: Transport, art_pending: bool) -> Result<Out, TryRecvError> {
        let result = rx.try_recv();
        if !art_pending && matches!(result, Err(TryRecvError::Empty)) {
            // BLE notifications wake the worker. Keep a fallback for silent disconnects and USB discovery.
            let interval = if transport == Transport::Bluetooth { 250 } else { 40 };
            self.wake.wait(Duration::from_millis(interval));
        }
        result
    }

    fn log(&self, message: &str) { crate::logging::log(message); }
}

/// Starts the link worker and reports changes to the verified transport.
pub fn start(
    snap: Arc<Mutex<Snapshot>>,
    on_msg: impl Fn(Msg) + Send + 'static,
    on_conn: impl Fn(Option<Transport>, u64) + Send + 'static,
    on_ble_status: impl Fn(String) + Send + 'static,
) -> Outbox {
    let wake = Arc::new(Wake::default());
    let (out, rx) = Outbox::new(wake.clone());
    thread::spawn(move || {
        let runtime = HostRuntime { wake: &wake, keep_running: None, usb_endpoint: None };
        let mut pending: Option<Confirmation> = None;
        let mut target = None;
        let mut generation = 0u64;
        let backoff = Arc::new(Mutex::new(PortBackoff::default()));
        #[cfg(all(windows, feature = "experimental-ble"))]
        let ble = BleEnvironment {
            enabled: std::env::var("DETENT_KNOB_BLE").as_deref() == Ok("1"),
            id: std::env::var("DETENT_KNOB_BLE_ID").ok(),
            wired_override: std::env::var_os("DETENT_KNOB_PORT").is_some(),
        };
        #[cfg(all(windows, feature = "experimental-ble"))]
        let mut selected = None;
        #[cfg(all(windows, feature = "experimental-ble"))]
        let mut last_status = String::new();
        #[cfg(all(windows, feature = "experimental-ble"))]
        let mut status = |new: String| {
            if last_status != new {
                last_status = new.clone();
                on_ble_status(new);
            }
        };
        #[cfg(not(all(windows, feature = "experimental-ble")))]
        let _ = on_ble_status;
        let mut arbiter = Arbiter::new(false);
        #[cfg(all(windows, feature = "experimental-ble"))]
        let mut probe = UsbProbe::new(runtime.now());
        loop {
            #[cfg(all(windows, feature = "experimental-ble"))]
            let bluetooth_id = {
                let current = ble.with_preference(|choice| match choice {
                    Preference::Disabled => (false, None),
                    Preference::Automatic => (true, None),
                    Preference::Exact(id) => (true, Some(id.to_owned())),
                });
                if selected.as_ref() != Some(&current) {
                    status(if ble.wired_override {
                        "Bluetooth bypassed by the USB test port."
                    } else if current.0 {
                        "Looking for the paired Bluetooth knob…"
                    } else {
                        "Choose a paired device to enable Bluetooth."
                    }.into());
                    selected = Some(current.clone());
                }
                arbiter.set_bluetooth_enabled(current.0);
                current.1
            };
            expire_confirmation(&runtime, &mut pending);
            let deadline = pending.as_ref().map(|p| p.deadline);
            let attempt = arbiter.choose(pending.is_some(), || {
                #[cfg(all(windows, feature = "experimental-ble"))]
                return probe.poll(runtime.now());
                #[cfg(not(all(windows, feature = "experimental-ble")))]
                ProbeResult::Idle
            }, |same_knob| {
                connect_wired(target.as_ref().filter(|_| same_knob), deadline, &backoff)
            });
            match attempt {
                Attempt::Usb(Wired { endpoint, link }) => {
                    let usb_runtime = HostRuntime { usb_endpoint: Some(&endpoint), ..runtime };
                    let result = run_connection(&usb_runtime, link, Transport::Usb, endpoint.serial.as_ref(), &snap, &rx, &on_msg, &on_conn,
                                                &mut generation, &mut pending, &mut || None::<Wired>);
                    let resumed = result.as_ref().is_err_and(|error| {
                        error.get_ref().is_some_and(|inner| inner.is::<UsbResumed>() || inner.is::<SetupTimedOut>())
                    });
                    if let Err(e) = result {
                        crate::logging::log(&format!("knob: {}: {e}", endpoint.name));
                    }
                    target = Some(endpoint);
                    #[cfg(all(windows, feature = "experimental-ble"))]
                    arbiter.set_bluetooth_enabled(ble.with_preference(|choice| choice != Preference::Disabled));
                    match arbiter.after_usb(resumed, pending.is_some()) {
                        AfterUsb::Reopen => continue,
                        AfterUsb::TryBluetooth => {
                            #[cfg(all(windows, feature = "experimental-ble"))]
                            {
                                probe = UsbProbe::new(runtime.now());
                            }
                            continue;
                        }
                        AfterUsb::RetryLater => {}
                    }
                }
                #[cfg(all(windows, feature = "experimental-ble"))]
                Attempt::WaitForProbe => {
                    wake.wait(Duration::from_millis(250));
                    continue;
                }
                #[cfg(all(windows, feature = "experimental-ble"))]
                Attempt::Bluetooth => {
                    let started = runtime.now();
                    let id = bluetooth_id.as_deref();
                    let keep_running = || ble.selects(id);
                    let mut interrupt = || !keep_running()
                        || arbiter.promote(|| probe.promote(runtime.now(), || start_usb_probe(&backoff, &wake)));
                    let result = crate::knob_ble::GattPort::open(id, &mut interrupt, wake.clone())
                        .and_then(|io| {
                            Verified::open_with(io, |session| {
                                session.await_hello_until(runtime.now() + HELLO_TIMEOUT, &mut interrupt,
                                    || { wake.wait(Duration::from_millis(100)); })
                            })
                        });
                    if arbiter.promote(|| None) || !keep_running() { continue; }
                    match result {
                        Ok(link) => {
                            status("Bluetooth knob connected.".into());
                            crate::logging::log(&format!("knob: Bluetooth HELLO after {} ms", started.elapsed().as_millis()));
                            let bluetooth_runtime = HostRuntime { keep_running: Some(&keep_running), ..runtime };
                            match run_connection(&bluetooth_runtime, link, Transport::Bluetooth, None, &snap, &rx, &on_msg,
                                                 &on_conn, &mut generation, &mut pending,
                                                 &mut || probe.promote(runtime.now(), || start_usb_probe(&backoff, &wake))) {
                                Ok(wired) => {
                                    if arbiter.promote(|| wired) { continue; }
                                    if !keep_running() { continue; }
                                    status("Bluetooth link closed.".into());
                                }
                                Err(error) => {
                                    crate::logging::log(&format!("knob: Bluetooth: {error}"));
                                    status(crate::knob_ble::short_error(&error));
                                }
                            }
                        }
                        Err(error) => {
                            crate::logging::log(&format!("knob: Bluetooth after {} ms: {error}", started.elapsed().as_millis()));
                            status(crate::knob_ble::short_error(&error));
                        }
                    }
                }
                #[cfg(not(all(windows, feature = "experimental-ble")))]
                Attempt::Bluetooth | Attempt::WaitForProbe => unreachable!(),
                Attempt::RetryLater => {}
            }
            drain(&rx);
            thread::sleep(retry_delay(runtime.now(), pending.as_ref().map(|p| p.deadline)));
        }
    });
    out
}
