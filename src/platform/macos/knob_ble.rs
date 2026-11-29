use crate::knob_ble::{CONNECT_TIMEOUT, MAX_CHUNK, RX_ID, SERVICE_ID, TX_ID, WRITE_TIMEOUT};
use detent::{ble_selection::{select_named_knob, NamedKnobError, PairedDevice}, wake::Wake};
use std::ffi::{c_char, c_void, CStr, CString};
use std::io::{self, ErrorKind, Read, Write};
use std::ptr::{self, NonNull};
use std::sync::Arc;
use std::time::{Duration, Instant};

const SCAN_TIME: Duration = Duration::from_secs(3);
const POLL: Duration = Duration::from_millis(100);
type DeviceCallback = extern "C" fn(*mut c_void, *const c_char, *const c_char);

extern "C" {
    fn detent_ble_start(
        service: *const c_char,
        rx: *const c_char,
        tx: *const c_char,
        wake: *const c_void,
        notify: extern "C" fn(*const c_void),
        release: extern "C" fn(*const c_void),
    ) -> *mut c_void;
    fn detent_ble_close(handle: *mut c_void);
    fn detent_ble_state(handle: *mut c_void, connected: bool, error: *mut *mut c_char) -> i32;
    fn detent_ble_devices(handle: *mut c_void, context: *mut c_void, add: DeviceCallback);
    fn detent_ble_connect(handle: *mut c_void, id: *const c_char) -> bool;
    fn detent_ble_read(handle: *mut c_void, out: *mut u8, size: usize) -> isize;
    fn detent_ble_write(handle: *mut c_void, bytes: *const u8, size: usize) -> usize;
    fn detent_ble_write_result(handle: *mut c_void) -> i32;
}

pub const DEVICE_LIST_TITLE: &str = "Nearby Bluetooth knobs";
pub const EMPTY_DEVICES: &str = "No nearby knobs. Enable Bluetooth pairing on the knob and scan again.";
pub const LOOKING_FOR_DEVICE: &str = "Looking for the Bluetooth knob…";
pub const CHOOSE_DEVICE: &str = "Scan for a knob to enable Bluetooth.";

pub fn short_error(error: &io::Error) -> String {
    error.to_string()
}

fn uuid(id: u128) -> CString {
    let hex = format!("{id:032X}");
    CString::new(format!("{}-{}-{}-{}-{}", &hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..])).unwrap()
}

extern "C" fn signal(wake: *const c_void) {
    unsafe { &*wake.cast::<Wake>() }.signal();
}

extern "C" fn release(wake: *const c_void) {
    drop(unsafe { Arc::from_raw(wake.cast::<Wake>()) });
}

pub struct GattPort {
    handle: NonNull<c_void>,
    wake: Arc<Wake>,
}

impl GattPort {
    fn scan(wake: Arc<Wake>) -> Self {
        let (service, rx, tx) = (uuid(SERVICE_ID), uuid(RX_ID), uuid(TX_ID));
        // CoreBluetooth owns this extra Arc until the delegate is destroyed.
        let handle = unsafe {
            detent_ble_start(service.as_ptr(), rx.as_ptr(), tx.as_ptr(), Arc::into_raw(wake.clone()).cast(), signal, release)
        };
        Self { handle: NonNull::new(handle).expect("CoreBluetooth delegate"), wake }
    }

    fn state(&self, connected: bool) -> io::Result<bool> {
        let mut error = ptr::null_mut();
        match unsafe { detent_ble_state(self.handle.as_ptr(), connected, &mut error) } {
            1 => Ok(true),
            0 => Ok(false),
            _ => Err(io::Error::other(unsafe { super::desktop::take_string(error) }
                .unwrap_or_else(|| "Bluetooth connection closed.".into()))),
        }
    }

    fn wait_until(
        &self,
        deadline: Instant,
        cancelled: &mut impl FnMut() -> bool,
        mut check: impl FnMut() -> io::Result<bool>,
    ) -> io::Result<()> {
        while Instant::now() < deadline {
            if cancelled() {
                return Err(io::Error::new(ErrorKind::Interrupted, "Bluetooth selection changed"));
            }
            if check()? { return Ok(()); }
            self.wake.wait(POLL.min(deadline.saturating_duration_since(Instant::now())));
        }
        Err(io::Error::new(ErrorKind::TimedOut, "Timed out waiting for the Bluetooth knob."))
    }

    fn devices(&self) -> Vec<PairedDevice> {
        extern "C" fn add(context: *mut c_void, id: *const c_char, name: *const c_char) {
            // detent_ble_devices calls synchronously and never retains the context.
            unsafe {
                let devices = &mut *context.cast::<Vec<PairedDevice>>();
                devices.push(PairedDevice {
                    id: CStr::from_ptr(id).to_string_lossy().into_owned(),
                    name: CStr::from_ptr(name).to_string_lossy().into_owned(),
                });
            }
        }
        let mut devices = Vec::new();
        unsafe { detent_ble_devices(self.handle.as_ptr(), (&mut devices as *mut Vec<PairedDevice>).cast(), add) };
        devices
    }

    fn collect_devices(&self, deadline: Instant, cancelled: &mut impl FnMut() -> bool) -> io::Result<Vec<PairedDevice>> {
        let done = (Instant::now() + SCAN_TIME).min(deadline);
        self.wait_until(deadline, cancelled, || {
            self.state(false)?;
            Ok(Instant::now() >= done)
        })?;
        Ok(self.devices())
    }

    pub fn open(id: Option<&str>, cancelled: &mut impl FnMut() -> bool, wake: Arc<Wake>) -> io::Result<Self> {
        let port = Self::scan(wake);
        let deadline = Instant::now() + CONNECT_TIMEOUT;
        port.wait_until(deadline, cancelled, || port.state(false))?;
        let device = if let Some(id) = id {
            id.to_owned()
        } else {
            let scanned = port.collect_devices(deadline, cancelled)?;
            select_named_knob(&scanned).map_err(|error| io::Error::new(ErrorKind::NotFound, match error {
                NamedKnobError::Missing => EMPTY_DEVICES,
                NamedKnobError::Ambiguous => "Several Bluetooth knobs are nearby. Choose one in Settings.",
            }))?.id.clone()
        };
        let device = CString::new(device)?;
        port.wait_until(deadline, cancelled, || {
            port.state(false)?;
            Ok(unsafe { detent_ble_connect(port.handle.as_ptr(), device.as_ptr()) })
        })?;
        port.wait_until(deadline, cancelled, || port.state(true))?;
        Ok(port)
    }
}

pub fn list_devices() -> io::Result<Vec<PairedDevice>> {
    let port = GattPort::scan(Arc::new(Wake::default()));
    let deadline = Instant::now() + CONNECT_TIMEOUT;
    port.wait_until(deadline, &mut || false, || port.state(false))?;
    port.collect_devices(deadline, &mut || false)
}

impl Read for GattPort {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() { return Ok(0); }
        match unsafe { detent_ble_read(self.handle.as_ptr(), out.as_mut_ptr(), out.len()) } {
            n if n > 0 => Ok(n as usize),
            0 => Err(io::Error::new(ErrorKind::TimedOut, "no BLE bytes waiting")),
            _ => Err(self.state(true).err().unwrap_or_else(|| io::Error::new(ErrorKind::BrokenPipe, "Bluetooth link closed."))),
        }
    }
}

impl Write for GattPort {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.is_empty() { return Ok(0); }
        let deadline = Instant::now() + WRITE_TIMEOUT;
        loop {
            let count = unsafe { detent_ble_write(self.handle.as_ptr(), bytes.as_ptr(), bytes.len().min(MAX_CHUNK)) };
            if count == 0 {
                self.state(true)?;
                return Err(io::Error::new(ErrorKind::BrokenPipe, "Bluetooth cannot accept writes."));
            }
            let mut result = 0;
            self.wait_until(deadline, &mut || false, || {
                result = unsafe { detent_ble_write_result(self.handle.as_ptr()) };
                Ok(result != 0)
            })?;
            match result {
                1 => return Ok(count),
                2 if Instant::now() + Duration::from_millis(10) < deadline => {
                    // The knob explicitly rejected the entire fragment. Resending cannot duplicate bytes.
                    std::thread::sleep(Duration::from_millis(10));
                }
                2 => return Err(io::Error::new(ErrorKind::TimedOut, "The knob’s Bluetooth receive queue is full.")),
                _ => return Err(self.state(true).err().unwrap_or_else(|| io::Error::new(ErrorKind::BrokenPipe, "Bluetooth write failed."))),
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> { Ok(()) }
}

impl Drop for GattPort {
    fn drop(&mut self) {
        unsafe { detent_ble_close(self.handle.as_ptr()) };
    }
}
