use detent::apps::Wheel;
use std::ffi::c_char;

extern "C" {
    fn detent_foreground_pid() -> i32;
    fn detent_app_path(pid: i32) -> *mut c_char;
    fn detent_wheel(expected: i32, vertical: i32, horizontal: i32);
    fn detent_shortcut(expected: i32, key: u16, shift: bool, count: u32);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Foreground {
    pid: i32,
}

#[cfg(test)]
impl Foreground {
    pub(crate) fn test_window(_: isize, pid: u32) -> Self { Self { pid: pid as i32 } }
}

pub fn foreground() -> Option<Foreground> {
    let pid = unsafe { detent_foreground_pid() };
    (pid > 0).then_some(Foreground { pid })
}

pub fn app_path(target: Foreground) -> Option<String> {
    unsafe { super::desktop::take_path(detent_app_path(target.pid)) }.map(|path| path.to_string_lossy().into_owned())
}

pub fn inject(expected: Foreground, wheel: &Wheel) {
    let steps = wheel.delta / 120;
    unsafe {
        if wheel.ctrl {
            // ANSI minus / equals are used by standard Command-minus / Command-plus zoom.
            detent_shortcut(expected.pid, if steps < 0 { 27 } else { 24 }, false, steps.unsigned_abs());
        } else {
            let (vertical, horizontal) = if wheel.horizontal { (0, -steps) } else { (steps, 0) };
            detent_wheel(expected.pid, vertical, horizontal);
        }
    }
}

pub fn inject_history(expected: Foreground, steps: i8) {
    // Command-Z undoes and Shift-Command-Z redoes.
    unsafe { detent_shortcut(expected.pid, 6, steps > 0, steps.unsigned_abs().into()) };
}
