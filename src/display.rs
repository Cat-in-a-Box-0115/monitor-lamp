// Monitor brightness over DDC/CI (VCP code 0x10), for every monitor that supports it. DDC is slow (tens of ms
// per call), so one thread does it: a read at start and every minute, and the latest requested level when the
// knob or the popup moves it.

use std::sync::mpsc::{self, Sender};
use std::thread;
use std::time::Duration;
use windows_sys::Win32::Devices::Display::{
    DestroyPhysicalMonitors, GetNumberOfPhysicalMonitorsFromHMONITOR, GetPhysicalMonitorsFromHMONITOR,
    GetVCPFeatureAndVCPFeatureReply, SetVCPFeature, PHYSICAL_MONITOR,
};
use windows_sys::Win32::Foundation::{BOOL, LPARAM, RECT};
use windows_sys::Win32::Graphics::Gdi::{EnumDisplayMonitors, HDC, HMONITOR};

const VCP_BRIGHTNESS: u8 = 0x10;

unsafe extern "system" fn each(h: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> BOOL {
    (*(data as *mut Vec<HMONITOR>)).push(h);
    1
}

/// Runs `f` on every physical monitor, then releases them
fn with_monitors(mut f: impl FnMut(PHYSICAL_MONITOR)) {
    unsafe {
        let mut handles: Vec<HMONITOR> = Vec::new();
        EnumDisplayMonitors(std::ptr::null_mut(), std::ptr::null(), Some(each), &mut handles as *mut _ as LPARAM);
        for h in handles {
            let mut n = 0u32;
            if GetNumberOfPhysicalMonitorsFromHMONITOR(h, &mut n) == 0 || n == 0 {
                continue;
            }
            let mut mons: Vec<PHYSICAL_MONITOR> = vec![std::mem::zeroed(); n as usize];
            if GetPhysicalMonitorsFromHMONITOR(h, n, mons.as_mut_ptr()) == 0 {
                continue;
            }
            for m in &mons {
                f(*m);
            }
            DestroyPhysicalMonitors(n, mons.as_ptr());
        }
    }
}

/// (current, maximum) brightness of one monitor, if it answers DDC/CI
fn get(m: PHYSICAL_MONITOR) -> Option<(u32, u32)> {
    let (mut cur, mut max) = (0u32, 0u32);
    let ok = unsafe { GetVCPFeatureAndVCPFeatureReply(m.hPhysicalMonitor, VCP_BRIGHTNESS, std::ptr::null_mut(), &mut cur, &mut max) };
    (ok != 0 && max > 0).then_some((cur, max))
}

/// The first DDC monitor's brightness in %, or None when no monitor takes DDC/CI
fn read() -> Option<u8> {
    let mut out = None;
    with_monitors(|m| {
        if out.is_none() {
            out = get(m).map(|(c, mx)| {
                let max = u64::from(mx);
                ((u64::from(c) * 100 + max / 2) / max).min(100) as u8
            });
        }
    });
    out
}

/// Sets every DDC monitor. The worker reads back the level that was applied.
fn set(pct: u8) {
    with_monitors(|m| {
        if let Some((_, max)) = get(m) {
            let value = ((u64::from(pct) * u64::from(max) + 50) / 100) as u32;
            unsafe { SetVCPFeature(m.hPhysicalMonitor, VCP_BRIGHTNESS, value) };
        }
    });
}

/// Starts the monitor thread; send levels (0-100) to the returned sender. `on_change` gets the level at start,
/// after every change, and when someone changes it on the monitor itself.
pub fn start(on_change: impl Fn(Option<u8>) + Send + 'static) -> Sender<u8> {
    let (tx, rx) = mpsc::channel::<u8>();
    thread::spawn(move || {
        let mut first = true;
        detent::monitor::run_with_timing(
            &rx,
            Duration::from_secs(60),
            Duration::from_millis(50),
            Duration::from_millis(600),
            read,
            set,
            |level| {
                if first {
                    crate::winutil::log(&format!("monitor: {}", level.map_or("no DDC/CI brightness".into(), |b| format!("brightness {b}%"))));
                    first = false;
                }
                on_change(level);
            },
        );
    });
    tx
}
