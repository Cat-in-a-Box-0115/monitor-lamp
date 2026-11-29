use crate::Popup;
use detent::popup_position::WorkArea;
use slint::{ComponentHandle, PhysicalPosition};
use std::cell::Cell;
use windows_sys::Win32::Foundation::{HWND, POINT};
use windows_sys::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, SetForegroundWindow};


pub type Anchor = (WorkArea, (i32, i32));

thread_local! {
    static HWND_CACHE: Cell<Option<HWND>> = const { Cell::new(None) };
}

pub fn anchor(click: (i32, i32)) -> Option<Anchor> {
    Some((work_area(click)?, click))
}

pub fn activate(_: &Popup) {
    if let Some(h) = hwnd() {
        unsafe { SetForegroundWindow(h) };
    }
}

pub fn away(_: &Popup) -> bool {
    let fg = unsafe { GetForegroundWindow() };
    hwnd().map_or(false, |h| fg != h)
}

fn hwnd() -> Option<HWND> {
    HWND_CACHE.with(|c| {
        if c.get().is_none() {
            c.set(super::desktop::find_own_window("Detent popup"));
        }
        c.get()
    })
}

fn work_area((x, y): (i32, i32)) -> Option<WorkArea> {
    let monitor = unsafe { MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST) };
    let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..unsafe { std::mem::zeroed() } };
    if unsafe { GetMonitorInfoW(monitor, &mut info) } == 0 {
        return None;
    }
    let area = info.rcWork;
    Some(WorkArea { left: area.left, top: area.top, right: area.right, bottom: area.bottom })
}

pub fn place(p: &Popup, (area, click): Anchor) {
    let window = p.window();
    let (x, y) = area.popup_origin(click, (p.get_popup_width(), p.get_popup_height()), window.scale_factor());
    let position = PhysicalPosition::new(x, y);
    if window.position() != position {
        window.set_position(position);
    }
}
