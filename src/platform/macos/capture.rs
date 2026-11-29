use crate::capture::{dominant, Sample};
use std::ffi::{c_char, c_void};
use std::ptr::{self, NonNull};
use std::time::{Duration, Instant};

const WIDTH: usize = 160;
const HEIGHT: usize = 90;
const STRIDE: usize = WIDTH * 4;

extern "C" {
    fn detent_capture_permission() -> i32;
    fn detent_capture_open(failure: *mut *mut c_char) -> *mut c_void;
    fn detent_capture_read(handle: *mut c_void, bgra: *mut u8, failure: *mut *mut c_char) -> i32;
    fn detent_capture_close(handle: *mut c_void);
}

pub fn preflight() -> Result<(), &'static str> {
    match unsafe { detent_capture_permission() } {
        1 => Ok(()),
        0 => Err("Allow Detent in Privacy & Security → Screen & System Audio Recording, then reopen it and try again."),
        _ => Err("Screen sync requires macOS 12.3 or later."),
    }
}

fn capture_error(failure: *mut c_char) -> String {
    unsafe { super::desktop::take_string(failure) }.unwrap_or_else(|| "Screen capture stopped.".into())
}

pub(crate) struct Capture {
    handle: NonNull<c_void>,
    pixels: Vec<u8>,
    first_frame_deadline: Option<Instant>,
}

impl Capture {
    pub fn new() -> Result<Self, String> {
        let mut failure = ptr::null_mut();
        let handle = NonNull::new(unsafe { detent_capture_open(&mut failure) }).ok_or_else(|| capture_error(failure))?;
        Ok(Self { handle, pixels: vec![0; STRIDE * HEIGHT], first_frame_deadline: Some(Instant::now() + Duration::from_secs(5)) })
    }

    pub fn sample(&mut self) -> Result<Sample, String> {
        let mut failure = ptr::null_mut();
        match unsafe { detent_capture_read(self.handle.as_ptr(), self.pixels.as_mut_ptr(), &mut failure) } {
            1 => {
                self.first_frame_deadline = None;
                Ok(dominant(&self.pixels, WIDTH, HEIGHT, STRIDE))
            }
            0 if self.first_frame_deadline.is_some_and(|deadline| Instant::now() >= deadline) => {
                Err("No frame arrived from the main display.".into())
            }
            0 => Ok(Sample::Same),
            _ => Err(capture_error(failure)),
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        unsafe { detent_capture_close(self.handle.as_ptr()) };
    }
}
