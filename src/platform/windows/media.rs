// Now playing from Windows' media controls (SMTC): Melodia, browsers (YouTube), Spotify and anything else that
// publishes a media session. Event-driven, with a 1 s resync while playing.

use detent::media_watch::{
    read_current_timeline, reported_playback_rate, rescan_delay, scan_candidates, PendingCommands,
    SeekPreview, Subscriptions, TimelineReading, TimelineSpan, TrackSelection, INITIAL_ART_WAIT,
};
use crate::media::{self, Action, Media, MediaCommand, MediaKey, Sample, ThumbnailCache};
use detent::popup_seek::SeekRange;
use detent::wake::Wake;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use windows::core::Interface;
use windows::Foundation::{
    AsyncOperationCompletedHandler, AsyncStatus, EventRegistrationToken, IAsyncOperation, TypedEventHandler,
};
use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession as Session, GlobalSystemMediaTransportControlsSessionManager as Manager,
    GlobalSystemMediaTransportControlsSessionMediaProperties as Properties,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus as Status,
    GlobalSystemMediaTransportControlsSessionTimelineProperties as TimelineProperties,
};
use windows::Media::MediaPlaybackType;
use windows::Storage::Streams::DataReader;
use windows::Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED};

#[derive(Clone, Copy, PartialEq, Eq)]
enum SourceKind { Music, Browser, Other }

fn opaque_source_id(name: &str) -> bool {
    name.len() == 16 && name.bytes().all(|b| b.is_ascii_hexdigit())
}

fn source_info(id: &str) -> (SourceKind, String) {
    let key = id.to_ascii_lowercase();
    let apps = [
        ("youtube music", "YouTube Music"), ("youtubemusic", "YouTube Music"),
        ("applemusic", "Apple Music"), ("apple music", "Apple Music"),
        ("spotify", "Spotify"), ("melodia", "Melodia"),
        ("foobar2000", "foobar2000"), ("aimp", "AIMP"),
    ];
    if let Some((_, name)) = apps.iter().find(|(token, _)| key.contains(token)) {
        return (SourceKind::Music, (*name).into());
    }
    let browsers = [
        ("msedge", "Edge"), ("microsoftedge", "Edge"), ("chrome", "Chrome"),
        ("chromium", "Chromium"), ("firefox", "Firefox"), ("brave", "Brave"),
        ("zen", "Zen"), ("vivaldi", "Vivaldi"), ("opera", "Opera"),
    ];
    if let Some((_, name)) = browsers.iter().find(|(token, _)| key.contains(token)) {
        return (SourceKind::Browser, (*name).into());
    }
    let file = id.rsplit(['\\', '/']).next().unwrap_or("");
    let name = file.split(['!', '_']).next().unwrap_or("");
    // Windows can expose an opaque AUMID instead of the player's name.
    if opaque_source_id(name) {
        return (SourceKind::Other, "Media".into());
    }
    let name = detent::apps::display_name(name);
    (SourceKind::Other, if name.is_empty() { "Media".into() } else { name })
}

fn registered_source_name(id: &str) -> Option<String> {
    use windows::core::{HSTRING, PCWSTR};
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{IShellItem, SHCreateItemFromParsingName, SIGDN_NORMALDISPLAY};

    // Only use opaque IDs as relative names inside the Windows app catalog.
    if !opaque_source_id(id) { return None; }
    let path = HSTRING::from(format!("shell:AppsFolder\\{id}"));
    // The media watcher initializes COM before it reads any sessions.
    unsafe {
        let item: IShellItem = SHCreateItemFromParsingName(PCWSTR(path.as_ptr()), None).ok()?;
        let raw = item.GetDisplayName(SIGDN_NORMALDISPLAY).ok()?;
        if raw.is_null() { return None; }
        let name = raw.to_string().ok();
        CoTaskMemFree(Some(raw.0.cast()));
        name.filter(|name| !name.is_empty())
    }
}

fn allow_media(kind: SourceKind, video: bool, show_browser: bool) -> bool {
    !video && (kind != SourceKind::Browser || show_browser)
}

const SMTC_WAIT: Duration = Duration::from_millis(750);

fn wait_smtc<T: windows_core::RuntimeType + 'static>(
    operation: IAsyncOperation<T>, deadline: Instant,
) -> Option<T> {
    match await_smtc(&operation, deadline) {
        Some(result) => result.ok(),
        None => {
            let _ = operation.Cancel();
            None
        }
    }
}

fn await_smtc<T: windows_core::RuntimeType + 'static>(
    operation: &IAsyncOperation<T>, deadline: Instant,
) -> Option<windows::core::Result<T>> {
    if operation.Status().ok()? == AsyncStatus::Started {
        let (tx, rx) = mpsc::channel();
        operation.SetCompleted(&AsyncOperationCompletedHandler::new(move |_, _| {
            let _ = tx.send(());
            Ok(())
        })).ok()?;
        rx.recv_timeout(deadline.saturating_duration_since(Instant::now())).ok()?;
    }
    Some(operation.GetResults())
}

fn read_thumbnail(props: &Properties) -> Option<Vec<u8>> {
    let deadline = Instant::now() + SMTC_WAIT;
    let stream = wait_smtc(props.Thumbnail().ok()?.OpenReadAsync().ok()?, deadline)?;
    let size = stream.Size().ok()?;
    if size == 0 || size > 8 << 20 {
        return None;
    }
    let size = size as u32;
    let reader = DataReader::CreateDataReader(&stream).ok()?;
    wait_smtc(reader.LoadAsync(size).ok()?.cast::<IAsyncOperation<u32>>().ok()?, deadline)?;
    let mut buf = vec![0u8; size as usize];
    reader.ReadBytes(&mut buf).ok()?;
    Some(buf)
}

/// 100 ns ticks since 1601, now
fn now_ticks() -> i64 {
    let d = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    (d.as_nanos() / 100) as i64 + 116_444_736_000_000_000
}

struct Reading {
    playing: bool,
    rate: Option<f64>,
    can_seek: bool,
    title: String,
    artist: String,
    source: String,
    props: Properties,
}

fn read_basic(s: &Session, show_browser: bool,
              opaque_sources: &mut std::collections::HashMap<String, (SourceKind, String)>,
              deadline: Instant) -> Option<Reading> {
    let props = wait_smtc(s.TryGetMediaPropertiesAsync().ok()?, deadline)?;
    let title = props.Title().map(|t| t.to_string()).unwrap_or_default();
    let artist = props.Artist().map(|t| t.to_string()).unwrap_or_default();
    if title.is_empty() {
        return None;
    }
    let playback = s.GetPlaybackInfo().ok();
    let playing = playback.as_ref().and_then(|p| p.PlaybackStatus().ok()) == Some(Status::Playing);
    let rate = playback.as_ref().and_then(|p| p.PlaybackRate().and_then(|rate| rate.Value()).ok())
        .and_then(reported_playback_rate);
    let can_seek = playback.as_ref().and_then(|p| p.Controls().and_then(|c| c.IsPlaybackPositionEnabled()).ok()) == Some(true);
    let video = props.PlaybackType().and_then(|p| p.Value()).ok() == Some(MediaPlaybackType::Video)
        || playback.as_ref().and_then(|p| p.PlaybackType().and_then(|p| p.Value()).ok()) == Some(MediaPlaybackType::Video);
    let id = s.SourceAppUserModelId().map(|id| id.to_string()).unwrap_or_default();
    let (kind, source) = if opaque_source_id(&id) {
        opaque_sources.entry(id.clone()).or_insert_with(|| {
            registered_source_name(&id).map_or_else(|| source_info(&id), |name| source_info(&name))
        }).clone()
    } else {
        source_info(&id)
    };
    allow_media(kind, video, show_browser).then_some(Reading { playing, rate, can_seek, title, artist, source, props })
}

fn read_timeline(s: &Session, can_seek: bool) -> TimelineReading {
    let mut span = TimelineSpan::new(None, None);
    let (mut position_ticks, mut timeline_stamp, mut seek_range) = (None, None, None);
    if let Ok(t) = s.GetTimelineProperties() {
        position_ticks = t.Position().ok().map(|d| d.Duration);
        timeline_stamp = t.LastUpdatedTime().ok().map(|t| t.UniversalTime);
        let (start, end) = timeline_bounds(&t);
        span = TimelineSpan::new(start, end);
        if let (true, Some(start), Some(end)) = (can_seek, start, end) {
            seek_range = available_seek_range(&t, start, end);
        }
    }
    // Playing positions are reported as of LastUpdatedTime.
    let measured_at = Instant::now();
    let elapsed_ticks = timeline_stamp.map(|stamp| now_ticks().saturating_sub(stamp))
        .filter(|since| (1..6 * 3600 * 10_000_000).contains(since)).unwrap_or(0);
    TimelineReading { elapsed_ticks, measured_at, span, seek_range, position_ticks, timeline_stamp }
}

fn timeline_bounds(t: &TimelineProperties) -> (Option<i64>, Option<i64>) {
    (t.StartTime().ok().map(|d| d.Duration), t.EndTime().ok().map(|d| d.Duration))
}

fn available_seek_range(t: &TimelineProperties, start: i64, end: i64) -> Option<SeekRange> {
    SeekRange::new(start, end, t.MinSeekTime().ok()?.Duration, t.MaxSeekTime().ok()?.Duration)
}

#[derive(Default)]
struct MediaEvents {
    wake: Wake,
    properties_changed: AtomicBool,
    selection_revision: AtomicU64,
    timeline_revision: AtomicU64,
    manager_revision: AtomicU64,
}

impl MediaEvents {
    fn signal(&self, properties_changed: bool) {
        if properties_changed {
            self.selection_revision.fetch_add(1, Ordering::AcqRel);
            self.properties_changed.store(true, Ordering::Release);
        }
        self.wake.signal();
    }

    fn manager_changed(&self) {
        self.manager_revision.fetch_add(1, Ordering::AcqRel);
        self.signal(false);
    }
}

static EVENTS: OnceLock<Arc<MediaEvents>> = OnceLock::new();

pub fn refresh() {
    if let Some(events) = EVENTS.get() {
        events.signal(false);
    }
}

fn session_wake<A>(
    events: Arc<MediaEvents>, properties_changed: bool,
) -> impl FnMut(&Option<Session>, &Option<A>) -> windows::core::Result<()> + Send + 'static {
    move |_, _| {
        events.signal(properties_changed);
        Ok(())
    }
}

fn subscribe(session: Session, events: &Arc<MediaEvents>) -> Subscriptions<Session, EventRegistrationToken> {
    let a = session.MediaPropertiesChanged(&TypedEventHandler::new(session_wake(events.clone(), true)));
    let b = session.PlaybackInfoChanged(&TypedEventHandler::new(session_wake(events.clone(), false)));
    let timeline = events.clone();
    let c = session.TimelinePropertiesChanged(&TypedEventHandler::new(move |_, _| {
        timeline.timeline_revision.fetch_add(1, Ordering::AcqRel);
        timeline.signal(false);
        Ok(())
    }));
    let mut handlers = Subscriptions::new(session);
    handlers.keep(a.ok(), |s, token| { let _ = s.RemoveMediaPropertiesChanged(token); });
    handlers.keep(b.ok(), |s, token| { let _ = s.RemovePlaybackInfoChanged(token); });
    handlers.keep(c.ok(), |s, token| { let _ = s.RemoveTimelinePropertiesChanged(token); });
    handlers
}

/// Watches the current media session on its own thread; `on_change` gets every change (None = nothing playing).
pub fn start(on_change: impl Fn(Option<Media>) + Send + 'static) {
    let events = EVENTS.get_or_init(|| Arc::new(MediaEvents::default())).clone();
    thread::spawn(move || {
        unsafe {
            let _ = RoInitialize(RO_INIT_MULTITHREADED);
        }
        let mgr = loop {
            match Manager::RequestAsync().and_then(|op| op.get()) {
                Ok(m) => break m,
                Err(e) => {
                    crate::logging::log(&format!("media: no session manager ({e}), retrying"));
                    thread::sleep(Duration::from_secs(30));
                }
            }
        };
        let event = events.clone();
        let current = mgr.CurrentSessionChanged(&TypedEventHandler::new(move |_, _| {
            event.manager_changed();
            Ok(())
        }));
        let event = events.clone();
        let list = mgr.SessionsChanged(&TypedEventHandler::new(move |_, _| {
            event.manager_changed();
            Ok(())
        }));
        let mut manager_handlers = Subscriptions::new(mgr.clone());
        manager_handlers.keep(current.ok(), |m, token| { let _ = m.RemoveCurrentSessionChanged(token); });
        manager_handlers.keep(list.ok(), |m, token| { let _ = m.RemoveSessionsChanged(token); });

        let commands = media::command_receiver();
        let mut selection = TrackSelection::default();
        let mut session: Option<Subscriptions<Session, EventRegistrationToken>> = None;
        let mut last: Option<Media> = None;
        let mut timeline_clock = None;
        let mut delivered: Option<Media> = None;
        let mut sent_none = false;
        let mut retry_art_at = None;
        let mut art_pending_until = None;
        let mut thumbnail = ThumbnailCache::default();
        let mut opaque_sources = std::collections::HashMap::new();
        let mut preview = None::<SeekPreview>;
        let mut fallback_cursor = 0;
        let mut discovered_revision = None;
        let mut queued = None;
        let mut unsettled = PendingCommands::new();
        loop {
            // Observe and dispatch on this thread so every command sees a fresh selection
            // and successive reads contribute evidence in order.
            unsettled.retain_unsettled(|op: &IAsyncOperation<bool>| {
                !matches!(op.Status(), Ok(AsyncStatus::Completed | AsyncStatus::Canceled | AsyncStatus::Error))
            });
            let manager_revision = events.manager_revision.load(Ordering::Acquire);
            if queued.is_none() { queued = commands.try_recv().ok(); }
            while let Some(pending) = queued.take_if(|pending| pending.expired(Instant::now())) {
                pending.command.reject();
                queued = commands.try_recv().ok();
            }
            let awaiting_preview = preview.as_ref().is_some_and(SeekPreview::awaiting_release);
            let discovery = discovered_revision != Some(manager_revision)
                || (!awaiting_preview && queued.is_none());
            let revision = events.selection_revision.load(Ordering::Acquire);
            let current = (!discovery).then(|| session.as_ref().map(|s| s.source().clone())).flatten()
                .or_else(|| mgr.GetCurrentSession().ok());
            let command = if !discovery && !current.as_ref().is_some_and(|s| unsettled.blocks(s)) {
                queued.take()
            } else {
                None
            };
            let refresh_art = command.is_none() && queued.is_none();
            let properties_changed = refresh_art && events.properties_changed.swap(false, Ordering::AcqRel);
            let show_browser = crate::app().settings.lock().unwrap().show_browser_media;
            let deadline = Instant::now() + SMTC_WAIT;
            let mut chosen = current.clone().and_then(|s| {
                read_basic(&s, show_browser, &mut opaque_sources, deadline).map(|basic| (s, basic))
            });
            let fallback = !chosen.as_ref().is_some_and(|(_, basic)| basic.playing);
            if discovery && (fallback || !unsettled.is_empty()) {
                let sessions: windows::core::Result<Vec<_>> = mgr.GetSessions().and_then(|list| {
                    (0..list.Size()?).map(|i| list.GetAt(i)).collect()
                });
                if let Ok(mut sessions) = sessions {
                    // Prune only from a complete roster read during this discovery.
                    if events.manager_revision.load(Ordering::Acquire) == manager_revision {
                        unsettled.retain_sessions(&sessions);
                    }
                    if fallback {
                        sessions.retain(|s| current.as_ref() != Some(s));
                        let deadline = Instant::now() + SMTC_WAIT;
                        scan_candidates(&sessions, &mut fallback_cursor, || Instant::now() >= deadline, |candidate| {
                            if let Some(basic) = read_basic(candidate, show_browser, &mut opaque_sources, deadline) {
                                if basic.playing || chosen.is_none() {
                                    let playing = basic.playing;
                                    chosen = Some((candidate.clone(), basic));
                                    return playing;
                                }
                            }
                            false
                        });
                    }
                }
            }
            if let Some(command) = command.filter(|_| chosen.is_none()) {
                // A failed metadata read cannot authorize a command. Let discovery
                // recover the selection without clearing its retained timeline evidence.
                command.command.reject();
                discovered_revision = None;
                continue;
            }
            if discovery { discovered_revision = Some(manager_revision); }
            let cur = chosen.as_ref().map(|(s, _)| s);
            if cur != session.as_ref().map(Subscriptions::source) {
                drop(session.take());
                session = cur.map(|s| subscribe(s.clone(), &events));
            }

            match chosen {
                None => {
                    selection.clear();
                    preview = None;
                    timeline_clock = None;
                    retry_art_at = None;
                    art_pending_until = None;
                    if !sent_none {
                        last = None;
                        delivered = None;
                        sent_none = true;
                        on_change(None);
                    }
                }
                Some((s, basic)) => {
                    let timeline_revision = || events.timeline_revision.load(Ordering::Acquire);
                    let ((timeline, track_id), timeline_before) = read_current_timeline(timeline_revision, || {
                        let timeline = read_timeline(&s, basic.can_seek);
                        let track_id = selection.observe(&s, &basic.title, &basic.artist, timeline.span);
                        (timeline, track_id)
                    });
                    let same_track = last.as_ref().is_some_and(|m| m.track_id == track_id);
                    if !same_track {
                        preview = None;
                        timeline_clock = None;
                        retry_art_at = None;
                        art_pending_until = Some(Instant::now() + INITIAL_ART_WAIT);
                    }
                    let span = selection.bounds();
                    let rate = if basic.playing { basic.rate.unwrap_or(1.0) } else { 0.0 };
                    let clock = timeline.clock(span, rate, timeline_clock);
                    timeline_clock = Some(clock);
                    let mut publish_seek = false;
                    let mut seek_readback = None;
                    if let Some(seek) = preview.take() {
                        let now = timeline.measured_at;
                        let sampled_ms = clock.playback.position_at(now);
                        let published_ms = delivered.as_ref().map_or(sampled_ms, |m| m.pos_at(now));
                        (preview, publish_seek, seek_readback) = seek.observe(
                            basic.playing, basic.rate, timeline.timeline_stamp, timeline.position_ticks, now,
                            (published_ms, sampled_ms),
                        );
                    }
                    if let Some(pending) = command {
                        let command = pending.command;
                        // A notification during the read can make this sample stale.
                        if !media::allows(pending, &selection, Instant::now()) || Instant::now() >= deadline
                            || events.manager_revision.load(Ordering::Acquire) != manager_revision
                            || events.selection_revision.load(Ordering::Acquire) != revision
                            || timeline_revision() != timeline_before
                            || pending.expired(Instant::now())
                        {
                            command.reject();
                        } else {
                            match dispatch_command(&s, &timeline, command, &mut preview) {
                                Dispatch::Rejected => command.reject(),
                                Dispatch::Accepted => {}
                                Dispatch::Unknown(operation) => unsettled.remember(s, operation),
                            }
                        }
                    }
                    let Reading { playing, title, artist, source, props, .. } = basic;
                    let TimelineReading { measured_at, seek_range, .. } = timeline;
                    // A player can replace a placeholder thumbnail without changing tracks.
                    let cached_art = last.as_ref().filter(|l| same_track && l.art_id != 0);
                    if properties_changed && cached_art.is_none() {
                        art_pending_until = Some(Instant::now() + INITIAL_ART_WAIT);
                    }
                    let retry_due = refresh_art && retry_art_at.is_some_and(|at| Instant::now() >= at);
                    let new_art = if refresh_art && (properties_changed || retry_due || cached_art.is_none()) {
                        read_thumbnail(&props).and_then(|bytes| thumbnail.read(&bytes))
                    } else {
                        None
                    };
                    if new_art.is_some() {
                        art_pending_until = None;
                    }
                    if new_art.is_some() || retry_due {
                        retry_art_at = None;
                    } else if properties_changed && cached_art.is_some() {
                        // Keep the current image and try once more after its
                        // replacement stream has had time to become readable.
                        retry_art_at.get_or_insert_with(|| Instant::now() + Duration::from_secs(1));
                    }
                    let m = Sample { playing, title, artist, source, seek_range, track_id, seek_readback,
                        dur_ms: span.duration_ms(), clock: clock.playback, position_known: true }
                        .with_art(new_art, cached_art, last.as_ref());
                    let changed = publish_seek || media::changed(&m, delivered.as_ref(), same_track, measured_at);
                    sent_none = false;
                    if changed {
                        delivered = Some(m.clone());
                        on_change(Some(m.clone()));
                    }
                    last = Some(m);
                }
            }

            if let Some(pending) = queued.filter(|_| discovery) {
                if events.manager_revision.load(Ordering::Acquire) != manager_revision {
                    // A command waiting on discovery gets one pass, even if the
                    // manager keeps switching sessions.
                    pending.command.reject();
                    queued = None;
                }
                continue;
            }
            if command.is_some() { continue; }
            let playing = last.as_ref().is_some_and(|m| m.playing);
            let mut delay = rescan_delay(Instant::now(), playing, art_pending_until, retry_art_at.filter(|_| refresh_art));
            if preview.as_ref().is_some_and(SeekPreview::awaiting_release) || queued.is_some() {
                delay = delay.min(Duration::from_millis(100));
            }
            events.wake.wait(delay);
        }
    });
}

enum Dispatch {
    Rejected,
    Accepted,
    Unknown(IAsyncOperation<bool>),
}

fn dispatch_command(s: &Session, reading: &TimelineReading, command: MediaCommand, preview: &mut Option<SeekPreview>) -> Dispatch {
    let started = Instant::now();
    let (operation, seek) = match command.resolve(reading.seek_range) {
        Some(Action::Key(key)) => {
            let operation = match key {
                MediaKey::PlayPause => s.TryTogglePlayPauseAsync(),
                MediaKey::Next => s.TrySkipNextAsync(),
                MediaKey::Prev => s.TrySkipPreviousAsync(),
            };
            (operation, None)
        }
        Some(Action::Seek { target, request_id }) => {
            (s.TryChangePlaybackPositionAsync(target), Some((target, request_id)))
        }
        None => return Dispatch::Rejected,
    };
    let Ok(operation) = operation else { return Dispatch::Rejected; };
    let (outcome, preview_at) = match await_smtc(&operation, started + SMTC_WAIT) {
        Some(Ok(true)) => (Dispatch::Accepted, Instant::now()),
        Some(_) => {
            if seek.is_some() { crate::logging::log("media: selected player did not accept seek"); }
            return Dispatch::Rejected;
        }
        None => {
            // Cancel is a request. Keep the operation until it reaches a
            // terminal status before sending another to this session.
            let _ = operation.Cancel();
            (Dispatch::Unknown(operation), started)
        }
    };
    if let Some((target, request_id)) = seek {
        *preview = Some(SeekPreview::new(preview.as_ref(), request_id, target,
            reading.timeline_stamp, reading.position_ticks, preview_at));
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opaque_windows_source_ids_get_a_readable_label() {
        assert_eq!(source_info("F0DC299D809B9700").1, "Media");
        assert_eq!(source_info("F0DC299D809B9700!Player").1, "Media");
        assert_eq!(source_info("Melodia.exe").1, "Melodia");
        assert!(source_info("Zen").0 == SourceKind::Browser);
    }

    #[test]
    fn browser_policy_keeps_music_apps_and_rejects_video() {
        let check = |id, video, show_browser| allow_media(source_info(id).0, video, show_browser);
        assert!(check("C:\\Apps\\Melodia.exe", false, false));
        assert!(!check("Spotify.exe", true, false));
        for browser in ["Chrome", "msedge", "Firefox", "Opera", "Brave"] {
            assert!(!check(browser, false, false));
            assert!(check(browser, false, true));
            assert!(!check(browser, true, true));
        }
    }
}
