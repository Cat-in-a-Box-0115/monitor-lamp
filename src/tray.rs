use crate::{app, desktop, logging, platform::popup_window, popup, quit, request_power,
    set_circadian_enabled, settings, show_window, start_sync, stop_sync, Intent};

pub use crate::platform::tray::{create_tray, set_circadian_checked};

pub const ICON: &[u8] = include_bytes!("../assets/tray@2x.png");
pub const ACTIONS: [&str; 7] = ["Open Detent", "Lamp on", "Lamp off", "Screen sync",
    "Time-of-day lighting", "Open log", "Quit"];

pub fn action(which: usize) {
    let _ = slint::invoke_from_event_loop(move || {
        let Some(ui) = app().ui.upgrade() else { return };
        match which {
            0 => show_window(&ui),
            1 => request_power(Intent::On, settings().backlight_with_main, false, 300),
            2 => request_power(Intent::Off, settings().backlight_with_main, false, 300),
            3 => {
                if app().sync.running() { stop_sync(&ui) } else { start_sync(&ui) }
            }
            4 => set_circadian_enabled(&ui, !settings().circadian.enabled),
            5 => desktop::open_path(&logging::log_file()),
            6 => quit(),
            _ => {}
        }
    });
}

pub fn click(position: (i32, i32)) {
    let anchor = popup_window::anchor(position);
    let _ = slint::invoke_from_event_loop(move || {
        if let (Some(ui), Some(p)) = (app().ui.upgrade(), app().popup.upgrade()) {
            popup::toggle(&p, &ui, anchor);
        }
    });
}
