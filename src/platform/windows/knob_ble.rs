//! Paired-knob GATT byte stream. The UI starts consent and the connection worker owns the link.
//! Selection, HELLO, and USB/firmware policy live above this transport.

use detent::wake::Wake;
use detent::ble_selection::{select_device, start_on_ui, PairedDevice};
use std::io::{self, ErrorKind, Read, Write};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, TryRecvError},
    Arc,
};
use std::thread;
use std::time::{Duration, Instant};
use windows::core::{GUID, HSTRING, RuntimeType};
use windows::Devices::Bluetooth::GenericAttributeProfile::{
    GattCharacteristic, GattClientCharacteristicConfigurationDescriptorValue as Cccd,
    GattCommunicationStatus, GattDeviceService, GattSession, GattValueChangedEventArgs,
    GattWriteOption,
};
use windows::Devices::Bluetooth::{BluetoothCacheMode, BluetoothConnectionStatus, BluetoothLEDevice};
use windows::Devices::Enumeration::{DeviceInformation, DeviceInformationKind};
use windows::Foundation::{AsyncStatus, EventRegistrationToken, IAsyncOperation, TypedEventHandler};
use windows::Storage::Streams::{DataReader, DataWriter};
use windows::Win32::System::WinRT::{
    RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED, RO_INIT_SINGLETHREADED, RO_INIT_TYPE,
};

use crate::knob_ble::{SERVICE_ID, RX_ID, TX_ID, MAX_CHUNK, CONNECT_TIMEOUT, WRITE_TIMEOUT};

const SERVICE: GUID = GUID::from_u128(SERVICE_ID);
const RX: GUID = GUID::from_u128(RX_ID);
const TX: GUID = GUID::from_u128(TX_ID);
pub const DEVICE_LIST_TITLE: &str = "Paired BLE devices";
pub const EMPTY_DEVICES: &str = "No paired BLE devices. Pair the knob in Windows first.";
pub const LOOKING_FOR_DEVICE: &str = "Looking for the paired Bluetooth knob…";
pub const CHOOSE_DEVICE: &str = "Choose a paired device to enable Bluetooth.";

const PERF_LOG: bool = option_env!("KNOB_PERF_LOG").is_some();

#[derive(Default)]
struct WriteTiming {
    elapsed_us: Vec<u64>,
    retries: u32,
    mtu: usize,
}

impl WriteTiming {
    fn record(&mut self, mtu: usize, elapsed: Duration, retry: bool) {
        if self.mtu != mtu { self.report(); }
        self.mtu = mtu;
        self.elapsed_us.push(elapsed.as_micros() as u64);
        self.retries += u32::from(retry);
        if self.elapsed_us.len() == 64 { self.report(); }
    }

    fn report(&mut self) {
        let n = self.elapsed_us.len();
        if n == 0 { return; }
        self.elapsed_us.sort_unstable();
        let percentile = |p: usize| self.elapsed_us[(p * n).div_ceil(100) - 1];
        crate::logging::log(&format!("knob_perf BLE write observed: mtu={} n={n} queue_full={} p50_us={} p95_us={}",
            self.mtu, self.retries, percentile(50), percentile(95)));
        self.elapsed_us.clear();
        self.retries = 0;
    }
}

fn win_error(e: windows::core::Error) -> io::Error {
    let kind = if e.code().0 as u32 == 0x80070005 { ErrorKind::PermissionDenied } else { ErrorKind::Other };
    io::Error::new(kind, e)
}

pub fn short_error(error: &io::Error) -> String {
    if error.kind() == ErrorKind::PermissionDenied {
        return "Windows denied Bluetooth access.".into();
    }
    if let Some(error) = error.get_ref().and_then(|source| source.downcast_ref::<windows::core::Error>()) {
        return format!("Windows Bluetooth error (0x{:08X}).", error.code().0 as u32);
    }
    error.to_string()
}

fn complete<T: RuntimeType + 'static>(op: IAsyncOperation<T>, deadline: Instant) -> io::Result<T> {
    complete_until(op, deadline, &mut || false)
}

fn complete_until<T: RuntimeType + 'static>(
    op: IAsyncOperation<T>, deadline: Instant, cancelled: &mut impl FnMut() -> bool,
) -> io::Result<T> {
    loop {
        if cancelled() {
            let _ = op.Cancel();
            return Err(io::Error::new(ErrorKind::Interrupted, "Bluetooth connection interrupted"));
        }
        if op.Status().map_err(win_error)? != AsyncStatus::Started {
            return op.GetResults().map_err(win_error);
        }
        if Instant::now() >= deadline {
            let _ = op.Cancel();
            return Err(io::Error::new(ErrorKind::TimedOut, "Windows GATT operation timed out"));
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn require_success(status: GattCommunicationStatus) -> io::Result<()> {
    if status == GattCommunicationStatus::Success { return Ok(()); }
    let kind = if status == GattCommunicationStatus::AccessDenied {
        ErrorKind::PermissionDenied
    } else if status == GattCommunicationStatus::Unreachable {
        ErrorKind::BrokenPipe
    } else {
        ErrorKind::Other
    };
    let reason = if status == GattCommunicationStatus::Unreachable {
        "Bluetooth device is unreachable.".into()
    } else {
        format!("Windows GATT status {}", status.0)
    };
    Err(io::Error::new(kind, reason))
}

pub(crate) struct Apartment;
impl Apartment {
    fn enter(mode: RO_INIT_TYPE) -> io::Result<Self> {
        unsafe { RoInitialize(mode) }.map_err(win_error)?;
        Ok(Self)
    }

    pub(crate) fn ui() -> io::Result<Self> {
        Self::enter(RO_INIT_SINGLETHREADED)
    }
}
impl Drop for Apartment {
    fn drop(&mut self) { unsafe { RoUninitialize() }; }
}

pub fn list_devices() -> io::Result<Vec<PairedDevice>> {
    let _apartment = Apartment::enter(RO_INIT_MULTITHREADED)?;
    paired_devices(Instant::now() + CONNECT_TIMEOUT, &mut || false)
}

struct DeviceOpen(Option<IAsyncOperation<BluetoothLEDevice>>);

impl Drop for DeviceOpen {
    fn drop(&mut self) {
        if let Some(op) = &self.0 {
            let _ = op.Cancel();
        }
    }
}

fn open_device(id: HSTRING, deadline: Instant, cancelled: &mut impl FnMut() -> bool) -> io::Result<BluetoothLEDevice> {
    // FromIdAsync can request first-use consent and must originate on the UI thread.
    let mut pending = start_on_ui(deadline, cancelled, |job| {
        slint::invoke_from_event_loop(job).map_err(io::Error::other)
    }, move || {
        BluetoothLEDevice::FromIdAsync(&id).map(|op| DeviceOpen(Some(op))).map_err(win_error)
    })?;
    complete_until(pending.0.take().unwrap(), deadline, cancelled)
}

fn paired_devices(deadline: Instant, cancelled: &mut impl FnMut() -> bool) -> io::Result<Vec<PairedDevice>> {
    let selector = BluetoothLEDevice::GetDeviceSelectorFromPairingState(true).map_err(win_error)?;
    let devices = complete_until(
        DeviceInformation::FindAllAsyncWithKindAqsFilterAndAdditionalProperties(
            &selector, None, DeviceInformationKind::AssociationEndpoint,
        ).map_err(win_error)?,
        deadline, cancelled,
    )?;
    let mut paired = Vec::new();
    for item in devices {
        if item.Pairing().and_then(|p| p.IsPaired()).map_err(win_error)? {
            let id = item.Id().map_err(win_error)?.to_string();
            let name = item.Name().map_err(win_error)?.to_string();
            if !id.is_empty() { paired.push(PairedDevice { id, name }); }
        }
    }
    Ok(paired)
}

fn characteristic(
    service: &GattDeviceService, id: GUID, deadline: Instant, cancelled: &mut impl FnMut() -> bool,
) -> io::Result<GattCharacteristic> {
    let found = complete_until(
        service.GetCharacteristicsForUuidWithCacheModeAsync(id, BluetoothCacheMode::Uncached)
            .map_err(win_error)?,
        deadline, cancelled,
    )?;
    require_success(found.Status().map_err(win_error)?)?;
    let chars = found.Characteristics().map_err(win_error)?;
    if chars.Size().map_err(win_error)? != 1 {
        return Err(io::Error::new(ErrorKind::NotFound, "missing or ambiguous knob characteristic"));
    }
    chars.GetAt(0).map_err(win_error)
}

struct Notifications {
    characteristic: GattCharacteristic,
    token: EventRegistrationToken,
    enabled: bool,
}
impl Drop for Notifications {
    fn drop(&mut self) {
        let _ = self.characteristic.RemoveValueChanged(self.token);
        if self.enabled {
            if let Ok(op) = self.characteristic.WriteClientCharacteristicConfigurationDescriptorAsync(Cccd::None) {
                let _ = complete(op, Instant::now() + Duration::from_millis(500));
            }
        }
    }
}

pub struct GattPort {
    write_timing: WriteTiming,
    _notifications: Notifications,
    rx: GattCharacteristic,
    session: GattSession,
    _service: GattDeviceService,
    device: BluetoothLEDevice,
    incoming: Receiver<Vec<u8>>,
    wake: Arc<Wake>,
    bad_stream: Arc<AtomicBool>,
    partial: Vec<u8>,
    offset: usize,
    // Release WinRT handles before balancing RoInitialize.
    _apartment: Apartment,
}

impl GattPort {
    /// Open the paired device selected by its exact Windows ID, or the only
    /// paired device named Knob. Never pair or pick among ambiguous matches.
    pub fn open(selected_id: Option<&str>, cancelled: &mut impl FnMut() -> bool, wake: Arc<Wake>) -> io::Result<Self> {
        let apartment = Apartment::enter(RO_INIT_MULTITHREADED)?;
        let deadline = Instant::now() + CONNECT_TIMEOUT;
        let devices = paired_devices(deadline, cancelled)?;
        let selected = select_device(&devices, selected_id).map_err(|reason| io::Error::new(ErrorKind::NotFound, reason))?;
        let id = HSTRING::from(selected.id.as_str());
        let device = open_device(id, deadline, cancelled)?;
        // Windows can reject an uncached service lookup on the paired knob.
        // Characteristic discovery and the protocol handshake still use the live link.
        let found = complete_until(
            device.GetGattServicesForUuidWithCacheModeAsync(SERVICE, BluetoothCacheMode::Cached)
                .map_err(win_error)?,
            deadline, cancelled,
        )?;
        require_success(found.Status().map_err(win_error)?)?;
        let services = found.Services().map_err(win_error)?;
        if services.Size().map_err(win_error)? != 1 {
            return Err(io::Error::new(ErrorKind::NotFound, "missing or ambiguous knob BLE service"));
        }
        let service = services.GetAt(0).map_err(win_error)?;
        let rx = characteristic(&service, RX, deadline, cancelled)?;
        let tx = characteristic(&service, TX, deadline, cancelled)?;
        let session = service.Session().map_err(win_error)?;
        let (queue, incoming) = mpsc::sync_channel(32);
        let bad_stream = Arc::new(AtomicBool::new(false));
        let failed = bad_stream.clone();
        let notify = wake.clone();
        let token = tx.ValueChanged(&TypedEventHandler::new(
            move |_, args: &Option<GattValueChangedEventArgs>| {
                let received = (|| {
                    let args = args.as_ref()?;
                    let buffer = args.CharacteristicValue().ok()?;
                    let len = buffer.Length().ok()? as usize;
                    if len == 0 || len > MAX_CHUNK { return None; }
                    let mut chunk = vec![0; len];
                    DataReader::FromBuffer(&buffer).ok()?.ReadBytes(&mut chunk).ok()?;
                    queue.try_send(chunk).ok()
                })();
                if received.is_none() {
                    // Dropped bytes invalidate the stream. Close/reconnect
                    // instead of trusting later chunks after a gap.
                    failed.store(true, Ordering::Relaxed);
                }
                notify.signal();
                Ok(())
            },
        )).map_err(win_error)?;
        let mut notifications = Notifications { characteristic: tx, token, enabled: false };
        let subscribe = notifications.characteristic.WriteClientCharacteristicConfigurationDescriptorAsync(Cccd::Notify)
            .map_err(win_error)?;
        notifications.enabled = true; // clean up even if USB wins just as the write completes
        require_success(complete_until(subscribe, deadline, cancelled)?)?;
        Ok(Self { write_timing: WriteTiming::default(), _notifications: notifications, rx, session, _service: service, device, incoming,
                  wake, bad_stream, partial: Vec::new(), offset: 0, _apartment: apartment })
    }
}

impl Read for GattPort {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() { return Ok(0); }
        if self.bad_stream.load(Ordering::Relaxed) {
            return Err(io::Error::new(ErrorKind::BrokenPipe, "invalid or dropped BLE notification"));
        }
        match copy_notifications(&self.incoming, &mut self.partial, &mut self.offset, out) {
            Ok(count) => {
                if count == out.len() {
                    self.wake.signal(); // Session may have more than one buffer of input.
                }
                Ok(count)
            }
            Err(TryRecvError::Empty) if self.device.ConnectionStatus().map_err(win_error)?
                == BluetoothConnectionStatus::Connected =>
                Err(io::Error::new(ErrorKind::TimedOut, "no BLE bytes waiting")),
            Err(_) => Err(io::Error::new(ErrorKind::BrokenPipe, "the BLE knob disconnected")),
        }
    }
}

fn copy_notifications(queue: &Receiver<Vec<u8>>, partial: &mut Vec<u8>, offset: &mut usize,
                      out: &mut [u8]) -> Result<usize, TryRecvError> {
    let mut filled = 0;
    while filled < out.len() {
        if *offset == partial.len() {
            match queue.try_recv() {
                Ok(chunk) => *partial = chunk,
                Err(_) if filled > 0 => break,
                Err(error) => return Err(error),
            }
            *offset = 0;
        }
        let count = (out.len() - filled).min(partial.len() - *offset);
        out[filled..filled + count].copy_from_slice(&partial[*offset..*offset + count]);
        *offset += count;
        filled += count;
    }
    Ok(filled)
}

impl Drop for WriteTiming {
    fn drop(&mut self) { self.report(); }
}

impl Write for GattPort {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.is_empty() { return Ok(0); }
        let mtu = self.session.MaxPduSize().map_err(win_error)? as usize;
        let len = bytes.len().min(mtu.saturating_sub(3)).min(MAX_CHUNK);
        if len == 0 { return Err(io::Error::new(ErrorKind::InvalidData, "invalid GATT MTU")); }
        let writer = DataWriter::new().map_err(win_error)?;
        writer.WriteBytes(&bytes[..len]).map_err(win_error)?;
        let value = writer.DetachBuffer().map_err(win_error)?;
        let deadline = Instant::now() + WRITE_TIMEOUT;
        loop {
            let started = PERF_LOG.then(Instant::now);
            let reply = complete(
                self.rx.WriteValueWithResultAndOptionAsync(&value, GattWriteOption::WriteWithResponse)
                    .map_err(win_error)?,
                deadline,
            )?;
            let status = reply.Status().map_err(win_error)?;
            // 0x11 = insufficient resources. The device explicitly rejected
            // the entire fragment, so repeating it cannot duplicate bytes.
            let queue_full = status == GattCommunicationStatus::ProtocolError
                && reply.ProtocolError().and_then(|error| error.Value()).ok() == Some(0x11);
            if let Some(start) = started { self.write_timing.record(mtu, start.elapsed(), queue_full); }
            if queue_full {
                if Instant::now() >= deadline {
                    return Err(io::Error::new(ErrorKind::TimedOut, "the knob's BLE receive queue stayed full"));
                }
                thread::sleep(Duration::from_millis(10));
                continue;
            }
            require_success(status)?;
            return Ok(len);
        }
    }

    fn flush(&mut self) -> io::Result<()> { Ok(()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combines_notifications_and_preserves_partial_fragment() {
        let (tx, rx) = mpsc::sync_channel(3);
        tx.send(vec![1, 2]).unwrap();
        tx.send(vec![3]).unwrap();
        tx.send(vec![4, 5, 6]).unwrap();
        let (mut pending, mut offset) = (Vec::new(), 0);
        let mut out = [0; 4];
        assert_eq!(copy_notifications(&rx, &mut pending, &mut offset, &mut out), Ok(4));
        assert_eq!(out, [1, 2, 3, 4]);
        assert_eq!(copy_notifications(&rx, &mut pending, &mut offset, &mut out), Ok(2));
        assert_eq!(&out[..2], &[5, 6]);
        assert_eq!(copy_notifications(&rx, &mut pending, &mut offset, &mut out), Err(TryRecvError::Empty));
    }
}
