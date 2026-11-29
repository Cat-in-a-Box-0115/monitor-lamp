#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "macos")]
pub(crate) use macos::*;
#[cfg(windows)]
pub(crate) use windows::*;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Event {
    SessionEnd,
    Suspend,
    Resume,
    Lock,
    Unlock,
}

pub fn supports_turn_mode(code: u8) -> bool {
    cfg!(windows) || code != detent::protocol::MODE_SURFACE_DIAL
}
