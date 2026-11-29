// The tray popup: opens above the tray on a left click, mirrors the window's lamp state while open,
// and hides when it loses focus (like Windows' own volume flyout).

use crate::{app, platform::popup_window as native, AppWindow, Popup};
use slint::{ComponentHandle, Timer, TimerMode};
#[cfg(windows)]
use detent::popup_seek::{Scrubber, Timeline};
use std::cell::Cell;
use std::time::{Duration, Instant};
thread_local! {
    static TIMER: Timer = Timer::default();
    static HIDDEN_AT: Cell<Option<Instant>> = const { Cell::new(None) };
    static AWAY_TICKS: Cell<u32> = const { Cell::new(0) };
    #[cfg(windows)]
    static SEEK: std::cell::RefCell<Scrubber> = std::cell::RefCell::new(Scrubber::default());
}

/// Copies the lamp state from the window (which the rest of the app keeps current)
pub fn mirror(p: &Popup, ui: &AppWindow) {
    p.set_main_on(ui.get_main_on());
    p.set_bg_on(ui.get_bg_on());
    p.set_auto_on(ui.get_auto_active());
    p.set_auto_resume(ui.get_auto_resume());
    p.set_desk_dot(ui.get_main_tint());
    p.set_bg_dot(ui.get_bg_color());
    p.set_bg_state(ui.get_bg_state());
    // Don't move a slider under the user's finger
    if app().last_input.lock().unwrap().elapsed() > Duration::from_secs(1) {
        p.set_bright(ui.get_main_bright());
        p.set_temp(ui.get_main_temp());
    }
}

#[cfg(windows)]
pub fn set_seek_timeline(p: &Popup, timeline: Option<Timeline>, confirmed: Option<u64>) {
    let visible = SEEK.with(|seek| {
        let mut seek = seek.borrow_mut();
        seek.update(timeline, confirmed);
        seek.visible()
    });
    refresh_seek(p);
    p.set_can_seek(visible);
}

#[cfg(windows)]
fn refresh_seek(p: &Popup) {
    if let Some((range, position)) = SEEK.with(|seek| seek.borrow().display(Instant::now())) {
        let (first, last) = range.milliseconds();
        p.set_seek_minimum(first as f32);
        p.set_seek_maximum(last as f32);
        p.set_seek_position(position as f32);
    }
}

#[cfg(windows)]
pub fn start_seek() { SEEK.with(|seek| seek.borrow_mut().start()); }

#[cfg(windows)]
pub fn cancel_seek(p: &Popup) {
    SEEK.with(|seek| seek.borrow_mut().cancel());
    refresh_seek(p);
}

#[cfg(windows)]
pub fn finish_seek(p: &Popup, position: f32) {
    if let Some(target) = SEEK.with(|seek| seek.borrow_mut().release(position.round() as u32, Instant::now())) {
        if !crate::media::seek_popup(target) {
            SEEK.with(|seek| seek.borrow_mut().reject(target.request_id));
        }
    }
    refresh_seek(p);
}

#[cfg(windows)]
pub fn reject_seek(request_id: u64) {
    SEEK.with(|seek| seek.borrow_mut().reject(request_id));
    if let Some(p) = app().popup.upgrade() {
        refresh_seek(&p);
    }
}

pub fn hide(p: &Popup) {
    #[cfg(windows)]
    cancel_seek(p);
    let _ = p.hide();
    HIDDEN_AT.with(|h| h.set(Some(Instant::now())));
    TIMER.with(|t| t.stop());
}

/// Tray left click: open, or close if open
pub fn toggle(p: &Popup, ui: &AppWindow, anchor: Option<native::Anchor>) {
    if p.window().is_visible() {
        hide(p);
        return;
    }
    // The click that took focus away from the popup also lands here: don't reopen it
    if HIDDEN_AT.with(|h| h.get()).is_some_and(|t| t.elapsed() < Duration::from_millis(300)) {
        return;
    }
    mirror(p, ui);
    #[cfg(windows)]
    refresh_seek(p);
    // The window may have been hidden for hours: read the lamp now, and every few seconds while open
    crate::refresh_shown_state();
    if let Some(anchor) = anchor {
        native::place(p, anchor);
    }
    let _ = p.show();
    if let Some(anchor) = anchor {
        native::place(p, anchor);
    }
    native::activate(p);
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
            #[cfg(windows)]
            refresh_seek(&p);
            // Slint updates the scale after crossing monitors, and the layout can
            // grow or shrink when media or monitor brightness appears or disappears.
            if let Some(anchor) = anchor {
                native::place(&p, anchor);
            }
            // Hide once focus has been elsewhere for two ticks
            let away = native::away(&p);
            let n = if away { AWAY_TICKS.with(|a| a.get()) + 1 } else { 0 };
            AWAY_TICKS.with(|a| a.set(n));
            if n >= 2 {
                hide(&p);
            }
        });
    });
}
