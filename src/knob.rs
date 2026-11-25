// Keeps one verified knob session over USB serial or opt-in Bluetooth.
// Message rules are in docs/knob-protocol.md; the session logic is in detent::link (tested on any OS).

use detent::link::{Background, Cover, FwTimeouts, Session, Snapshot, UsbResumed};
use detent::protocol::{Msg, BLE_BACKGROUND_EDGE, COVER_CHUNK, MAX_VERSION, MEDIA_BACKGROUND_EDGE, PID, VID};
use detent::usb_discovery::{Identity as Endpoint, PortBackoff};
use detent::wake::Wake;
use std::io::{self, Read, Write};
use std::sync::mpsc::{self, Receiver, SendError, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
const RECONNECT_INTERVAL: Duration = Duration::from_secs(2);
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(60);

pub enum Out {
    Msg(Msg),
    Wired { msg: Msg, generation: u64 },
    Media { now: Msg, source: Msg, clear_lyrics: bool, cover: Option<Cover>, background: Option<Background> },
    /// A new knob firmware image and its version; `report` follows the update
    Firmware { image: Vec<u8>, version: String, generation: u64, report: Report },
}

#[derive(Clone)]
pub struct Outbox {
    tx: Sender<Out>,
    wake: Arc<Wake>,
}

impl Outbox {
    pub fn send(&self, out: Out) -> Result<(), SendError<Out>> {
        self.tx.send(out)?;
        self.wake.signal();
        Ok(())
    }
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
            | Msg::UiAccent { .. } | Msg::Lyrics { .. } | Msg::LyricsTranslated { .. } | Msg::LyricsNone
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
fn drain(rx: &Receiver<Out>) {
    while let Ok(o) = rx.try_recv() {
        if let Out::Firmware { report, .. } = o {
            report(FwEvent::Failed("the knob disconnected".into()));
        }
    }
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

fn open_wired(endpoint: &Endpoint) -> io::Result<WiredIo> {
    if let Some(addr) = endpoint.name.strip_prefix("tcp:") {
        return Ok(Box::new(open_tcp(addr)?));
    }
    let mut port = serialport::new(&endpoint.name, 115_200).timeout(Duration::from_secs(2)).open()?;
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
                crate::winutil::log(&format!("knob: {}: {error}", endpoint.name));
                backoff.failed(endpoint.name, Instant::now());
            }
        }
    }
    None
}

/// A slow or unresponsive CDC endpoint must not stop polling Bluetooth.
#[cfg(feature = "experimental-ble")]
struct UsbProbe {
    result: Option<Receiver<Option<Wired>>>,
    next: Instant,
    backoff: Arc<Mutex<PortBackoff>>,
    wake: Arc<Wake>,
}

#[cfg(feature = "experimental-ble")]
impl UsbProbe {
    fn new(backoff: Arc<Mutex<PortBackoff>>, wake: Arc<Wake>) -> Self {
        Self { result: None, next: Instant::now(), backoff, wake }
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
            let backoff = self.backoff.clone();
            let wake = self.wake.clone();
            let worker = thread::Builder::new().name("knob-usb-probe".into()).spawn(move || {
                let _ = tx.send(connect_wired(None, None, &backoff));
                wake.signal();
            });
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

fn find_ports(target: Option<&Endpoint>) -> Vec<Endpoint> {
    // For testing with tools/fake_knob.py: a virtual COM port (which has no VID/PID), or tcp:host:port
    if let Some(p) = std::env::var_os("DETENT_KNOB_PORT") {
        let name = p.to_string_lossy().into_owned();
        return target.is_none_or(|t| t.name == name).then_some(Endpoint { name, serial: None }).into_iter().collect();
    }
    serialport::available_ports().unwrap_or_default().into_iter().filter_map(|p| match p.port_type {
        serialport::SerialPortType::UsbPort(u) if u.vid == VID && u.pid == PID => {
            // The knob uses a 12-digit hex USB serial. Windows may expose only the composite
            // interface instance instead, in which case use the original COM name.
            let serial = u.serial_number
                .filter(|s| s.len() == 12 && s.bytes().all(|b| b.is_ascii_hexdigit()))
                .map(|s| s.to_ascii_uppercase());
            let endpoint = Endpoint { name: p.port_name, serial };
            target.is_none_or(|t| t.matches(&endpoint)).then_some(endpoint)
        }
        _ => None,
    }).collect()
}

#[derive(Default)]
struct Artwork {
    track_id: u32,
    background: Option<ArtImage>,
    cover: Option<ArtImage>,
}

struct ArtImage {
    art: Cover,
    next: usize,
    started: Option<Instant>,
}

impl Artwork {
    fn queue(&mut self, track_id: u32, cover: Option<Cover>, background: Option<Background>, transport: Transport) {
        if self.track_id != track_id {
            *self = Self { track_id, ..Self::default() };
        }
        if let Some((id, px)) = background.filter(|(id, _)| self.background.as_ref().is_none_or(|b| b.art.0 != *id)) {
            let (edge, pixels) = if transport == Transport::Bluetooth {
                const ROW_BYTES: usize = MEDIA_BACKGROUND_EDGE as usize * 2;
                // The image is already blurred. Sample alternate rows and columns in RGB565.
                let small: Vec<_> = px.chunks_exact(2 * ROW_BYTES).flat_map(|rows| {
                    rows[..ROW_BYTES].chunks_exact(4).flat_map(|pixels| pixels[..2].iter().copied())
                }).collect();
                (BLE_BACKGROUND_EDGE, small.into())
            } else {
                (MEDIA_BACKGROUND_EDGE, px)
            };
            self.background = Some(ArtImage::new((id, edge, edge, pixels)));
        }
        if let Some(art) = cover.filter(|(id, ..)| self.cover.as_ref().is_none_or(|c| c.art.0 != *id)) {
            self.cover = Some(ArtImage::new(art));
        }
    }

    fn pending(&mut self) -> Option<(&mut ArtImage, bool)> {
        if let Some(image) = self.background.as_mut().filter(|image| !image.done()) {
            return Some((image, true));
        }
        self.cover.as_mut().filter(|image| !image.done()).map(|image| (image, false))
    }
}

impl ArtImage {
    fn new(art: Cover) -> Self { Self { art, next: 0, started: None } }

    fn done(&self) -> bool { self.next * COVER_CHUNK >= self.art.3.len() }

    fn send_chunk<T: Read + Write>(&mut self, s: &mut Session<T>, background: bool, transport: Transport) -> io::Result<()> {
        let (art_id, w, h, pixels) = &self.art;
        let start = self.next * COVER_CHUNK;
        let data = pixels[start..(start + COVER_CHUNK).min(pixels.len())].to_vec();
        let chunk = self.next as u16;
        let chunks = pixels.len().div_ceil(COVER_CHUNK) as u16;
        let (art_id, w, h) = (*art_id, *w, *h);
        let msg = if background { Msg::MediaBackground { art_id, w, h, chunk, chunks, data } }
                  else { Msg::Cover { art_id, w, h, chunk, chunks, data } };
        let started = *self.started.get_or_insert_with(Instant::now);
        s.send(&msg)?;
        self.next += 1;
        if self.done() {
            let kind = if background { "background" } else { "cover" };
            crate::winutil::log(&format!("knob: {} {kind} {art_id:08x} {w}x{h} ({} bytes) sent in {} ms",
                transport.label(), self.art.3.len(), started.elapsed().as_millis()));
        }
        Ok(())
    }
}

fn track_id(source: Option<&Msg>) -> u32 {
    match source { Some(Msg::MediaSource { track_id, .. }) => *track_id, _ => 0 }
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
    mut artwork: Artwork,
    wake: &Wake,
) -> io::Result<Option<Wired>> {
    // The synchronous serial backend still needs bounded polling. BLE notifications
    // wake us immediately; its fallback covers silent disconnect and USB discovery.
    let poll_interval = if transport == Transport::Bluetooth { 250 } else { 40 };
    if transport == Transport::Usb { s.watch_usb_resume(); }
    let allow_art = transport == Transport::Usb || s.supports_ble_art();
    loop {
        expire_confirmation(pending);
        if let Some(wired) = promote() { return Ok(Some(wired)); }
        for m in s.poll()? {
            if transport.receives_live_message(&m) { on_msg(m); }
        }
        match rx.try_recv() {
            Ok(Out::Msg(m)) if transport.sends_live_message(&m) => s.send(&m)?,
            Ok(Out::Wired { msg, generation: target }) if transport == Transport::Usb && target == generation => s.send(&msg)?,
            Ok(Out::Media { now, source, clear_lyrics, cover, background }) => {
                s.send(&now)?;
                s.send(&source)?;
                if clear_lyrics { s.send(&Msg::LyricsNone)?; }
                if allow_art {
                    let background = background.filter(|_| transport == Transport::Bluetooth || s.supports_media_ext());
                    artwork.queue(track_id(Some(&source)), cover, background, transport);
                }
            }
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
            Ok(_) => {}
            Err(TryRecvError::Disconnected) => return Ok(None),
            Err(TryRecvError::Empty) => {
                if let Some((image, background)) = artwork.pending() {
                    image.send_chunk(s, background, transport)?;
                } else {
                    wake.wait(Duration::from_millis(poll_interval));
                }
            }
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
    wake: &Wake,
) -> io::Result<Option<Wired>> {
    let Msg::Hello { version, .. } = &link.hello else { unreachable!() };
    expire_confirmation(pending);
    if transport == Transport::Usb && pending.as_mut().is_some_and(|p| p.observe(version)) {
        let p = pending.take().unwrap();
        crate::winutil::log(&format!("knob: reboot confirmed, firmware {version}"));
        (p.report)(FwEvent::Updated);
    }
    drain(rx);
    let mut current = snap.lock().unwrap().clone();
    let mut artwork = Artwork::default();
    if transport == Transport::Bluetooth { current.time = None; }
    link.session.send_snapshot(&current)?;
    *generation = generation.wrapping_add(1);
    crate::winutil::log(&format!("knob: connected over {}", transport.label()));
    on_conn(Some(transport), *generation);
    on_msg(link.hello.clone());
    if transport == Transport::Usb || link.session.supports_ble_art() {
        artwork.queue(track_id(current.media_source.as_ref()), current.cover.take(),
            current.media_background.take().filter(|_| transport == Transport::Bluetooth || link.session.supports_media_ext()),
            transport);
    }
    let result = serve(&mut link.session, rx, on_msg, version, *generation,
                       transport, on_conn, pending, promote, artwork, wake);
    crate::winutil::log(&format!("knob: disconnected from {}", transport.label()));
    on_conn(None, *generation);
    result
}

/// Starts the link worker and reports changes to the verified transport.
pub fn start(
    snap: Arc<Mutex<Snapshot>>,
    on_msg: impl Fn(Msg) + Send + 'static,
    on_conn: impl Fn(Option<Transport>, u64) + Send + 'static,
) -> Outbox {
    let (tx, rx) = mpsc::channel();
    let wake = Arc::new(Wake::default());
    let out = Outbox { tx, wake: wake.clone() };
    thread::spawn(move || {
        let mut pending: Option<Confirmation> = None;
        let mut target = None;
        let mut replacement: Option<Wired> = None;
        let mut generation = 0u64;
        let mut reopen_wired = false;
        let backoff = Arc::new(Mutex::new(PortBackoff::default()));
        #[cfg(feature = "experimental-ble")]
        let bluetooth = std::env::var_os("DETENT_KNOB_PORT").is_none()
            && std::env::var("DETENT_KNOB_BLE").as_deref() == Ok("1");
        #[cfg(feature = "experimental-ble")]
        let bluetooth_id = std::env::var("DETENT_KNOB_BLE_ID").ok();
        #[cfg(feature = "experimental-ble")]
        let mut probe = UsbProbe::new(backoff.clone(), wake.clone());
        #[cfg(feature = "experimental-ble")]
        let mut try_bluetooth_first = false;
        loop {
            expire_confirmation(&mut pending);
            let wired = replacement.take().or_else(|| {
                // Windows can still enumerate the old COM port after a USB loss.
                // Give the paired device an immediate chance before reopening it.
                #[cfg(feature = "experimental-ble")]
                if std::mem::take(&mut try_bluetooth_first) { return None; }
                // A probe can outlive BLE. Keep its endpoint and avoid a
                // second open of the same port while it is still pending.
                #[cfg(feature = "experimental-ble")]
                if probe.result.is_some() { return probe.poll(); }
                let same_knob = std::mem::take(&mut reopen_wired) || pending.is_some();
                connect_wired(target.as_ref().filter(|_| same_knob), pending.as_ref().map(|p| p.deadline), &backoff)
            });
            if let Some(Wired { endpoint, link }) = wired {
                let result = run_connection(link, Transport::Usb, &snap, &rx, &on_msg, &on_conn,
                                            &mut generation, &mut pending, &mut || None, &wake);
                reopen_wired = result.as_ref().is_err_and(|error| {
                    error.get_ref().is_some_and(|inner| inner.is::<UsbResumed>())
                });
                if let Err(e) = result {
                    crate::winutil::log(&format!("knob: {}: {e}", endpoint.name));
                }
                target = Some(endpoint);
                if reopen_wired { continue; }
                #[cfg(feature = "experimental-ble")]
                if bluetooth && pending.is_none() {
                    try_bluetooth_first = true;
                    probe = UsbProbe::new(backoff.clone(), wake.clone());
                    continue;
                }
            } else {
                #[cfg(feature = "experimental-ble")]
                if probe.result.is_some() {
                    // A verified USB session may complete as the BLE session closes.
                    wake.wait(Duration::from_millis(250));
                    continue;
                }
                #[cfg(feature = "experimental-ble")]
                if bluetooth && pending.is_none() {
                    let started = Instant::now();
                    let mut promote = || {
                        if replacement.is_none() { replacement = probe.promote(); }
                        replacement.is_some()
                    };
                    let result = crate::knob_ble::GattPort::open(bluetooth_id.as_deref(), &mut promote, wake.clone())
                        .and_then(|io| {
                            let mut session = Session::new(io)?;
                            let hello = session.await_hello_until(Instant::now() + HELLO_TIMEOUT, &mut promote,
                                || { wake.wait(Duration::from_millis(100)); })?;
                            Ok(Verified { session, hello })
                        });
                    if replacement.is_some() { continue; }
                    match result {
                        Ok(link) => {
                            crate::winutil::log(&format!("knob: Bluetooth HELLO after {} ms", started.elapsed().as_millis()));
                            match run_connection(link, Transport::Bluetooth, &snap, &rx, &on_msg,
                                                 &on_conn, &mut generation, &mut pending,
                                                 &mut || probe.promote(), &wake) {
                                Ok(wired) => replacement = wired,
                                Err(error) => crate::winutil::log(&format!("knob: Bluetooth: {error}")),
                            }
                            if replacement.is_some() { continue; }
                        }
                        Err(error) => crate::winutil::log(&format!("knob: Bluetooth after {} ms: {error}", started.elapsed().as_millis())),
                    }
                }
            }
            drain(&rx);
            let delay = pending.as_ref().map_or(RECONNECT_INTERVAL, |p| RECONNECT_INTERVAL.min(p.deadline.saturating_duration_since(Instant::now())));
            thread::sleep(delay);
        }
    });
    out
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

    struct RecordingIo<'a> { input: &'a mut io::Cursor<Vec<u8>>, output: Arc<Mutex<Vec<u8>>> }
    impl Read for RecordingIo<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> { self.input.read(buf) }
    }
    impl Write for RecordingIo<'_> {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> { self.output.lock().unwrap().write(buf) }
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
        serve(&mut session, &rx, &|_| {}, "old", 2, Transport::Usb, &|_, _| {}, &mut None, &mut || None, Artwork::default(), &Wake::default()).unwrap();
        assert!(bytes.lock().unwrap().is_empty());
        assert!(matches!(&*result.lock().unwrap(), Some(FwEvent::Failed(reason)) if reason.contains("connection changed")));
    }

    #[test]
    fn bluetooth_snapshot_and_live_art_follow_track_metadata_and_yield_to_live_messages() {
        check_art_scheduling(Transport::Bluetooth, 60, 8);
    }

    #[test]
    fn wired_snapshot_and_live_art_follow_track_metadata_and_yield_to_live_messages() {
        check_art_scheduling(Transport::Usb, 120, 29);
    }

    #[test]
    fn artwork_deduplicates_within_a_track_and_restarts_after_track_change() {
        let mut artwork = Artwork::default();
        let cover = || Some((1, 1, 1, Arc::from([0, 0])));
        artwork.queue(1, cover(), None, Transport::Usb);
        artwork.pending().unwrap().0.next = 1;
        artwork.queue(1, cover(), None, Transport::Usb);
        assert!(artwork.pending().is_none());
        artwork.queue(2, cover(), None, Transport::Usb);
        assert_eq!(artwork.pending().unwrap().0.next, 0);
    }

    fn check_art_scheduling(transport: Transport, edge: u16, chunks: usize) {
        let volume = Msg::Volume { value: Some(48), muted: false };
        let accent = Msg::UiAccent { rgb: 0x9b7bff };
        let focus = Msg::Focus { mode: 1, label: "Browser".into() };
        let dial = Msg::DialMode { mode: 2, app: "Browser".into(), focus_id: 4 };
        let lyric = Msg::LyricsTranslated { line_id: 7, prev: "".into(), cur: "星が降る".into(),
            next: "".into(), translation: "星星落下".into() };
        let metadata = |track_id| (
            Msg::NowPlaying { playing: true, pos_ms: 0, dur_ms: 3000, title: format!("Track {track_id}"), artist: "Artist".into() },
            Msg::MediaSource { track_id, name: "Melodia".into(), can_seek: true, accent: 0, },
        );
        let (now, source) = metadata(1);
        let background = |id| Some((id, vec![42; usize::from(MEDIA_BACKGROUND_EDGE).pow(2) * 2].into()));
        let snapshot = Mutex::new(Snapshot {
            time: Some(Msg::Time { unix: 5, tz_min: 0 }), now: Some(now), media_source: Some(source),
            cover: Some((1, 1, 1, Arc::from([0, 0]))), media_background: background(1),
            ui_accent: 0x9b7bff, lyrics: lyric.clone(), focus: Some(focus.clone()), dial_mode: Some(dial.clone()),
            ..Default::default()
        });
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let mut io = ScriptedIo::with_messages(&[Msg::Hello { proto: detent::protocol::PROTO_VER,
            version: "test".into(), caps: detent::protocol::CAP_MEDIA_EXT | detent::protocol::CAP_BLE_ART | detent::protocol::CAP_DIAL_MODE }]);
        let link = Verified::open(RecordingIo { input: &mut io.0, output: bytes.clone() },
            Instant::now() + Duration::from_secs(1)).unwrap();
        let (tx, rx) = mpsc::channel();
        let mut tx = Some(tx);
        let mut switched = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        let decode = || detent::protocol::Decoder::new().push(&bytes.lock().unwrap());
        run_connection(link, transport, &snapshot, &rx, &|_| {}, &|connected, _| {
            if connected.is_some() {
                let messages = decode();
                assert!(messages.contains(&focus) && messages.contains(&dial));
                assert!(!messages.iter().any(|m| matches!(m, Msg::Cover { .. } | Msg::MediaBackground { .. })));
            }
        }, &mut 0, &mut None, &mut || {
            assert!(Instant::now() < deadline, "test did not finish its artwork");
            match decode().last() {
                Some(Msg::MediaBackground { art_id: 1, chunk: 0, .. }) if !switched => {
                    let sender = tx.as_ref().unwrap();
                    if transport == Transport::Bluetooth {
                        sender.send(Out::Msg(Msg::Time { unix: 5, tz_min: 0 })).unwrap();
                        sender.send(Out::Wired {
                            msg: Msg::WeatherLocation { lat: "1".into(), lon: "2".into() }, generation: 1,
                        }).unwrap();
                    }
                    sender.send(Out::Msg(volume.clone())).unwrap();
                    sender.send(Out::Msg(lyric.clone())).unwrap();
                    let (now, source) = metadata(2);
                    sender.send(Out::Media { now, source, clear_lyrics: true,
                        cover: Some((2, 150, 150, vec![0; 45_000].into())), background: background(2) }).unwrap();
                    switched = true;
                }
                Some(Msg::Cover { art_id: 2, chunk, chunks, .. }) if *chunk + 1 == *chunks => drop(tx.take()),
                _ => {}
            }
            None
        }, &Wake::default()).unwrap();
        let mut messages = decode();
        if transport == Transport::Usb {
            assert!(matches!(messages.remove(1), Msg::Time { .. }));
        }
        assert!(matches!(messages[0], Msg::Hello { .. }));
        assert!(matches!(messages[1], Msg::NowPlaying { .. }));
        assert!(matches!(messages[2], Msg::MediaSource { track_id: 1, .. }));
        assert_eq!(messages[3], lyric);
        assert_eq!(messages[4], accent);
        assert_eq!(messages[5], focus);
        assert_eq!(messages[6], dial);
        assert!(matches!(messages[7], Msg::MediaBackground { art_id: 1, w, h, chunk: 0, chunks: n, .. } if w == edge && h == edge && usize::from(n) == chunks));
        assert_eq!(messages[8], volume);
        assert_eq!(messages[9], lyric);
        assert!(matches!(messages[10], Msg::NowPlaying { .. }));
        assert!(matches!(messages[11], Msg::MediaSource { track_id: 2, .. }));
        assert_eq!(messages[12], Msg::LyricsNone);
        assert!(messages[13..13 + chunks].iter().all(|msg| matches!(msg, Msg::MediaBackground { art_id: 2, .. })));
        assert_eq!(messages[13 + chunks..].len(), 44);
        assert!(messages[13 + chunks..].iter().all(|msg| matches!(msg, Msg::Cover { art_id: 2, .. })));
    }

    #[test]
    fn wired_resume_requires_a_new_verified_session() {
        let hello = Msg::Hello {
            proto: detent::protocol::PROTO_VER,
            version: "test".into(),
            caps: detent::protocol::CAP_USB_RESUME,
        };
        let io = ScriptedIo::with_messages(&[hello.clone(), hello]);
        let mut link = Verified::open(io, Instant::now() + Duration::from_secs(1)).unwrap();
        let (_tx, rx) = mpsc::channel();
        let error = serve(&mut link.session, &rx, &|_| {}, "test", 1, Transport::Usb,
                          &|_, _| {}, &mut None, &mut || None, Artwork::default(), &Wake::default())
            .err().expect("the resumed wired session must reopen");
        assert!(error.get_ref().is_some_and(|inner| inner.is::<UsbResumed>()));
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
              Transport::Bluetooth, &|_, _| {}, &mut None, &mut || None, Artwork::default(), &Wake::default()).unwrap();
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
        let mut probe = UsbProbe::new(Arc::new(Mutex::new(PortBackoff::default())), Arc::new(Wake::default()));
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
