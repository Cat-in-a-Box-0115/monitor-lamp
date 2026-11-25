//! Platform-neutral parts of Detent, unit-tested on any OS with `cargo test --lib`.

pub mod settings;
pub mod protocol;
pub mod lrc;
pub mod lyrics;
pub mod mahm;
pub mod link;
pub mod fw;
pub mod apps;
pub mod popup_position;

#[cfg(test)]
mod popup_keyboard_tests;
