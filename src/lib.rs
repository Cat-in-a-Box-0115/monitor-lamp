//! Platform-neutral parts of Detent, unit-tested on any OS with `cargo test --lib`.

pub mod settings;
pub mod protocol;
pub mod lrc;
pub mod lyrics;
pub mod mahm;
pub mod link;
pub mod fw;
pub mod apps;
pub mod latest;
pub mod backlight;
pub mod power_request;
pub mod capture_run;
pub mod usb_discovery;
pub mod wake;
pub mod miio;
pub mod lamp;
pub mod circadian;
pub mod flow;
pub mod setup;
pub mod media_watch;
pub mod popup_position;
pub mod knob_session;
pub mod knob_transport;
pub mod microphone;
pub mod monitor;
pub mod album_colour;
pub mod popup_seek;
pub mod ble_selection;

#[cfg(test)]
mod popup_keyboard_tests;

pub fn utf8_prefix(text: &str, max_bytes: usize) -> &str {
    &text[..text.floor_char_boundary(max_bytes)]
}

pub fn fnv1a(seed: u32, bytes: &[u8]) -> u32 {
    bytes.iter().fold(seed, |hash, byte| (hash ^ u32::from(*byte)).wrapping_mul(0x0100_0193))
}
