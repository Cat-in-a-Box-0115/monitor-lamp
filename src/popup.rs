// The tray popup: opens above the tray on a left click, mirrors the window's lamp state while open,
// and hides when it loses focus (like Windows' own volume flyout).

use crate::{app, AppWindow, Popup};
use slint::{ComponentHandle, PhysicalPosition, Timer, TimerMode};
use detent::popup_position::WorkArea;
use detent::popup_seek::{Scrubber, Timeline};
use std::cell::Cell;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{HWND, POINT};
use windows_sys::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, SetForegroundWindow};

thread_local! {
    static TIMER: Timer = Timer::default();
    static HWND_CACHE: Cell<Option<HWND>> = const { Cell::new(None) };
    static HIDDEN_AT: Cell<Option<Instant>> = const { Cell::new(None) };
    static AWAY_TICKS: Cell<u32> = const { Cell::new(0) };
    static SEEK: std::cell::RefCell<Scrubber> = std::cell::RefCell::new(Scrubber::default());
}

fn hwnd() -> Option<HWND> {
    HWND_CACHE.with(|c| {
        if c.get().is_none() {
            c.set(crate::winutil::find_own_window("Detent popup"));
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

fn place(p: &Popup, area: WorkArea, click: (i32, i32)) {
    let window = p.window();
    let (x, y) = area.popup_origin(click, (p.get_popup_width(), p.get_popup_height()), window.scale_factor());
    let position = PhysicalPosition::new(x, y);
    if window.position() != position {
        window.set_position(position);
    }
}

/// Copies the lamp state from the window (which the rest of the app keeps current)
pub fn mirror(p: &Popup, ui: &AppWindow) {
    p.set_main_on(ui.get_main_on());
    p.set_bg_on(ui.get_bg_on());
    p.set_auto_on(ui.get_auto_active());
    p.set_auto_resume(ui.get_auto_resume());
    p.set_desk_dot(ui.get_main_tint());
    p.set_bg_dot(ui.get_bg_color());
    let state = if ui.get_mode() == 2 && ui.get_sync_running() {
        "sync"
    } else if ui.get_mode() == 1 && !ui.get_active_flow().is_empty() {
        "flow"
    } else if ui.get_mode() == 3 {
        "album"
    } else {
        "on"
    };
    p.set_bg_state(state.into());
    // Don't move a slider under the user's finger
    if app().last_input.lock().unwrap().elapsed() > Duration::from_secs(1) {
        p.set_bright(ui.get_main_bright());
        p.set_temp(ui.get_main_temp());
    }
}

pub fn set_seek_timeline(p: &Popup, timeline: Option<Timeline>, confirmed: Option<u64>) {
    let visible = SEEK.with(|seek| {
        let mut seek = seek.borrow_mut();
        seek.update(timeline, confirmed);
        seek.visible()
    });
    refresh_seek(p);
    p.set_can_seek(visible);
}

fn refresh_seek(p: &Popup) {
    if let Some((range, position)) = SEEK.with(|seek| seek.borrow().display(Instant::now())) {
        let (first, last) = range.milliseconds();
        p.set_seek_minimum(first as f32);
        p.set_seek_maximum(last as f32);
        p.set_seek_position(position as f32);
    }
}

pub fn start_seek() { SEEK.with(|seek| seek.borrow_mut().start()); }

pub fn cancel_seek(p: &Popup) {
    SEEK.with(|seek| seek.borrow_mut().cancel());
    refresh_seek(p);
}

pub fn finish_seek(p: &Popup, position: f32) {
    if let Some(target) = SEEK.with(|seek| seek.borrow_mut().release(position.round() as u32, Instant::now())) {
        if !crate::media::seek_popup(target) {
            SEEK.with(|seek| seek.borrow_mut().reject(target.request_id));
        }
    }
    refresh_seek(p);
}

pub fn reject_seek(request_id: u64) {
    SEEK.with(|seek| seek.borrow_mut().reject(request_id));
    if let Some(p) = app().popup.upgrade() {
        refresh_seek(&p);
    }
}

pub fn hide(p: &Popup) {
    cancel_seek(p);
    let _ = p.hide();
    HIDDEN_AT.with(|h| h.set(Some(Instant::now())));
    TIMER.with(|t| t.stop());
}

/// Tray left click: open, or close if open
pub fn toggle(p: &Popup, ui: &AppWindow, click: (i32, i32)) {
    if p.window().is_visible() {
        hide(p);
        return;
    }
    // The click that took focus away from the popup also lands here: don't reopen it
    if HIDDEN_AT.with(|h| h.get()).is_some_and(|t| t.elapsed() < Duration::from_millis(300)) {
        return;
    }
    mirror(p, ui);
    refresh_seek(p);
    // The window may have been hidden for hours: read the lamp now, and every few seconds while open
    crate::refresh_shown_state();
    let area = work_area(click);
    if let Some(area) = area {
        place(p, area, click);
    }
    let _ = p.show();
    if let Some(area) = area {
        place(p, area, click);
    }
    if let Some(h) = hwnd() {
        unsafe { SetForegroundWindow(h) };
    }
    p.invoke_focus_first();
    AWAY_TICKS.with(|a| a.set(0));
    let (pw, uw) = (p.as_weak(), ui.as_weak());
    let ticks = Cell::new(0u32);
    TIMER.with(|t| {
        t.start(TimerMode::Repeated, Duration::from_millis(150), move || {
            let (Some(p), Some(ui)) = (pw.upgrade(), uw.upgrade()) else { return };
            ticks.set(ticks.get() + 1);
            if ticks.get() % 20 == 0 {
                crate::refresh_shown_state();
            }
            mirror(&p, &ui);
            refresh_seek(&p);
            // Slint updates the scale after crossing monitors, and the layout can
            // grow or shrink when media or monitor brightness appears or disappears.
            if let Some(area) = area {
                place(&p, area, click);
            }
            // Hide once focus has been elsewhere for two ticks
            let fg = unsafe { GetForegroundWindow() };
            let away = hwnd().map_or(false, |h| fg != h);
            let n = if away { AWAY_TICKS.with(|a| a.get()) + 1 } else { 0 };
            AWAY_TICKS.with(|a| a.set(n));
            if n >= 2 {
                hide(&p);
            }
        });
    });
}
