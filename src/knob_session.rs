//! Transport-independent session dispatch, firmware confirmation, and artwork scheduling.

use crate::fw::{app_info, AppInfo};
use crate::link::{Background, Cover, FwTimeouts, Session, Snapshot};
use crate::protocol::{Msg, BACKLIGHT_REQUEST, BLE_BACKGROUND_EDGE, CAP_FW_BUILD_DIGEST, COVER_CHUNK, MAX_VERSION, MEDIA_BACKGROUND_EDGE};
use crate::setup::{SetupKind, SetupReply, SetupResult};
use crate::usb_discovery::Serial;
use crate::wake::Wake;
use std::io::{self, Read, Write};
use std::sync::mpsc::{self, Receiver, SendError, Sender, TryRecvError};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

const CONFIRM_TIMEOUT: Duration = Duration::from_secs(60);

/// Supplies time and the backend's wait for outbound work.
pub trait Runtime {
    fn now(&self) -> Instant;
    fn keep_running(&self) -> bool { true }
    fn usb_identity_current(&self) -> bool;
    fn receive(&self, rx: &Receiver<Out>, transport: Transport, art_pending: bool) -> Result<Out, TryRecvError>;
    fn log(&self, message: &str);
}

pub enum Out {
    Msg(Msg),
    Setup { msg: Msg, generation: u64, report: SetupReport },
    Media { now: Msg, source: Msg, clear_lyrics: bool, cover: Option<Cover>, background: Option<Background> },
    NowPlaying(Arc<Mutex<Option<Msg>>>),
    /// A new knob firmware image; `report` follows the update
    Firmware { image: Vec<u8>, generation: u64, report: Report },
}

#[derive(Clone)]
pub struct Outbox {
    state: Arc<Mutex<Outbound>>,
    wake: Arc<Wake>,
}

struct Outbound {
    tx: Sender<Out>,
    now_playing: Option<(u32, Weak<Mutex<Option<Msg>>>)>,
}

impl Outbox {
    pub fn new(wake: Arc<Wake>) -> (Self, Receiver<Out>) {
        let (tx, rx) = mpsc::channel();
        (Self { state: Arc::new(Mutex::new(Outbound { tx, now_playing: None })), wake }, rx)
    }

    pub fn send(&self, out: Out) -> Result<(), SendError<Out>> {
        let mut state = self.state.lock().unwrap();
        // Keep control messages, track transitions and artwork changes in order.
        state.now_playing = None;
        state.tx.send(out)?;
        self.wake.signal();
        Ok(())
    }

    pub fn send_now_playing(&self, track_id: u32, now: Msg) {
        let mut state = self.state.lock().unwrap();
        if let Some(slot) = state.now_playing.as_ref().filter(|(id, _)| *id == track_id).and_then(|(_, slot)| slot.upgrade()) {
            let mut pending = slot.lock().unwrap();
            if pending.is_some() {
                *pending = Some(now);
                return;
            }
        }
        let slot = Arc::new(Mutex::new(Some(now)));
        state.now_playing = Some((track_id, Arc::downgrade(&slot)));
        if state.tx.send(Out::NowPlaying(slot)).is_ok() { self.wake.signal(); }
    }
}

type SetupReport = Box<dyn FnOnce(SetupResult) + Send>;

#[derive(Debug)]
pub struct SetupTimedOut;

impl std::fmt::Display for SetupTimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("USB setup reply timed out")
    }
}

impl std::error::Error for SetupTimedOut {}

struct PendingSetup(SetupReply, Option<SetupReport>);

impl PendingSetup {
    fn finish(mut self, result: SetupResult) {
        if let Some(report) = self.1.take() { report(result); }
    }
}

impl Drop for PendingSetup {
    fn drop(&mut self) {
        if let Some(report) = self.1.take() { report(SetupResult::Disconnected); }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transport {
    Usb,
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
            | Msg::Focus { .. } | Msg::DialMode { .. } | Msg::Volume { .. } | Msg::LampState { .. })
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
    BuildConfirmed,
    RolledBack(String),
    Unconfirmed(String),
    Failed(String),
}

type Report = Box<dyn Fn(FwEvent) + Send>;

pub struct Confirmation {
    report: Report,
    serial: Serial,
    previous: String,
    expected: AppInfo,
    last_seen: Option<(String, BuildCheck)>,
    pub deadline: Instant,
}

#[derive(Debug)]
enum BuildCheck {
    Version,
    DigestPending(u32),
    DigestMismatch,
    DigestUnavailable,
}

impl Confirmation {
    fn after_transfer(
        report: Report, serial: Option<&Serial>, previous: &str, expected: AppInfo, now: Instant, acknowledged: bool,
    ) -> Option<Self> {
        let Some(serial) = serial else {
            let result = if acknowledged { "The knob acknowledged the transfer" } else { "The final transfer reply was lost" };
            report(FwEvent::Unconfirmed(format!("{result}, but Windows did not provide a stable USB serial.")));
            return None;
        };
        report(FwEvent::Rebooting { acknowledged });
        Some(Self { report, serial: serial.clone(), previous: previous.into(), expected,
            last_seen: None, deadline: now + CONFIRM_TIMEOUT })
    }

    fn is_same_knob(&self, transport: Transport, serial: Option<&Serial>) -> bool {
        transport == Transport::Usb && serial == Some(&self.serial)
    }

    fn observe_version(&mut self, version: &str) -> bool {
        self.last_seen = Some((version.into(), BuildCheck::Version));
        let expected = &self.expected.version;
        expected.len() <= MAX_VERSION && self.previous != *expected && version == expected
    }

    fn observe_digest(&mut self, request_id: u32, elf_sha256: &[u8; 32]) -> bool {
        let Some((_, check @ BuildCheck::DigestPending(_))) = &mut self.last_seen else { return false; };
        if !matches!(check, BuildCheck::DigestPending(id) if *id == request_id) { return false; }
        if *elf_sha256 == [0; 32] || self.expected.elf_sha256 == [0; 32] {
            *check = BuildCheck::DigestUnavailable;
        } else if *elf_sha256 == self.expected.elf_sha256 {
            return true;
        } else {
            *check = BuildCheck::DigestMismatch;
        }
        false
    }

    fn expire(&self) -> FwEvent {
        let expected = &self.expected.version;
        match &self.last_seen {
            Some((_, BuildCheck::DigestPending(_))) => FwEvent::Unconfirmed("the knob did not reply with its build digest".into()),
            Some((_, BuildCheck::DigestUnavailable)) => FwEvent::Unconfirmed("the image or knob reported an empty build digest".into()),
            Some((version, BuildCheck::DigestMismatch)) if self.previous != *expected && version == &self.previous && !version.is_empty() => {
                FwEvent::RolledBack(version.clone())
            }
            Some((version, BuildCheck::DigestMismatch)) => {
                FwEvent::Unconfirmed(format!("the running build digest differs from the selected image ({version})"))
            }
            Some((_, BuildCheck::Version)) if expected.len() > MAX_VERSION => {
                FwEvent::Unconfirmed(format!("image version {expected} exceeds HELLO's {MAX_VERSION}-byte limit; full build identity cannot be checked"))
            }
            Some((version, BuildCheck::Version)) if self.previous == *expected && version == expected => {
                FwEvent::Unconfirmed(format!("both builds report {version}"))
            }
            Some((version, BuildCheck::Version)) if !version.is_empty() && version == &self.previous => FwEvent::RolledBack(version.clone()),
            Some((version, BuildCheck::Version)) if !version.is_empty() => FwEvent::Unconfirmed(format!("the knob reported {version}")),
            _ => FwEvent::Unconfirmed("no compatible firmware version received from the original USB knob".into()),
        }
    }
}

pub fn expire_confirmation(runtime: &impl Runtime, pending: &mut Option<Confirmation>) {
    if pending.as_ref().is_some_and(|p| runtime.now() >= p.deadline) {
        let p = pending.take().unwrap();
        runtime.log(&format!("knob: confirmation timed out, expected {}, last observation {:?}", p.expected.version, p.last_seen));
        (p.report)(p.expire());
    }
}

pub fn drain(rx: &Receiver<Out>) {
    while let Ok(o) = rx.try_recv() {
        match o {
            Out::Firmware { report, .. } => report(FwEvent::Failed("the knob disconnected".into())),
            Out::Setup { report, .. } => report(SetupResult::Disconnected),
            _ => {}
        }
    }
}

pub struct Verified<T: Read + Write> {
    session: Session<T>,
    hello: Msg,
}

impl<T: Read + Write> Verified<T> {
    pub fn open(io: T, deadline: Instant) -> io::Result<Self> {
        Self::open_with(io, |session| session.await_hello(deadline))
    }

    pub fn open_with(io: T, handshake: impl FnOnce(&mut Session<T>) -> io::Result<Msg>) -> io::Result<Self> {
        let mut session = Session::new(io)?;
        let hello = handshake(&mut session)?;
        Ok(Self { session, hello })
    }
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

    fn send_chunk<T: Read + Write>(
        &mut self, runtime: &impl Runtime, s: &mut Session<T>, background: bool, transport: Transport,
    ) -> io::Result<()> {
        let (art_id, w, h, pixels) = &self.art;
        let start = self.next * COVER_CHUNK;
        let data = pixels[start..(start + COVER_CHUNK).min(pixels.len())].to_vec();
        let chunk = self.next as u16;
        let chunks = pixels.len().div_ceil(COVER_CHUNK) as u16;
        let (art_id, w, h) = (*art_id, *w, *h);
        let msg = if background { Msg::MediaBackground { art_id, w, h, chunk, chunks, data } }
                  else { Msg::Cover { art_id, w, h, chunk, chunks, data } };
        let started = *self.started.get_or_insert_with(|| runtime.now());
        s.send(&msg)?;
        self.next += 1;
        if self.done() {
            let kind = if background { "background" } else { "cover" };
            runtime.log(&format!("knob: {} {kind} {art_id:08x} {w}x{h} ({} bytes) sent in {} ms",
                transport.label(), self.art.3.len(), runtime.now().saturating_duration_since(started).as_millis()));
        }
        Ok(())
    }
}

fn track_id(source: Option<&Msg>) -> u32 {
    match source { Some(Msg::MediaSource { track_id, .. }) => *track_id, _ => 0 }
}

fn serve<T: Read + Write, W>(
    runtime: &impl Runtime,
    s: &mut Session<T>,
    rx: &Receiver<Out>,
    on_msg: &impl Fn(Msg),
    version_before: &str,
    generation: u64,
    transport: Transport,
    serial: Option<&Serial>,
    on_conn: &impl Fn(Option<Transport>, u64),
    pending: &mut Option<Confirmation>,
    promote: &mut impl FnMut() -> Option<W>,
    mut artwork: Artwork,
) -> io::Result<Option<W>> {
    if transport == Transport::Usb { s.watch_usb_resume(); }
    let allow_art = transport == Transport::Usb || s.supports_ble_art();
    let mut setup: Option<PendingSetup> = None;
    loop {
        if !runtime.keep_running() { return Ok(None); }
        expire_confirmation(runtime, pending);
        if let Some(wired) = promote() { return Ok(Some(wired)); }
        if setup.as_ref().is_some_and(|p| p.0.expired(runtime.now())) {
            setup.take().unwrap().finish(SetupResult::TimedOut);
            // Firmware LOGs have no request ID. Reopen before allowing a retry.
            return Err(io::Error::new(io::ErrorKind::TimedOut, SetupTimedOut));
        }
        for m in s.poll()? {
            if let Msg::FwBuildDigest { request_id, elf_sha256 } = m {
                expire_confirmation(runtime, pending);
                if pending.as_mut().is_some_and(|p| {
                    p.is_same_knob(transport, serial) && runtime.usb_identity_current() && p.observe_digest(request_id, &elf_sha256)
                }) {
                    let p = pending.take().unwrap();
                    runtime.log(&format!("knob: reboot confirmed, build digest matches {}", p.expected.version));
                    (p.report)(FwEvent::BuildConfirmed);
                }
                continue;
            }
            if let Some(result) = setup.as_ref().and_then(|p| p.0.observe(&m)) {
                setup.take().unwrap().finish(result);
            }
            if matches!(m, Msg::LampState { changed, .. } if changed & BACKLIGHT_REQUEST != 0)
                && (!s.supports_backlight_control() || m.backlight_request().is_none()) {
                continue;
            }
            if transport.receives_live_message(&m) { on_msg(m); }
        }
        let out = runtime.receive(rx, transport, artwork.pending().is_some());
        let send_art = matches!(out, Ok(Out::NowPlaying(_)) | Err(TryRecvError::Empty));
        match out {
            Ok(Out::Msg(m)) if transport.sends_live_message(&m) => s.send(&m)?,
            Ok(Out::Setup { msg, generation: target, report }) => {
                let Some(kind) = SetupKind::of(&msg).filter(|_| transport == Transport::Usb && target == generation) else {
                    report(SetupResult::Disconnected);
                    continue;
                };
                if setup.is_some() {
                    report(SetupResult::Busy);
                    continue;
                }
                setup = Some(PendingSetup(SetupReply::new(kind, runtime.now()), Some(report)));
                s.send(&msg)?;
            }
            Ok(Out::Media { now, source, clear_lyrics, cover, background }) => {
                s.send(&now)?;
                s.send(&source)?;
                if clear_lyrics { s.send(&Msg::LyricsNone)?; }
                if allow_art {
                    let background = background.filter(|_| transport == Transport::Bluetooth || s.supports_media_ext());
                    artwork.queue(track_id(Some(&source)), cover, background, transport);
                }
            }
            Ok(Out::NowPlaying(slot)) => {
                let now = slot.lock().unwrap().take();
                if let Some(now) = now { s.send(&now)?; }
            }
            Ok(Out::Firmware { image, generation: requested, report }) => {
                if setup.is_some() {
                    report(FwEvent::Failed("wait for the USB setup to finish".into()));
                    continue;
                }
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
                let info = match app_info(&image) {
                    Ok(info) => info,
                    Err(error) => {
                        report(FwEvent::Failed(error));
                        continue;
                    }
                };
                if serial.is_some() && !runtime.usb_identity_current() {
                    report(FwEvent::Failed("the USB knob identity changed; reconnect the knob and select the image again".into()));
                    return Err(io::Error::new(io::ErrorKind::NotConnected, "USB device mapping changed before firmware transfer"));
                }
                runtime.log(&format!("knob: updating firmware to {} ({} bytes)", info.version, image.len()));
                on_conn(None, generation);
                report(FwEvent::Preparing);
                let transfer = s.update_firmware(
                    &image, FwTimeouts::default(), &mut |a, b| report(FwEvent::Progress(a, b)),
                    &mut |m| on_msg(m),
                    &mut |phase, elapsed| runtime.log(&format!("knob: {phase} after {} ms", elapsed.as_millis())),
                );
                if let Err(e) = &transfer {
                    runtime.log(&format!("knob: firmware transfer: {}", e.text));
                }
                match transfer {
                    Err(e) if !e.unconfirmed => report(FwEvent::Failed(e.text)),
                    result => *pending = Confirmation::after_transfer(report, serial, version_before, info, runtime.now(), result.is_ok()),
                }
                return Ok(None);
            }
            Ok(_) | Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => return Ok(None),
        }
        if send_art {
            if let Some((image, background)) = artwork.pending() {
                image.send_chunk(runtime, s, background, transport)?;
            }
        }
    }
}

pub fn run_connection<T: Read + Write, W>(
    runtime: &impl Runtime,
    mut link: Verified<T>,
    transport: Transport,
    serial: Option<&Serial>,
    snap: &Mutex<Snapshot>,
    rx: &Receiver<Out>,
    on_msg: &impl Fn(Msg),
    on_conn: &impl Fn(Option<Transport>, u64),
    generation: &mut u64,
    pending: &mut Option<Confirmation>,
    promote: &mut impl FnMut() -> Option<W>,
) -> io::Result<Option<W>> {
    let Msg::Hello { version, caps, .. } = &link.hello else { unreachable!() };
    drain(rx);
    let mut current = snap.lock().unwrap().clone();
    let mut artwork = Artwork::default();
    if transport == Transport::Bluetooth { current.time = None; }
    *generation = generation.wrapping_add(1);
    expire_confirmation(runtime, pending);
    if let Some(p) = pending.as_mut().filter(|p| p.is_same_knob(transport, serial) && runtime.usb_identity_current()) {
        if caps & CAP_FW_BUILD_DIGEST != 0 {
            // Tie the reply to this USB session, including when the port reopens before reboot.
            let request_id = *generation as u32;
            p.last_seen = Some((version.clone(), BuildCheck::DigestPending(request_id)));
            link.session.send(&Msg::FwGetBuildDigest { request_id })?;
        } else if p.observe_version(version) {
            let p = pending.take().unwrap();
            runtime.log(&format!("knob: reboot confirmed by version, firmware {version}"));
            (p.report)(FwEvent::Updated);
        }
    }
    link.session.send_snapshot(&current)?;
    runtime.log(&format!("knob: connected over {}", transport.label()));
    on_conn(Some(transport), *generation);
    on_msg(link.hello.clone());
    if transport == Transport::Usb || link.session.supports_ble_art() {
        artwork.queue(track_id(current.media_source.as_ref()), current.cover.take(),
            current.media_background.take().filter(|_| transport == Transport::Bluetooth || link.session.supports_media_ext()),
            transport);
    }
    let result = serve(runtime, &mut link.session, rx, on_msg, version, *generation,
                       transport, serial, on_conn, pending, promote, artwork);
    runtime.log(&format!("knob: disconnected from {}", transport.label()));
    on_conn(None, *generation);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use crate::link::UsbResumed;
    use std::sync::{mpsc, Arc};

    struct TestRuntime {
        now: Cell<Instant>,
        log: RefCell<Vec<String>>,
        valid_identity_checks: Cell<usize>,
    }

    impl TestRuntime {
        fn new() -> Self {
            Self { now: Cell::new(Instant::now()), log: RefCell::new(Vec::new()), valid_identity_checks: Cell::new(usize::MAX) }
        }

        fn advance(&self, duration: Duration) {
            self.now.set(self.now.get() + duration);
        }
    }

    impl Runtime for TestRuntime {
        fn now(&self) -> Instant { self.now.get() }

        fn usb_identity_current(&self) -> bool {
            let checks = self.valid_identity_checks.get();
            self.valid_identity_checks.set(checks.saturating_sub(1));
            checks > 0
        }

        fn receive(&self, rx: &Receiver<Out>, _: Transport, _: bool) -> Result<Out, TryRecvError> {
            rx.try_recv()
        }

        fn log(&self, message: &str) {
            self.log.borrow_mut().push(message.into());
        }
    }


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

    struct RecordingIo<'a> { input: &'a mut dyn Read, output: Arc<Mutex<Vec<u8>>> }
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
            Self(io::Cursor::new(messages.iter().flat_map(crate::protocol::encode).collect()))
        }
    }

    fn confirmation(previous: &str, expected: &str) -> Confirmation {
        Confirmation {
            report: Box::new(|_| {}),
            serial: Serial::parse("00112233aabb").unwrap(),
            previous: previous.into(),
            expected: app_info(&crate::fw::fake_image(expected, "knob_v0", 1024)).unwrap(),
            last_seen: None,
            deadline: Instant::now() + CONFIRM_TIMEOUT,
        }
    }

    #[test]
    fn usb_setup_reports_stale_timeout_and_disconnect_once() {
        for (target, timeout, expected) in [
            (1, false, SetupResult::Disconnected),
            (2, false, SetupResult::Disconnected),
            (2, true, SetupResult::TimedOut),
        ] {
            let runtime = TestRuntime::new();
            let bytes = Arc::new(Mutex::new(Vec::new()));
            let mut session = Session::new(MemoryIo(bytes.clone())).unwrap();
            let (tx, rx) = mpsc::channel();
            let tx = RefCell::new(Some(tx));
            let (reported, result) = mpsc::channel();
            let msg = Msg::WeatherLocation { lat: "1".into(), lon: "2".into() };
            tx.borrow().as_ref().unwrap().send(Out::Setup {
                msg: msg.clone(), generation: target, report: Box::new(move |r| reported.send(r).unwrap()),
            }).unwrap();
            let mut iteration = 0;
            let exit = serve::<_, ()>(&runtime, &mut session, &rx, &|_| {}, "test", 2,
                Transport::Usb, None, &|_, _| {}, &mut None, &mut || {
                    iteration += 1;
                    if iteration == 2 {
                        if timeout { runtime.advance(Duration::from_secs(5)); }
                        tx.borrow_mut().take();
                    }
                    None
                }, Artwork::default());
            assert_eq!(exit.is_err(), timeout);
            assert_eq!(result.try_iter().collect::<Vec<_>>(), [expected]);
            let sent = crate::protocol::Decoder::new().push(&bytes.lock().unwrap());
            assert_eq!(sent.contains(&msg), target == 2);
        }
    }

    #[test]
    fn transfer_completion_waits_for_a_different_matching_boot_version() {
        let mut pending = confirmation("255dddd", "new-build");
        assert!(matches!(pending.expire(), FwEvent::Unconfirmed(_)));
        assert!(!pending.observe_version("255dddd"));
        assert!(matches!(pending.expire(), FwEvent::RolledBack(v) if v == "255dddd"));
        assert!(!pending.observe_version("other-build"));
        assert!(matches!(pending.expire(), FwEvent::Unconfirmed(_)));
        assert!(pending.observe_version("new-build"));
    }

    #[test]
    fn reinstalling_an_identically_named_build_cannot_prove_success() {
        let mut pending = confirmation("same-name", "same-name");
        assert!(!pending.observe_version("same-name"));
        assert!(matches!(pending.expire(), FwEvent::Unconfirmed(reason) if reason.contains("both builds")));
    }

    #[test]
    fn long_build_versions_cannot_be_confirmed_from_a_shared_wire_prefix() {
        let prefix = "123456789012345";
        let mut pending = confirmation(prefix, "123456789012345-build-b");
        assert!(!pending.observe_version(prefix));
        assert!(matches!(pending.expire(), FwEvent::Unconfirmed(reason) if reason.contains("full build identity")));
    }

    fn check_reconnect(
        pending: Confirmation, transport: Transport, version: &str, caps: u32, replies: &[Msg],
    ) -> (Vec<FwEvent>, Vec<Msg>) {
        check_reconnect_with_serial(pending, transport, Serial::parse("00112233aabb").as_ref(), version, caps, replies)
    }

    fn check_reconnect_with_serial(
        pending: Confirmation, transport: Transport, serial: Option<&Serial>, version: &str, caps: u32, replies: &[Msg],
    ) -> (Vec<FwEvent>, Vec<Msg>) {
        check_reconnect_with_runtime(&TestRuntime::new(), pending, transport, serial, version, caps, replies)
    }

    fn check_reconnect_with_runtime(
        runtime: &TestRuntime, mut pending: Confirmation, transport: Transport, serial: Option<&Serial>,
        version: &str, caps: u32, replies: &[Msg],
    ) -> (Vec<FwEvent>, Vec<Msg>) {
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let mut messages = vec![Msg::Hello { proto: crate::protocol::PROTO_VER, version: version.into(), caps }];
        messages.extend_from_slice(replies);
        let mut io = ScriptedIo::with_messages(&messages);
        let link = Verified::open(RecordingIo { input: &mut io.0, output: bytes.clone() },
            Instant::now() + Duration::from_secs(1)).unwrap();
        let (tx, rx) = mpsc::channel();
        drop(tx);
        let (report, events) = mpsc::channel();
        pending.report = Box::new(move |event| report.send(event).unwrap());
        pending.deadline = runtime.now() + CONFIRM_TIMEOUT;
        let mut pending = Some(pending);
        run_connection::<_, ()>(runtime, link, transport, serial, &Mutex::new(Snapshot::default()),
            &rx, &|_| {}, &|_, _| {}, &mut 1, &mut pending, &mut || None).unwrap();
        runtime.advance(CONFIRM_TIMEOUT);
        expire_confirmation(runtime, &mut pending);
        let sent = crate::protocol::Decoder::new().push(&bytes.lock().unwrap());
        (events.try_iter().collect(), sent)
    }

    #[test]
    fn usb_reconnect_confirms_the_digest_even_for_a_shared_or_truncated_version() {
        for (version, expected) in [("same", "same"), ("123456789012345", "123456789012345-build-b")] {
            let pending = confirmation(version, expected);
            let reply = Msg::FwBuildDigest { request_id: 2, elf_sha256: pending.expected.elf_sha256 };
            let (events, sent) = check_reconnect(pending, Transport::Usb, version, CAP_FW_BUILD_DIGEST, &[reply]);
            assert!(matches!(events.as_slice(), [FwEvent::BuildConfirmed]));
            assert!(matches!(sent[0], Msg::Hello { caps, .. } if caps & CAP_FW_BUILD_DIGEST != 0));
            assert!(sent.contains(&Msg::FwGetBuildDigest { request_id: 2 }));
        }
    }

    #[test]
    fn ota_checks_known_usb_identity_before_sending_fw_begin() {
        struct DisconnectAfterPoll(bool);
        impl Read for DisconnectAfterPoll {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                let kind = if std::mem::replace(&mut self.0, true) {
                    io::ErrorKind::NotConnected
                } else {
                    io::ErrorKind::TimedOut
                };
                Err(kind.into())
            }
        }

        let serial = Serial::parse("00112233aabb").unwrap();
        for (identity, checks, begins) in [(Some(&serial), 0, false), (Some(&serial), 1, true), (None, 0, true)] {
            let runtime = TestRuntime::new();
            runtime.valid_identity_checks.set(checks);
            let bytes = Arc::new(Mutex::new(Vec::new()));
            let mut input = DisconnectAfterPoll(false);
            let mut session = Session::new(RecordingIo { input: &mut input, output: bytes.clone() }).unwrap();
            let (tx, rx) = mpsc::channel();
            let (report, events) = mpsc::channel();
            tx.send(Out::Firmware {
                image: crate::fw::fake_image("new", "knob_v0", 1024), generation: 1,
                report: Box::new(move |event| report.send(event).unwrap()),
            }).unwrap();
            let result = serve::<_, ()>(&runtime, &mut session, &rx, &|_| {}, "old", 1, Transport::Usb, identity,
                &|_, _| {}, &mut None, &mut || None, Artwork::default());
            let sent = crate::protocol::Decoder::new().push(&bytes.lock().unwrap());
            assert_eq!(sent.iter().any(|msg| matches!(msg, Msg::FwBegin { .. })), begins);
            let events: Vec<_> = events.try_iter().collect();
            if begins {
                assert!(matches!(events.as_slice(), [FwEvent::Preparing, FwEvent::Failed(_)]));
            } else {
                assert_eq!(result.unwrap_err().kind(), io::ErrorKind::NotConnected);
                assert!(matches!(events.as_slice(), [FwEvent::Failed(reason)] if reason.contains("reconnect")));
            }
        }
    }

    #[test]
    fn ota_rechecks_a_stale_com_mapping_before_confirming_version_or_digest() {
        let serial = Serial::parse("00112233aabb").unwrap();
        let request = Msg::FwGetBuildDigest { request_id: 2 };
        for (caps, valid_checks) in [(0, 0), (CAP_FW_BUILD_DIGEST, 0), (CAP_FW_BUILD_DIGEST, 1)] {
            let runtime = TestRuntime::new();
            runtime.valid_identity_checks.set(valid_checks);
            let pending = confirmation("old", "new");
            let reply = Msg::FwBuildDigest { request_id: 2, elf_sha256: pending.expected.elf_sha256 };
            let (events, sent) = check_reconnect_with_runtime(&runtime, pending, Transport::Usb, Some(&serial), "new", caps, &[reply]);
            assert!(matches!(events.as_slice(), [FwEvent::Unconfirmed(_)]));
            assert_eq!(sent.contains(&request), valid_checks == 1);
        }
    }

    #[test]
    fn ota_cannot_confirm_a_reused_port_or_an_update_started_without_a_serial() {
        let other = Serial::parse("00112233AABC").unwrap();
        for serial in [None, Some(&other)] {
            for caps in [0, CAP_FW_BUILD_DIGEST] {
                let mut pending = confirmation("old", "new");
                let reply = Msg::FwBuildDigest { request_id: 2, elf_sha256: pending.expected.elf_sha256 };
                pending.last_seen = Some(("new".into(), BuildCheck::DigestPending(2)));
                let (events, sent) = check_reconnect_with_serial(pending, Transport::Usb, serial, "new", caps, &[reply]);
                assert!(matches!(events.as_slice(), [FwEvent::Unconfirmed(_)]));
                assert!(!sent.iter().any(|msg| matches!(msg, Msg::FwGetBuildDigest { .. })));
            }
        }
        let (report, events) = mpsc::channel();
        let pending = Confirmation::after_transfer(Box::new(move |event| report.send(event).unwrap()), None,
            "old", confirmation("old", "new").expected, Instant::now(), true);
        assert!(pending.is_none());
        assert!(matches!(events.try_recv().unwrap(), FwEvent::Unconfirmed(reason) if reason.contains("stable USB serial")));
    }

    #[test]
    fn capable_usb_knob_cannot_confirm_by_version_when_digest_is_wrong_or_missing() {
        let pending = || confirmation("old", "new");
        let expected = pending().expected.elf_sha256;
        let mut other_build = expected;
        other_build[31] ^= 1;
        for (replies, reason) in [
            (vec![Msg::FwBuildDigest { request_id: 2, elf_sha256: other_build }], "differs"),
            (vec![Msg::FwBuildDigest { request_id: 2, elf_sha256: [0; 32] }], "empty"),
            (vec![Msg::FwBuildDigest { request_id: 1, elf_sha256: expected }], "did not reply"),
            (vec![], "did not reply"),
        ] {
            let (events, _) = check_reconnect(pending(), Transport::Usb, "new", CAP_FW_BUILD_DIGEST, &replies);
            assert!(matches!(events.as_slice(), [FwEvent::Unconfirmed(text)] if text.contains(reason)));
        }

        let mut no_image_digest = pending();
        no_image_digest.expected.elf_sha256 = [0; 32];
        let reply = Msg::FwBuildDigest { request_id: 2, elf_sha256: expected };
        let (events, _) = check_reconnect(no_image_digest, Transport::Usb, "new", CAP_FW_BUILD_DIGEST, &[reply]);
        assert!(matches!(events.as_slice(), [FwEvent::Unconfirmed(text)] if text.contains("empty")));
    }

    #[test]
    fn usb_reconnect_with_old_version_and_different_digest_reports_possible_rollback() {
        let pending = confirmation("old", "new");
        let mut elf_sha256 = pending.expected.elf_sha256;
        elf_sha256[0] ^= 1;
        let reply = Msg::FwBuildDigest { request_id: 2, elf_sha256 };
        let (events, _) = check_reconnect(pending, Transport::Usb, "old", CAP_FW_BUILD_DIGEST, &[reply]);
        assert!(matches!(events.as_slice(), [FwEvent::RolledBack(version)] if version == "old"));
    }

    #[test]
    fn digest_request_is_gated_by_usb_and_the_reconnected_knobs_capability() {
        for (transport, caps) in [(Transport::Usb, 0), (Transport::Bluetooth, CAP_FW_BUILD_DIGEST)] {
            let pending = confirmation("old", "new");
            let reply = Msg::FwBuildDigest { request_id: 2, elf_sha256: pending.expected.elf_sha256 };
            let (events, sent) = check_reconnect(pending, transport, "new", caps, &[reply]);
            assert!(!sent.iter().any(|msg| matches!(msg, Msg::FwGetBuildDigest { .. })));
            if transport == Transport::Usb {
                assert!(matches!(events.as_slice(), [FwEvent::Updated]));
            } else {
                assert!(matches!(events.as_slice(), [FwEvent::Unconfirmed(_)]));
            }
        }
    }

    #[test]
    fn stale_picker_request_never_reaches_another_verified_session() {
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let io = MemoryIo(bytes.clone());
        let mut session = Session::new(io).unwrap();
        bytes.lock().unwrap().clear(); // Disregard Detent's initial HELLO.
        let (tx, rx) = mpsc::channel();
        let result = Arc::new(Mutex::new(None));
        let reported = result.clone();
        tx.send(Out::Firmware { image: vec![], generation: 1,
            report: Box::new(move |event| *reported.lock().unwrap() = Some(event)) }).unwrap();
        drop(tx);
        serve::<_, ()>(&TestRuntime::new(), &mut session, &rx, &|_| {}, "old", 2, Transport::Usb, None, &|_, _| {}, &mut None, &mut || None, Artwork::default()).unwrap();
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
        let pixels: Arc<[u8]> = (0..45_000).map(|i| (i * 7 % 251) as u8).collect();
        let background = |id| Some((id, vec![42; usize::from(MEDIA_BACKGROUND_EDGE).pow(2) * 2].into()));
        let snapshot = Mutex::new(Snapshot {
            time: Some(Msg::Time { unix: 5, tz_min: 0 }), now: Some(now), media_source: Some(source),
            cover: Some((1, 1, 1, Arc::from([0, 0]))), media_background: background(1),
            ui_accent: 0x9b7bff, lyrics: lyric.clone(), focus: Some(focus.clone()), dial_mode: Some(dial.clone()),
            ..Default::default()
        });
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let mut io = ScriptedIo::with_messages(&[Msg::Hello { proto: crate::protocol::PROTO_VER,
            version: "test".into(), caps: crate::protocol::CAP_MEDIA_EXT | crate::protocol::CAP_BLE_ART | crate::protocol::CAP_DIAL_MODE }]);
        let link = Verified::open(RecordingIo { input: &mut io.0, output: bytes.clone() },
            Instant::now() + Duration::from_secs(1)).unwrap();
        let (tx, rx) = mpsc::channel();
        let mut tx = Some(tx);
        let mut switched = false;
        let mut remaining_polls = 150;
        let decode = || crate::protocol::Decoder::new().push(&bytes.lock().unwrap());
        let mut decoder = crate::protocol::Decoder::new();
        let mut offset = 0;
        run_connection::<_, ()>(&TestRuntime::new(), link, transport, None, &snapshot, &rx, &|_| {}, &|connected, _| {
            if connected.is_some() {
                let messages = decode();
                assert!(messages.contains(&focus) && messages.contains(&dial));
                assert!(!messages.iter().any(|m| matches!(m, Msg::Cover { .. } | Msg::MediaBackground { .. })));
            }
        }, &mut 0, &mut None, &mut || {
            remaining_polls -= 1;
            assert!(remaining_polls > 0, "test did not finish its artwork");
            let appended = {
                let recording = bytes.lock().unwrap();
                let decoded = decoder.push(&recording[offset..]);
                offset = recording.len();
                decoded
            };
            match appended.last() {
                Some(Msg::MediaBackground { art_id: 1, chunk: 0, .. }) if !switched => {
                    let sender = tx.as_ref().unwrap();
                    if transport == Transport::Bluetooth {
                        sender.send(Out::Msg(Msg::Time { unix: 5, tz_min: 0 })).unwrap();
                        sender.send(Out::Setup {
                            msg: Msg::WeatherLocation { lat: "1".into(), lon: "2".into() }, generation: 1,
                            report: Box::new(|result| assert_eq!(result, SetupResult::Disconnected)),
                        }).unwrap();
                    }
                    sender.send(Out::Msg(volume.clone())).unwrap();
                    sender.send(Out::Msg(lyric.clone())).unwrap();
                    let (now, source) = metadata(2);
                    sender.send(Out::Media { now, source, clear_lyrics: true,
                        cover: Some((2, 150, 150, pixels.clone())), background: background(2) }).unwrap();
                    switched = true;
                }
                Some(Msg::Cover { art_id: 2, chunk, chunks, .. }) if *chunk + 1 == *chunks => drop(tx.take()),
                _ => {}
            }
            None
        }).unwrap();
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
        let cover = &messages[13 + chunks..];
        assert_eq!(cover.len(), 44);
        let mut joined = Vec::new();
        for (i, msg) in cover.iter().enumerate() {
            let Msg::Cover { art_id, w, h, chunk, chunks, data } = msg else { panic!("expected cover frame"); };
            assert_eq!((*art_id, *w, *h, usize::from(*chunk), *chunks), (2, 150, 150, i, 44));
            joined.extend_from_slice(data);
        }
        assert_eq!(joined.as_slice(), pixels.as_ref());
    }

    fn now_msg(pos_ms: u32) -> Msg {
        Msg::NowPlaying { playing: false, pos_ms, dur_ms: 40_000 + (pos_ms % 2) * 1_000, title: "Track".into(), artist: "Artist".into() }
    }

    #[test]
    fn timeline_bursts_coalesce_without_crossing_control_or_track_updates() {
        let (tx, rx) = Outbox::new(Arc::new(Wake::default()));
        let push = |track, positions: std::ops::RangeInclusive<u32>| {
            for pos in positions { tx.send_now_playing(track, now_msg(pos)); }
        };
        let next_now = || {
            let Out::NowPlaying(slot) = rx.try_recv().unwrap() else { panic!("expected NowPlaying"); };
            let now = slot.lock().unwrap().take().unwrap();
            now
        };
        push(1, 1..=100);
        let volume = Msg::Volume { value: Some(48), muted: false };
        tx.send(Out::Msg(volume.clone())).unwrap();
        push(1, 101..=200);
        let source = Msg::MediaSource { track_id: 2, name: "Melodia".into(), can_seek: true, accent: 0 };
        tx.send(Out::Media { now: now_msg(0), source, clear_lyrics: true, cover: None, background: None }).unwrap();
        push(2, 1..=100);
        assert_eq!(next_now(), now_msg(100));
        assert!(matches!(rx.try_recv(), Ok(Out::Msg(msg)) if msg == volume));
        assert_eq!(next_now(), now_msg(200));
        assert!(matches!(rx.try_recv(), Ok(Out::Media {
            source: Msg::MediaSource { track_id: 2, .. }, clear_lyrics: true, ..
        })));
        assert_eq!(next_now(), now_msg(100));
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));

        push(2, 101..=200);
        drain(&rx);
        push(2, 201..=300);
        assert_eq!(next_now(), now_msg(300));
    }

    #[test]
    fn artwork_progresses_during_position_and_duration_updates() {
        let hello = Msg::Hello { proto: crate::protocol::PROTO_VER, version: "test".into(), caps: crate::protocol::CAP_BLE_ART };
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let mut io = ScriptedIo::with_messages(&[hello]);
        let mut link = Verified::open(RecordingIo { input: &mut io.0, output: bytes.clone() },
            Instant::now() + Duration::from_secs(1)).unwrap();
        let mut artwork = Artwork::default();
        artwork.queue(1, Some((1, 32, 32, vec![0; 2 * COVER_CHUNK].into())), None, Transport::Bluetooth);
        let (tx, rx) = Outbox::new(Arc::new(Wake::default()));
        let mut polls = 0;
        serve(&TestRuntime::new(), &mut link.session, &rx, &|_| {}, "test", 1, Transport::Bluetooth,
            None, &|_, _| {}, &mut None, &mut || {
                polls += 1;
                tx.send_now_playing(1, now_msg(100 + polls));
                (polls == 3).then_some(())
            }, artwork).unwrap();
        let messages = crate::protocol::Decoder::new().push(&bytes.lock().unwrap());
        assert!(matches!(&messages[1..], [
            Msg::NowPlaying { pos_ms: 101, dur_ms: 41_000, .. }, Msg::Cover { chunk: 0, .. },
            Msg::NowPlaying { pos_ms: 102, dur_ms: 40_000, .. }, Msg::Cover { chunk: 1, .. },
        ]));
    }

    #[test]
    fn wired_resume_requires_a_new_verified_session() {
        let hello = Msg::Hello {
            proto: crate::protocol::PROTO_VER,
            version: "test".into(),
            caps: crate::protocol::CAP_USB_RESUME,
        };
        let io = ScriptedIo::with_messages(&[hello.clone(), hello]);
        let mut link = Verified::open(io, Instant::now() + Duration::from_secs(1)).unwrap();
        let (_tx, rx) = mpsc::channel();
        let error = serve::<_, ()>(&TestRuntime::new(), &mut link.session, &rx, &|_| {}, "test", 1, Transport::Usb, None,
                          &|_, _| {}, &mut None, &mut || None, Artwork::default())
            .err().expect("the resumed wired session must reopen");
        assert!(error.get_ref().is_some_and(|inner| inner.is::<UsbResumed>()));
    }

    #[test]
    fn backlight_relay_is_negotiated_without_breaking_direct_reports() {
        use crate::protocol::{CAP_BACKLIGHT_CONTROL, CHANGED_BG_RGB};
        let report = Msg::LampState { changed: CHANGED_BG_RGB, power: true, bright: 50, ct: 4000,
            bg_power: true, bg_rgb: 0xffa536 };
        let command = Msg::LampState { changed: BACKLIGHT_REQUEST | CHANGED_BG_RGB, power: false,
            bright: 0, ct: 0, bg_power: false, bg_rgb: 0xffa536 };
        let snapshot = Msg::LampState { changed: 0, power: true, bright: 50, ct: 4000,
            bg_power: true, bg_rgb: 0xffa536 };
        for transport in [Transport::Usb, Transport::Bluetooth] {
            for caps in [0, CAP_BACKLIGHT_CONTROL] {
                let hello = Msg::Hello { proto: crate::protocol::PROTO_VER, version: "test".into(), caps };
                let mut io = ScriptedIo::with_messages(&[hello, command.clone(), report.clone()]);
                let bytes = Arc::new(Mutex::new(Vec::new()));
                let mut link = Verified::open(RecordingIo { input: &mut io.0, output: bytes.clone() },
                    Instant::now() + Duration::from_secs(1)).unwrap();
                let (tx, rx) = mpsc::channel();
                tx.send(Out::Msg(snapshot.clone())).unwrap();
                drop(tx);
                let seen = Mutex::new(Vec::new());
                serve::<_, ()>(&TestRuntime::new(), &mut link.session, &rx, &|m| seen.lock().unwrap().push(m), "test",
                    1, transport, None, &|_, _| {}, &mut None, &mut || None, Artwork::default()).unwrap();
                let sent = crate::protocol::Decoder::new().push(&bytes.lock().unwrap());
                assert_eq!(sent.contains(&snapshot), caps != 0);
                let expected = if caps == 0 { vec![report.clone()] } else { vec![command.clone(), report.clone()] };
                assert_eq!(*seen.lock().unwrap(), expected);
            }
        }
    }

    #[test]
    fn bluetooth_ignores_pre_hello_controls_and_wired_status_frames() {
        let hello = Msg::Hello { proto: crate::protocol::PROTO_VER, version: "test".into(), caps: 0 };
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
        serve::<_, ()>(&TestRuntime::new(), &mut link.session, &rx, &|msg| seen.lock().unwrap().push(msg), "test", 1,
              Transport::Bluetooth, None, &|_, _| {}, &mut None, &mut || None, Artwork::default()).unwrap();
        assert_eq!(*seen.lock().unwrap(), [live_turn]);
    }

    #[test]
    fn artwork_timing_and_firmware_confirmation_use_the_supplied_clock() {
        let runtime = TestRuntime::new();
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let mut session = Session::new(MemoryIo(bytes)).unwrap();
        let mut image = ArtImage::new((1, 1, 1, vec![0; COVER_CHUNK + 2].into()));
        image.send_chunk(&runtime, &mut session, false, Transport::Usb).unwrap();
        assert!(runtime.log.borrow().is_empty());
        runtime.advance(Duration::from_millis(125));
        image.send_chunk(&runtime, &mut session, false, Transport::Usb).unwrap();
        assert!(runtime.log.borrow()[0].ends_with("sent in 125 ms"));

        let mut pending = Some(confirmation("old", "new"));
        pending.as_mut().unwrap().deadline = runtime.now() + CONFIRM_TIMEOUT;
        expire_confirmation(&runtime, &mut pending);
        assert!(pending.is_some());
        runtime.advance(CONFIRM_TIMEOUT);
        expire_confirmation(&runtime, &mut pending);
        assert!(pending.is_none());
    }
}
