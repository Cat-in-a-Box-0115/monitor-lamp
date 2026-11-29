use std::io::{self, ErrorKind};
use std::sync::{atomic::{AtomicBool, Ordering}, mpsc, Arc};
use std::time::{Duration, Instant};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PairedDevice {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Preference<'a> {
    Disabled,
    Automatic,
    Exact(&'a str),
}

pub fn preference<'a>(
    saved: Option<&'a str>, env_id: Option<&'a str>, env_enabled: bool, wired_override: bool,
) -> Preference<'a> {
    let saved = saved.filter(|id| !id.is_empty());
    if wired_override || (saved.is_none() && !env_enabled) {
        return Preference::Disabled;
    }
    env_id.filter(|id| !id.is_empty()).or(saved).map_or(Preference::Automatic, Preference::Exact)
}

pub fn select_device<'a>(devices: &'a [PairedDevice], id: Option<&str>) -> Result<&'a PairedDevice, &'static str> {
    if let Some(id) = id {
        return devices.iter().find(|device| device.id == id)
            .ok_or("Selected device is no longer paired in Windows.");
    }
    select_named_knob(devices).map_err(|error| match error {
        NamedKnobError::Missing => "No paired Bluetooth knob found.",
        NamedKnobError::Ambiguous => "Several knobs are paired. Choose one in Settings.",
    })
}

pub enum NamedKnobError {
    Missing,
    Ambiguous,
}

pub fn select_named_knob(devices: &[PairedDevice]) -> Result<&PairedDevice, NamedKnobError> {
    let mut knobs = devices.iter().filter(|device| device.name.eq_ignore_ascii_case("Knob"));
    let first = knobs.next().ok_or(NamedKnobError::Missing)?;
    if knobs.next().is_some() {
        return Err(NamedKnobError::Ambiguous);
    }
    Ok(first)
}

/// Launch the consent operation on the UI loop while the connection worker
/// stays free to notice USB or a new device selection.
pub fn start_on_ui<T: Send + 'static>(
    deadline: Instant,
    cancelled: &mut impl FnMut() -> bool,
    dispatch: impl FnOnce(Box<dyn FnOnce() + Send>) -> io::Result<()>,
    launch: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    let (tx, rx) = mpsc::sync_channel(1);
    let waiting = Arc::new(AtomicBool::new(true));
    let queued = waiting.clone();
    dispatch(Box::new(move || {
        if queued.load(Ordering::Acquire) && Instant::now() < deadline {
            let _ = tx.send(launch());
        }
    }))?;
    let result = loop {
        if cancelled() {
            break Err(io::Error::new(ErrorKind::Interrupted, "Bluetooth connection interrupted"));
        }
        let time_left = deadline.saturating_duration_since(Instant::now());
        if time_left.is_zero() {
            break Err(io::Error::new(ErrorKind::TimedOut, "Windows Bluetooth consent timed out"));
        }
        match rx.recv_timeout(time_left.min(Duration::from_millis(10))) {
            Ok(started) => break started,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                break Err(io::Error::new(ErrorKind::Interrupted, "Bluetooth consent could not start"));
            }
        }
    };
    waiting.store(false, Ordering::Release);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remembered_selection_preserves_exact_id_and_testing_overrides() {
        assert_eq!(preference(None, None, false, false), Preference::Disabled);
        assert_eq!(preference(None, None, true, false), Preference::Automatic);
        assert_eq!(preference(Some("Id A"), None, false, false), Preference::Exact("Id A"));
        assert_eq!(preference(Some("Id A"), Some("Id B"), true, false), Preference::Exact("Id B"));
        assert_eq!(preference(Some("Id A"), Some("Id B"), true, true), Preference::Disabled);
        assert_eq!(preference(Some("Id A"), Some(""), true, false), Preference::Exact("Id A"));
    }

    #[test]
    fn paired_selection_rejects_a_missing_exact_id_and_ambiguous_automatic_matches() {
        let devices = [
            PairedDevice { id: "Id A".into(), name: "Knob".into() },
            PairedDevice { id: "Id B".into(), name: "knob".into() },
        ];
        assert_eq!(select_device(&devices, Some("Id B")), Ok(&devices[1]));
        assert!(select_device(&devices, Some("id b")).is_err());
        assert!(select_device(&devices, Some("Id C")).is_err());
        assert!(select_device(&devices, None).is_err());
        assert_eq!(select_device(&devices[..1], None), Ok(&devices[0]));

        let settings: crate::settings::Settings = serde_json::from_str(r#"{"bleDeviceId":"Id B"}"#).unwrap();
        assert_eq!(settings.ble_device_id.as_deref(), Some("Id B"));
        let previous: crate::settings::Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(previous.ble_device_id, None);
    }

    #[test]
    fn consent_starts_on_the_dispatch_thread_and_skips_abandoned_work() {
        let ui_thread = std::thread::current().id();
        let (dispatch, queued) = mpsc::channel();
        let worker = std::thread::spawn(move || start_on_ui(
            Instant::now() + Duration::from_secs(5),
            &mut || false,
            |job| { dispatch.send(job).unwrap(); Ok(()) },
            move || {
                assert_eq!(std::thread::current().id(), ui_thread);
                Ok(42)
            },
        ));
        queued.recv().unwrap()();
        assert_eq!(worker.join().unwrap().unwrap(), 42);

        let (dispatch, queued) = mpsc::channel();
        let cancelled = start_on_ui(
            Instant::now() + Duration::from_secs(5),
            &mut || true,
            |job| { dispatch.send(job).unwrap(); Ok(()) },
            || -> io::Result<()> { panic!("stale Bluetooth consent must not start") },
        );
        assert_eq!(cancelled.unwrap_err().kind(), ErrorKind::Interrupted);
        queued.recv().unwrap()();
    }
}
