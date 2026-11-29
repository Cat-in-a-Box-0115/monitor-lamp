// The program in front (for the knob's per-app modes) and the wheel input a knob turn becomes there.

use detent::apps::Wheel;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_KEYUP, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_WHEEL,
    MOUSEINPUT, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

/// Include the window handle so switching between windows of the same app invalidates old turns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Foreground {
    hwnd: isize,
    pid: u32,
}

#[cfg(test)]
impl Foreground {
    pub(crate) fn test_window(hwnd: isize, pid: u32) -> Self { Self { hwnd, pid } }
}

pub fn foreground() -> Option<Foreground> {
    let mut pid = 0u32;
    unsafe {
        let w = GetForegroundWindow();
        if w.is_null() { return None; }
        GetWindowThreadProcessId(w, &mut pid);
        (pid != 0).then_some(Foreground { hwnd: w as isize, pid })
    }
}

fn key(vk: u16, up: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: vk, wScan: 0, dwFlags: if up { KEYEVENTF_KEYUP } else { 0 }, time: 0, dwExtraInfo: 0 } },
    }
}

/// Sends wheel input while the expected window is active. Windows routes it to the target
/// under the pointer. Zoom presses and releases Ctrl only if the user is not holding it.
pub fn inject(expected: Foreground, w: &Wheel) {
    let wheel = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: w.delta as u32,
                dwFlags: if w.horizontal { MOUSEEVENTF_HWHEEL } else { MOUSEEVENTF_WHEEL },
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    let held = is_down(VK_CONTROL);
    let inputs: Vec<INPUT> = if w.ctrl && !held { vec![key(VK_CONTROL, false), wheel, key(VK_CONTROL, true)] } else { vec![wheel] };
    send_if_current(expected, &inputs);
}

fn is_down(vk: u16) -> bool {
    unsafe { GetAsyncKeyState(vk as i32) as u16 & 0x8000 != 0 }
}

fn send_if_current(expected: Foreground, inputs: &[INPUT]) {
    if foreground() == Some(expected) {
        unsafe { SendInput(inputs.len() as u32, inputs.as_ptr(), std::mem::size_of::<INPUT>() as i32) };
    }
}

/// In the explicit brush/undo mode, each counter-clockwise click undoes and each clockwise click redoes.
pub fn inject_history(expected: Foreground, steps: i8) {
    if steps == 0 || [VK_SHIFT, VK_MENU, VK_LWIN, VK_RWIN].into_iter().any(is_down) {
        return;
    }
    let held = is_down(VK_CONTROL);
    let vk = if steps < 0 { b'Z' } else { b'Y' } as u16;
    let mut inputs = Vec::with_capacity(usize::from(steps.unsigned_abs()) * 2 + 2);
    if !held { inputs.push(key(VK_CONTROL, false)); }
    for _ in 0..steps.unsigned_abs() {
        inputs.push(key(vk, false));
        inputs.push(key(vk, true));
    }
    if !held { inputs.push(key(VK_CONTROL, true)); }
    send_if_current(expected, &inputs);
}

pub fn app_path(target: Foreground) -> Option<String> {
    super::desktop::exe_of(target.pid)
}
