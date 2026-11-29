//! One connection to the knob over any byte stream (USB serial now, BLE later): HELLO plus a full snapshot on
//! connect, then live messages. The port scanning and reconnect loop live in the app (`knob.rs`).

use crate::protocol::{encode, Decoder, Msg, CAP_BACKLIGHT_CONTROL, CAP_DIAL_MODE, CAP_FW_BUILD_DIGEST,
    CAP_MEDIA_EXT, CAP_SURFACE_DIAL, CAP_USB_RESUME, FW_CHUNK, FW_DONE, FW_OK, PROTO_VER};
use std::collections::VecDeque;
use std::io::{self, ErrorKind, Read, Write};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub type Cover = (u32, u16, u16, Arc<[u8]>);
pub type Background = (u32, Arc<[u8]>);

#[derive(Debug)]
pub struct UsbResumed;

impl std::fmt::Display for UsbResumed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("knob restarted its USB session")
    }
}

impl std::error::Error for UsbResumed {}

/// Everything the knob should know right now; sent in full on every (re)connect
#[derive(Clone, Debug)]
pub struct Snapshot {
    pub time: Option<Msg>,
    pub ui_accent: u32,
    pub now: Option<Msg>,
    pub media_source: Option<Msg>,
    pub media_background: Option<Background>,
    pub cover: Option<Cover>,
    pub lyrics: Msg,
    pub stats: Option<Msg>,
    pub apps: Option<Msg>,
    pub mic: Option<Msg>,
    pub monitor: Option<Msg>,
    pub focus: Option<Msg>,
    pub dial_mode: Option<Msg>,
    pub volume: Option<Msg>,
}

/// "Nothing playing", sent explicitly so the knob clears an old song
pub fn nothing_playing() -> Msg {
    Msg::NowPlaying { playing: false, pos_ms: 0, dur_ms: 0, title: String::new(), artist: String::new() }
}

impl Default for Snapshot {
    fn default() -> Self {
        Snapshot {
            time: None,
            ui_accent: crate::protocol::DEFAULT_UI_ACCENT,
            now: Some(nothing_playing()),
            media_source: None,
            media_background: None,
            cover: None,
            lyrics: Msg::LyricsNone,
            stats: None,
            apps: None,
            mic: None,
            monitor: None,
            focus: None,
            dial_mode: None,
            volume: None,
        }
    }
}

pub struct Session<T: Read + Write> {
    io: T,
    dec: Decoder,
    peer_caps: u32,
    watch_usb_resume: bool,
    /// Messages read but not handed out yet (a firmware wait stops at FW_STATUS mid-batch)
    pending: VecDeque<Msg>,
}

impl<T: Read + Write> Session<T> {
    /// Opens a session by sending only Detent's HELLO.
    pub fn new(io: T) -> io::Result<Self> {
        let mut s = Session { io, dec: Decoder::new(), peer_caps: 0, watch_usb_resume: false, pending: VecDeque::new() };
        let mut caps = CAP_DIAL_MODE | CAP_USB_RESUME | CAP_FW_BUILD_DIGEST | CAP_BACKLIGHT_CONTROL | CAP_MEDIA_EXT;
        if !cfg!(target_os = "macos") {
            caps |= CAP_SURFACE_DIAL;
        }
        s.send(&Msg::Hello { proto: PROTO_VER, version: env!("CARGO_PKG_VERSION").into(), caps })?;
        Ok(s)
    }

    /// Waits for a compatible HELLO and keeps frames that arrived after it for the live session.
    pub fn await_hello(&mut self, deadline: Instant) -> io::Result<Msg> {
        self.await_hello_until(deadline, || false, || std::thread::sleep(Duration::from_millis(2)))
    }

    pub fn await_hello_until(
        &mut self, deadline: Instant, mut cancelled: impl FnMut() -> bool, mut wait: impl FnMut(),
    ) -> io::Result<Msg> {
        loop {
            if cancelled() {
                return Err(io::Error::new(ErrorKind::Interrupted, "knob HELLO interrupted"));
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(ErrorKind::TimedOut, "knob HELLO timed out"));
            }
            while let Some(msg) = self.pending.pop_front() {
                if let Msg::Hello { proto, caps, .. } = &msg {
                    if *proto != PROTO_VER {
                        return Err(io::Error::new(ErrorKind::InvalidData, format!("knob protocol {proto}; expected {PROTO_VER}")));
                    }
                    self.peer_caps = *caps;
                    return Ok(msg);
                }
            }
            self.pending = self.read_frames()?.into();
            if self.pending.is_empty() {
                wait();
            }
        }
    }

    pub fn watch_usb_resume(&mut self) {
        // After the initial wired handshake a second HELLO means the knob
        // reset its session. Artwork and ordinary polling both detect it.
        self.watch_usb_resume = self.peer_caps & crate::protocol::CAP_USB_RESUME != 0;
    }

    pub fn send_snapshot(&mut self, snap: &Snapshot) -> io::Result<()> {
        for m in snap.volume.iter().chain(snap.time.iter()).chain(snap.now.iter()).chain(snap.media_source.iter()) {
            self.send(m)?;
        }
        self.send(&snap.lyrics)?;
        self.send(&Msg::UiAccent { rgb: snap.ui_accent })?;
        for m in [&snap.stats, &snap.apps, &snap.mic, &snap.monitor, &snap.focus, &snap.dial_mode].into_iter().flatten() {
            self.send(m)?;
        }
        Ok(())
    }

    pub fn supports_media_ext(&self) -> bool {
        self.peer_caps & crate::protocol::CAP_MEDIA_EXT != 0
    }

    pub fn supports_ble_art(&self) -> bool {
        self.peer_caps & crate::protocol::CAP_BLE_ART != 0
    }

    pub fn supports_backlight_control(&self) -> bool {
        self.peer_caps & crate::protocol::CAP_BACKLIGHT_CONTROL != 0
    }

    /// Sends one message
    pub fn send(&mut self, m: &Msg) -> io::Result<()> {
        use crate::protocol::{CAP_DIAL_MODE, CAP_SURFACE_DIAL, DIAL_SURFACE, DIAL_VOLUME,
            MODE_BRUSH_UNDO, MODE_SURFACE_DIAL, MODE_VOLUME};
        let dial = self.peer_caps & CAP_DIAL_MODE != 0;
        let surface = self.peer_caps & CAP_SURFACE_DIAL != 0;
        let dial_legacy;
        let m = match m {
            Msg::DialMode { .. } if !dial => return Ok(()),
            Msg::LampState { .. } if !self.supports_backlight_control() => return Ok(()),
            Msg::Focus { mode, label }
                if (*mode == MODE_BRUSH_UNDO && !dial) || (*mode == MODE_SURFACE_DIAL && !surface) =>
            {
                dial_legacy = Msg::Focus { mode: MODE_VOLUME, label: label.clone() };
                &dial_legacy
            }
            Msg::DialMode { mode: DIAL_SURFACE, app, focus_id } if !surface => {
                dial_legacy = Msg::DialMode { mode: DIAL_VOLUME, app: app.clone(), focus_id: *focus_id };
                &dial_legacy
            }
            _ => m,
        };
        if matches!(m, Msg::MediaSource { .. }) && !self.supports_media_ext() { return Ok(()); }
        let legacy;
        let m = match (self.peer_caps & crate::protocol::CAP_MEDIA_EXT == 0, m) {
            (true, Msg::LyricsTranslated { line_id, prev, cur, next, translation }) => {
                legacy = Msg::Lyrics { line_id: *line_id, prev: prev.clone(),
                    cur: crate::lyrics::legacy_translation(cur, translation), next: next.clone() };
                &legacy
            }
            _ => m,
        };
        self.io.write_all(&encode(m))?;
        self.io.flush()
    }

    /// Reads whatever has arrived. A timeout means nothing arrived; other errors mean the knob is gone.
    pub fn poll(&mut self) -> io::Result<Vec<Msg>> {
        let mut out: Vec<Msg> = self.pending.drain(..).collect();
        out.extend(self.read_frames()?);
        if self.watch_usb_resume && out.iter().any(|msg| matches!(msg,
            Msg::Hello { proto, caps, .. } if *proto == PROTO_VER
                && caps & crate::protocol::CAP_USB_RESUME != 0))
        {
            return Err(io::Error::other(UsbResumed));
        }
        Ok(out)
    }

    fn read_frames(&mut self) -> io::Result<Vec<Msg>> {
        let mut buf = [0u8; 512];
        match self.io.read(&mut buf) {
            Ok(n) => Ok(self.dec.push(&buf[..n])),
            Err(e) if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock | ErrorKind::Interrupted) => Ok(Vec::new()),
            Err(e) => Err(e),
        }
    }
}

/// Why an update didn't finish
#[derive(Debug, PartialEq)]
pub struct FwFail {
    pub text: String,
    /// The knob got FW_END but its answer never came: it may well be running the new firmware
    pub unconfirmed: bool,
}

impl FwFail {
    fn new(text: impl Into<String>) -> Self {
        FwFail { text: text.into(), unconfirmed: false }
    }
}

/// How long the knob may take to answer during an update
#[derive(Clone, Copy, Debug)]
pub struct FwTimeouts {
    /// FW_BEGIN: the knob erases its spare app slot first
    pub begin: Duration,
    pub chunk: Duration,
    /// FW_END: the knob checks the CRC and switches slots
    pub end: Duration,
}

impl Default for FwTimeouts {
    fn default() -> Self {
        FwTimeouts { begin: Duration::from_secs(90), chunk: Duration::from_secs(3), end: Duration::from_secs(20) }
    }
}

impl<T: Read + Write> Session<T> {
    /// Waits for the knob's next FW_STATUS; other messages go to `other`, in order, and anything read after the
    /// status stays queued for the next wait or poll
    fn fw_status(&mut self, wait: Duration, awaiting_commit: bool, other: &mut dyn FnMut(Msg))
        -> io::Result<(u8, u32, String)> {
        let deadline = Instant::now() + wait;
        loop {
            if Instant::now() >= deadline {
                return Err(io::Error::new(ErrorKind::TimedOut, "the knob stopped answering"));
            }
            while let Some(m) = self.pending.pop_front() {
                match m {
                    // A retransmitted last chunk can produce a second ACK before FW_DONE.
                    Msg::FwStatus { state: FW_OK, .. } if awaiting_commit => {}
                    Msg::FwStatus { state, offset, text } => return Ok((state, offset, text)),
                    Msg::Hello { .. } => return Err(io::Error::new(
                        ErrorKind::ConnectionReset, "the knob restarted its link during the update")),
                    m => other(m),
                }
            }
            let got = self.read_frames()
                .map_err(|e| io::Error::new(e.kind(), format!("knob disconnected: {e}")))?;
            if got.is_empty() {
                std::thread::sleep(Duration::from_millis(2));
            }
            self.pending.extend(got);
        }
    }

    /// Sends a firmware image: FW_BEGIN, then FW_DATA chunks, each acknowledged by FW_STATUS with the next offset
    /// the knob wants (it may ask for a chunk again), then FW_END. FW_DONE confirms transfer only.
    pub fn update_firmware(
        &mut self,
        image: &[u8],
        t: FwTimeouts,
        progress: &mut dyn FnMut(usize, usize),
        other: &mut dyn FnMut(Msg),
        trace: &mut dyn FnMut(&str, Duration),
    ) -> Result<(), FwFail> {
        let info = crate::fw::app_info(image).map_err(FwFail::new)?;
        let total = image.len();
        let io = |e: io::Error| FwFail::new(format!("knob disconnected: {e}"));
        let started = Instant::now();
        self.pending.retain(|m| !matches!(m, Msg::FwStatus { .. }));
        let begin = Msg::FwBegin { size: total as u32, crc32: crate::fw::crc32(image), version: info.version };
        self.send(&begin).map_err(io)?;
        trace("FW_BEGIN sent", started.elapsed());
        let phase = Instant::now();
        let ready = self.expect_ok(t.begin, other);
        trace(if ready.is_ok() { "first FW_STATUS (ready)" } else { "FW_BEGIN failed" }, phase.elapsed());
        let mut want = ready.map_err(|e| FwFail::new(e.to_string()))?;
        if want != 0 {
            return Err(FwFail::new(format!("the knob requested initial offset {want}; expected 0")));
        }
        // The furthest the knob has got; answers that don't pass it are retries, and only a few in a row are allowed
        let mut high = want;
        let mut retries = 0;
        while (want as usize) < total {
            let at = want as usize;
            let end = (at + FW_CHUNK).min(total);
            let phase = Instant::now();
            self.send(&Msg::FwData { offset: want, data: image[at..end].to_vec() }).map_err(io)?;
            let ack = self.expect_ok(t.chunk, other);
            if high == 0 && retries == 0 {
                trace(if ack.is_ok() { "first chunk ack" } else { "first chunk failed" }, phase.elapsed());
            }
            let next = match ack {
                Ok(offset) => offset,
                Err(error) if error.kind() == ErrorKind::TimedOut => {
                    const MAX_CHUNK_RETRIES: u8 = 2;
                    if retries >= MAX_CHUNK_RETRIES {
                        return Err(FwFail::new(format!("the knob stopped answering at byte {want}")));
                    }
                    // Old offsets are acknowledged by the knob without another flash write.
                    retries += 1;
                    trace(&format!("FW_DATA acknowledgment timed out at byte {want}; retry {retries}/{MAX_CHUNK_RETRIES}"), phase.elapsed());
                    continue;
                }
                Err(error) => return Err(FwFail::new(error.to_string())),
            };
            if next as usize > end.max(high as usize) {
                return Err(FwFail::new(format!("the knob asked for offset {next}, past the data sent")));
            }
            if next > high {
                high = next;
                retries = 0;
            } else {
                retries += 1;
                if retries >= 3 {
                    return Err(FwFail::new(format!("the knob keeps asking for offset {next}")));
                }
            }
            want = next;
            progress(high as usize, total);
        }
        let phase = Instant::now();
        let sent = self.send(&Msg::FwEnd);
        trace(if sent.is_ok() { "FW_END sent" } else { "FW_END write failed" }, phase.elapsed());
        sent.map_err(|e| FwFail { text: format!("knob disconnected: {e}"), unconfirmed: true })?;
        let status = self.fw_status(t.end, true, other);
        trace("FW_END wait finished", phase.elapsed());
        match status {
            Ok((FW_DONE, _, _)) => Ok(()),
            Ok((_, _, text)) => Err(FwFail::new(if text.is_empty() { "the knob rejected the update".into() } else { format!("the knob says: {text}") })),
            // It may have switched slots and rebooted before its answer got out
            Err(error) => Err(FwFail { text: error.to_string(), unconfirmed: true }),
        }
    }

    /// The next FW_STATUS must be FW_OK; returns the offset it asks for
    fn expect_ok(&mut self, wait: Duration, other: &mut dyn FnMut(Msg)) -> io::Result<u32> {
        match self.fw_status(wait, false, other)? {
            (FW_OK, offset, _) => Ok(offset),
            (_, _, text) => Err(io::Error::other(if text.is_empty() { "the knob stopped the update".into() } else { format!("the knob says: {text}") })),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::CHANGED_BRIGHT;
    use std::collections::VecDeque;

    /// A fake knob: bytes the "knob" sends wait in `inp`; what the app writes lands in `out`
    #[derive(Default)]
    struct Pipe {
        inp: VecDeque<u8>,
        out: Vec<u8>,
        broken: bool,
    }
    impl Read for Pipe {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.broken {
                return Err(io::Error::new(ErrorKind::BrokenPipe, "unplugged"));
            }
            if self.inp.is_empty() {
                return Err(io::Error::new(ErrorKind::TimedOut, "nothing yet"));
            }
            let n = buf.len().min(self.inp.len());
            for b in buf.iter_mut().take(n) {
                *b = self.inp.pop_front().unwrap();
            }
            Ok(n)
        }
    }
    impl Write for Pipe {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.broken {
                return Err(io::Error::new(ErrorKind::BrokenPipe, "unplugged"));
            }
            self.out.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn sent(p: &Pipe) -> Vec<Msg> {
        Decoder::new().push(&p.out)
    }

    fn hello(proto: u8) -> Msg {
        Msg::Hello { proto, version: "0.4.0".into(), caps: 0 }
    }

    #[test]
    fn usb_promotion_interrupts_a_pending_hello() {
        let mut session = Session::new(Pipe::default()).unwrap();
        let mut checks = 0;
        let cancelled = || {
            checks += 1;
            checks == 3
        };
        let err = session.await_hello_until(Instant::now() + Duration::from_secs(1), cancelled, || {}).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Interrupted);
    }

    #[test]
    fn wired_resume_ends_live_session() {
        let mut s = Session::new(Pipe::default()).unwrap();
        let caps = crate::protocol::CAP_USB_RESUME | crate::protocol::CAP_MEDIA_EXT;
        let restart = Msg::Hello { proto: PROTO_VER, version: "resume".into(), caps };
        s.io.inp.extend(encode(&restart));
        s.await_hello(Instant::now() + Duration::from_millis(100)).unwrap();
        s.watch_usb_resume();
        s.io.inp.extend(encode(&restart));
        let error = s.poll().unwrap_err();
        assert!(error.get_ref().is_some_and(|inner| inner.is::<UsbResumed>()));
    }

    fn connected(snap: &Snapshot) -> Session<Pipe> {
        let mut s = Session::new(Pipe::default()).unwrap();
        s.io.inp.extend(encode(&hello(PROTO_VER)));
        s.await_hello(Instant::now() + Duration::from_millis(50)).unwrap();
        s.send_snapshot(snap).unwrap();
        s
    }

    fn snap() -> Snapshot {
        Snapshot {
            ui_accent: crate::protocol::DEFAULT_UI_ACCENT,
            time: Some(Msg::Time { unix: 1_794_758_659, tz_min: -480 }),
            now: Some(Msg::NowPlaying { playing: true, pos_ms: 1000, dur_ms: 200_000, title: "Glass Garden".into(), artist: "The Placeholders".into() }),
            media_source: None,
            media_background: None,
            cover: Some((77, 4, 4, vec![9; 32].into())),
            lyrics: Msg::Lyrics { line_id: 1, prev: "".into(), cur: "paper moons".into(), next: "over a glass garden".into() },
            stats: Some(Msg::PcStats { cpu_pct: Some(5), cpu_c: None, gpu_pct: Some(1), gpu_c: Some(40), ram_pct: Some(50), host: "DESK".into() }),
            apps: Some(Msg::AudioApps(vec![])),
            mic: Some(Msg::Mic { muted: Some(false) }),
            monitor: Some(Msg::Monitor { bright: Some(60) }),
            focus: Some(Msg::Focus { mode: 0, label: "Chrome".into() }),
            dial_mode: None,
            volume: Some(Msg::Volume { value: Some(37), muted: false }),
        }
    }

    #[test]
    fn session_sends_hello_then_snapshot() {
        let mut s = Session::new(Pipe::default()).unwrap();
        let caps = if cfg!(target_os = "macos") { 0x6b00 } else { 0x7b00 };
        assert_eq!(sent(&s.io), vec![Msg::Hello {
            proto: PROTO_VER, version: env!("CARGO_PKG_VERSION").into(), caps,
        }]);
        let peer = hello(PROTO_VER);
        s.io.inp.extend(encode(&peer));
        let log = Msg::Log("Knob USB link ready".into());
        s.io.inp.extend(encode(&log));
        assert_eq!(s.await_hello(Instant::now() + Duration::from_millis(50)).unwrap(), peer);
        s.send_snapshot(&snap()).unwrap();
        assert_eq!(s.poll().unwrap(), vec![log]);
        let got = sent(&s.io);
        assert!(matches!(got[0], Msg::Hello { proto: PROTO_VER, .. }));
        assert_eq!(got[1], Msg::Volume { value: Some(37), muted: false });
        assert!(matches!(got[2], Msg::Time { .. }));
        assert!(matches!(got[3], Msg::NowPlaying { .. }));
        assert!(matches!(got[4], Msg::Lyrics { line_id: 1, .. }));
        assert_eq!(got[5], Msg::UiAccent { rgb: crate::protocol::DEFAULT_UI_ACCENT });
        assert!(matches!(got[6], Msg::PcStats { .. }));
        assert!(matches!(got[7], Msg::AudioApps(_)));
        assert!(matches!(got[8], Msg::Mic { .. }));
        assert!(matches!(got[9], Msg::Monitor { .. }));
        assert!(matches!(got[10], Msg::Focus { .. }));
        assert_eq!(got.len(), 11);

        // An empty snapshot still tells the knob nothing is playing and there are no lyrics, so a knob
        // that kept an old song on screen across a reconnect clears it
        let s = connected(&Snapshot::default());
        let got = sent(&s.io);
        assert_eq!(got.len(), 4);
        assert_eq!(got[1], Msg::NowPlaying { playing: false, pos_ms: 0, dur_ms: 0, title: String::new(), artist: String::new() });
        assert_eq!(got[2], Msg::LyricsNone);
    }

    #[test]
    fn bluetooth_art_needs_its_own_capability() {
        let mut s = Session::new(Pipe::default()).unwrap();
        s.peer_caps = crate::protocol::CAP_MEDIA_EXT;
        assert!(!s.supports_ble_art());
        s.peer_caps |= crate::protocol::CAP_BLE_ART;
        assert!(s.supports_ble_art());
    }

    #[test]
    fn missing_or_incompatible_hello_leaves_snapshot_unsent() {
        let mut s = Session::new(Pipe::default()).unwrap();
        assert_eq!(s.await_hello(Instant::now() + Duration::from_millis(5)).unwrap_err().kind(), ErrorKind::TimedOut);
        s.io.inp.extend(encode(&hello(PROTO_VER + 1)));
        assert_eq!(s.await_hello(Instant::now() + Duration::from_millis(50)).unwrap_err().kind(), ErrorKind::InvalidData);
        assert_eq!(sent(&s.io).len(), 1);
    }

    #[test]
    fn dial_mode_snapshot_requires_peer_support() {
        let mut snap = snap();
        snap.focus = Some(Msg::Focus { mode: crate::protocol::MODE_BRUSH_UNDO, label: "Plot".into() });
        snap.dial_mode = Some(Msg::DialMode { mode: crate::protocol::DIAL_BRUSH_UNDO,
            app: "Plot".into(), focus_id: 11 });
        let messages = sent(&connected(&snap).io);
        assert!(messages.contains(&Msg::Focus { mode: crate::protocol::MODE_VOLUME, label: "Plot".into() }));
        assert!(!messages.iter().any(|m| matches!(m, Msg::DialMode { .. })));

        let mut s = Session::new(Pipe::default()).unwrap();
        let hello = Msg::Hello { proto: PROTO_VER, version: "new".into(), caps: crate::protocol::CAP_DIAL_MODE };
        s.io.inp.extend(encode(&hello));
        s.await_hello(Instant::now() + Duration::from_millis(50)).unwrap();
        s.send_snapshot(&snap).unwrap();
        let messages = sent(&s.io);
        assert_eq!(messages[messages.len() - 2], snap.focus.unwrap());
        assert_eq!(messages[messages.len() - 1], snap.dial_mode.unwrap());
    }

    #[test]
    fn surface_dial_falls_back_to_volume_for_older_firmware() {
        use crate::protocol::{CAP_DIAL_MODE, CAP_SURFACE_DIAL, DIAL_SURFACE, DIAL_VOLUME, MODE_SURFACE_DIAL, MODE_VOLUME};
        let focus = Msg::Focus { mode: MODE_SURFACE_DIAL, label: "Paint".into() };
        let dial = Msg::DialMode { mode: DIAL_SURFACE, app: "Paint".into(), focus_id: 11 };
        for caps in [0, CAP_DIAL_MODE, CAP_DIAL_MODE | CAP_SURFACE_DIAL] {
            let mut s = Session::new(Pipe::default()).unwrap();
            s.peer_caps = caps;
            s.send(&focus).unwrap();
            s.send(&dial).unwrap();
            let frames = sent(&s.io);
            if caps & CAP_SURFACE_DIAL != 0 {
                assert_eq!(&frames[1..], [focus.clone(), dial.clone()]);
            } else {
                assert_eq!(frames[1], Msg::Focus { mode: MODE_VOLUME, label: "Paint".into() });
                if caps & CAP_DIAL_MODE != 0 {
                    assert_eq!(frames[2], Msg::DialMode { mode: DIAL_VOLUME, app: "Paint".into(), focus_id: 11 });
                } else {
                    assert_eq!(frames.len(), 2);
                }
            }
        }
    }

    #[test]
    fn link_resends_snapshot_on_reconnect() {
        let snap = snap();
        let mut first = connected(&snap);
        first.io.broken = true;
        assert!(first.poll().is_err());
        // reconnect: a new session sends the live state again
        let second = connected(&snap);
        assert!(sent(&second.io).contains(snap.focus.as_ref().unwrap()));
    }

    #[test]
    fn fake_knob_frames_match() {
        // tools/fake_knob.py's LAMP_STATE frame for (changed bright, power 1, bright 50, ct 4000, bg off, rgb 0)
        let st = Msg::LampState { changed: CHANGED_BRIGHT, power: true, bright: 50, ct: 4000, bg_power: false, bg_rgb: 0 };
        assert_eq!(hex(&encode(&st)), "03300a06020132a00f010101010100");
        // and its key commands and firmware answers
        assert_eq!(hex(&encode(&Msg::SetMic { muted: true })), "033301020100");
        assert_eq!(hex(&encode(&Msg::SetMonitor { bright: 70 })), "033401024600");
        assert_eq!(hex(&encode(&Msg::SetAppVolume { id: 0x0A0B_0C0D, vol: 40, muted: false })), "033206060d0c0b0a280100");
        assert_eq!(hex(&encode(&Msg::Turn { mode: crate::protocol::MODE_SCROLL, steps: -1 })), "0335020301ff00");
        assert_eq!(hex(&encode(&Msg::FwStatus { state: FW_OK, offset: 2048, text: String::new() })), "0343060101020801010100");
    }

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    #[test]
    fn poll_returns_lamp_state() {
        let mut s = connected(&Snapshot::default());
        assert_eq!(s.poll().unwrap(), vec![]);
        let st = Msg::LampState { changed: CHANGED_BRIGHT, power: true, bright: 40, ct: 3500, bg_power: false, bg_rgb: 0 };
        let f = encode(&st);
        s.io.inp.extend(&f[..3]);
        assert_eq!(s.poll().unwrap(), vec![]);
        s.io.inp.extend(&f[3..]);
        assert_eq!(s.poll().unwrap(), vec![st]);
    }

    /// A knob that runs the firmware-update side of the protocol on what the app writes
    struct FwKnob {
        dec: Decoder,
        inp: VecDeque<u8>,
        image: Vec<u8>,
        size: u32,
        crc: u32,
        /// Answer the chunk at this offset by asking for it again, once
        resend_at: Option<u32>,
        /// Ask for this offset forever (a stuck knob)
        stuck_at: Option<u32>,
        /// Answer alternately with offset 1024 and 0, forever
        seesaw: bool,
        /// Send a LOG right after each answer, in the same read
        log_after: bool,
        /// Go quiet after FW_END (rebooted before answering)
        quiet_end: bool,
        silent: bool,
        lamp_during: bool,
        done: bool,
        prepare_delay: Duration,
        ready_at: Option<Instant>,
    }
    impl FwKnob {
        fn new() -> Self {
            FwKnob { dec: Decoder::new(), inp: VecDeque::new(), image: vec![], size: 0, crc: 0, resend_at: None, stuck_at: None, seesaw: false, log_after: false, quiet_end: false, silent: false, lamp_during: false, done: false, prepare_delay: Duration::ZERO, ready_at: None }
        }
        fn reply(&mut self, m: Msg) {
            self.inp.extend(encode(&m));
        }
        fn ok(&mut self, offset: u32) {
            self.reply(Msg::FwStatus { state: FW_OK, offset, text: String::new() });
        }
    }
    impl Read for FwKnob {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.inp.is_empty() || self.ready_at.is_some_and(|at| Instant::now() < at) {
                return Err(io::Error::new(ErrorKind::TimedOut, "nothing yet"));
            }
            let n = buf.len().min(self.inp.len());
            for b in buf.iter_mut().take(n) {
                *b = self.inp.pop_front().unwrap();
            }
            Ok(n)
        }
    }
    impl Write for FwKnob {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            for m in self.dec.push(buf) {
                if self.silent {
                    continue;
                }
                match m {
                    Msg::FwBegin { size, crc32, .. } => {
                        self.size = size;
                        self.crc = crc32;
                        self.image.clear();
                        self.ready_at = Some(Instant::now() + self.prepare_delay);
                        self.ok(0);
                    }
                    Msg::FwData { offset, data } => {
                        if self.lamp_during {
                            self.reply(Msg::Log("still here".into()));
                        }
                        if self.seesaw {
                            self.ok(if offset == 0 { FW_CHUNK as u32 } else { 0 });
                        } else if let Some(s) = self.stuck_at {
                            self.ok(s);
                        } else if self.resend_at == Some(offset) {
                            self.resend_at = None;
                            self.ok(offset);
                        } else {
                            assert_eq!(offset as usize, self.image.len(), "chunks arrive in order");
                            self.image.extend_from_slice(&data);
                            self.ok(self.image.len() as u32);
                        }
                        if self.log_after {
                            self.reply(Msg::Log("after".into()));
                        }
                    }
                    Msg::FwEnd if self.quiet_end => {}
                    Msg::FwEnd => {
                        let good = self.image.len() as u32 == self.size && crate::fw::crc32(&self.image) == self.crc;
                        self.done = good;
                        let state = if good { FW_DONE } else { crate::protocol::FW_ERROR };
                        self.reply(Msg::FwStatus { state, offset: self.image.len() as u32, text: if good { "" } else { "crc mismatch" }.into() });
                    }
                    _ => {}
                }
            }
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn fast() -> FwTimeouts {
        FwTimeouts { begin: Duration::from_millis(50), chunk: Duration::from_millis(50), end: Duration::from_millis(50) }
    }

    fn update(knob: FwKnob, image: &[u8]) -> (Result<(), FwFail>, Session<FwKnob>, Vec<(usize, usize)>, Vec<Msg>) {
        let mut s = Session { io: knob, dec: Decoder::new(), peer_caps: 0, watch_usb_resume: false, pending: VecDeque::new() };
        let (mut prog, mut other) = (vec![], vec![]);
        let r = s.update_firmware(image, fast(), &mut |a, b| prog.push((a, b)), &mut |m| other.push(m), &mut |_, _| {});
        (r, s, prog, other)
    }

    #[test]
    fn firmware_update_sends_whole_image() {
        let img = crate::fw::fake_image("0.4.1", "knob_v0", 3 * FW_CHUNK + 100);
        let (r, s, prog, _) = update(FwKnob::new(), &img);
        assert_eq!(r, Ok(()));
        assert!(s.io.done);
        assert_eq!(s.io.image, img);
        assert_eq!(prog.last(), Some(&(img.len(), img.len())));
        assert_eq!(prog.len(), 4);
    }

    #[test]
    fn firmware_update_resends_when_asked_and_passes_other_messages_on() {
        let img = crate::fw::fake_image("0.4.1", "knob_v0", 2 * FW_CHUNK + 1);
        let mut k = FwKnob::new();
        k.resend_at = Some(FW_CHUNK as u32);
        k.lamp_during = true;
        let (r, s, _, other) = update(k, &img);
        assert_eq!(r, Ok(()));
        assert_eq!(s.io.image, img);
        assert!(other.iter().all(|m| matches!(m, Msg::Log(_))) && !other.is_empty());
    }

    #[test]
    fn firmware_update_fails_cleanly() {
        let img = crate::fw::fake_image("0.4.1", "knob_v0", 2 * FW_CHUNK);
        let mut k = FwKnob::new();
        k.silent = true;
        assert_eq!(update(k, &img).0, Err(FwFail::new("the knob stopped answering")));

        let mut k = FwKnob::new();
        k.stuck_at = Some(0);
        assert!(update(k, &img).0.unwrap_err().text.contains("keeps asking"));

        // Alternating answers never get past the first chunk: also stopped
        let mut k = FwKnob::new();
        k.seesaw = true;
        assert!(update(k, &img).0.unwrap_err().text.contains("keeps asking"));

        // No answer to FW_END: the outcome is unknown, not "kept the old firmware"
        let mut k = FwKnob::new();
        k.quiet_end = true;
        let e = update(k, &img).0.unwrap_err();
        assert!(e.unconfirmed);
    }

    #[test]
    fn firmware_update_keeps_messages_read_with_an_answer() {
        let img = crate::fw::fake_image("0.4.1", "knob_v0", FW_CHUNK + 10);
        let mut k = FwKnob::new();
        k.log_after = true;
        let (r, mut s, _, other) = update(k, &img);
        assert_eq!(r, Ok(()));
        // Two chunks, each answer followed by a LOG in the same read: the first went to `other` during the update,
        // and the one after the last answer is still there for the next poll
        let mut logs = other.len();
        logs += s.poll().unwrap().iter().filter(|m| matches!(m, Msg::Log(_))).count();
        assert_eq!(logs, 2);
    }

    #[test]
    fn firmware_prepare_uses_its_own_timeout_and_reports_transfer_phases() {
        let mut knob = FwKnob::new();
        knob.prepare_delay = Duration::from_millis(20);
        let mut s = Session { io: knob, dec: Decoder::new(), peer_caps: 0, watch_usb_resume: false, pending: VecDeque::new() };
        let img = crate::fw::fake_image("0.4.1", "knob_v0", FW_CHUNK + 10);
        let waits = FwTimeouts { begin: Duration::from_millis(500), chunk: Duration::from_millis(5), end: Duration::from_millis(5) };
        let mut phases = Vec::new();
        s.update_firmware(&img, waits, &mut |_, _| {}, &mut |_| {}, &mut |phase, _| phases.push(phase.to_owned())).unwrap();
        assert_eq!(phases, ["FW_BEGIN sent", "first FW_STATUS (ready)", "first chunk ack", "FW_END sent", "FW_END wait finished"]);
        assert!(s.io.done);
    }

    #[test]
    fn firmware_for_another_project_is_rejected_before_any_bytes_are_sent() {
        let mut s = Session { io: Pipe::default(), dec: Decoder::new(), peer_caps: 0, watch_usb_resume: false, pending: VecDeque::new() };
        let img = crate::fw::fake_image("0.4.1", "wrong", 4000);
        assert!(s.update_firmware(&img, fast(), &mut |_, _| {}, &mut |_| {}, &mut |_, _| {}).is_err());
        assert!(s.io.out.is_empty());
    }
}
