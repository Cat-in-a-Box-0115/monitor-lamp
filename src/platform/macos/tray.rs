use crate::logging::log;
use crate::tray::{action, click, ACTIONS, ICON};
use std::ffi::{c_char, CString};

extern "C" {
    fn detent_tray_create(
        png: *const u8,
        size: usize,
        labels: *const *const c_char,
        count: usize,
        action: extern "C" fn(usize),
        click: extern "C" fn(),
    ) -> bool;
    fn detent_tray_circadian(enabled: bool);
    fn detent_tray_close();
}

extern "C" fn menu_action(which: usize) { action(which); }
extern "C" fn button_click() { click((0, 0)); }

pub struct Tray;

impl Drop for Tray {
    fn drop(&mut self) { unsafe { detent_tray_close() }; }
}

pub fn create_tray() -> Option<Tray> {
    let labels = ACTIONS.map(|label| CString::new(label).unwrap());
    let pointers = labels.each_ref().map(|label| label.as_ptr());
    if unsafe { detent_tray_create(ICON.as_ptr(), ICON.len(), pointers.as_ptr(), pointers.len(), menu_action, button_click) } {
        Some(Tray)
    } else {
        log("tray: could not create a menu-bar item");
        None
    }
}

pub fn set_circadian_checked(enabled: bool) {
    unsafe { detent_tray_circadian(enabled) };
}
