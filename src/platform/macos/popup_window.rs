use crate::Popup;
use slint::ComponentHandle;
use std::ffi::c_void;
use super::desktop::{activate_window, with_view};

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Anchor {
    x: f64,
    y: f64,
}

extern "C" {
    fn detent_popup_anchor() -> Anchor;
    fn detent_place_popup(view: *mut c_void, anchor: Anchor);
    fn detent_window_is_key(view: *mut c_void) -> bool;
}

pub fn anchor(_: (i32, i32)) -> Option<Anchor> {
    // The tray event arrives on the AppKit thread. Preserve Cocoa points for mixed-DPI screens.
    Some(unsafe { detent_popup_anchor() })
}

pub fn place(p: &Popup, anchor: Anchor) {
    with_view(p.window(), |view| unsafe { detent_place_popup(view, anchor) });
}

pub fn activate(p: &Popup) {
    activate_window(p.window());
}

pub fn away(p: &Popup) -> bool {
    with_view(p.window(), |view| unsafe { !detent_window_is_key(view) }).unwrap_or(false)
}
