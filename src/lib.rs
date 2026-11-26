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
pub mod power_request;
pub mod capture_run;
pub mod usb_discovery;
pub mod wake;
pub mod miio;
pub mod lamp;
pub mod flow;
pub mod setup;
pub mod media_watch;
pub mod popup_position;
pub mod knob_session;
pub mod knob_transport;
pub mod microphone;
pub mod album_colour;
pub mod popup_seek;
pub mod ble_selection;

#[cfg(test)]
mod popup_keyboard_tests;
