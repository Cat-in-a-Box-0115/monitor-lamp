use crate::logging::log;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use slint::ComponentHandle;
use std::ffi::{c_char, c_void, CStr, CString, OsStr, OsString};
use std::fs::{self, OpenOptions, TryLockError};
use std::io;
use std::os::unix::{
    ffi::{OsStrExt, OsStringExt},
    fs::{MetadataExt, OpenOptionsExt},
    net::{UnixListener, UnixStream},
};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

extern "C" {
    fn detent_app_init();
    fn detent_activate_window(view: *mut c_void);
    fn detent_pick_file(title: *const c_char, extension: *const c_char, app: bool) -> *mut c_char;
    fn detent_open_path(path: *const c_char) -> bool;
    fn detent_login_agent(destination: *const c_char, binary: *const c_char) -> bool;
}

pub fn init() {
    unsafe { detent_app_init() };
    // Winit sets the activation policy while processing applicationDidFinishLaunching.
    slint::Timer::single_shot(Duration::ZERO, || unsafe { detent_app_init() });
}

pub(super) fn with_view<T>(window: &slint::Window, f: impl FnOnce(*mut c_void) -> T) -> Option<T> {
    let handle = window.window_handle();
    let RawWindowHandle::AppKit(app) = handle.window_handle().ok()?.as_raw() else { return None };
    // Keep Slint's native window handle alive across the AppKit call on the UI thread.
    Some(f(app.ns_view.as_ptr()))
}

pub(super) fn activate_window(window: &slint::Window) -> bool {
    with_view(window, |view| unsafe { detent_activate_window(view) }).is_some()
}

pub fn activate_main_window(ui: &crate::AppWindow) {
    if !activate_window(ui.window()) {
        let ui = ui.as_weak();
        slint::Timer::single_shot(Duration::ZERO, move || {
            if let Some(ui) = ui.upgrade().filter(|ui| ui.window().is_visible()) {
                activate_window(ui.window());
            }
        });
    }
}

fn local_time(unix: libc::time_t) -> libc::tm {
    // Both pointers are valid for the duration of the reentrant libc call.
    unsafe {
        let mut local = std::mem::zeroed();
        libc::localtime_r(&unix, &mut local);
        local
    }
}

fn now() -> libc::tm {
    local_time(unsafe { libc::time(std::ptr::null_mut()) })
}

pub fn local_hms() -> (u16, u16, u16) {
    let t = now();
    (t.tm_hour as u16, t.tm_min as u16, t.tm_sec as u16)
}

pub fn local_time_label(unix: u64) -> String {
    let t = local_time(unix as libc::time_t);
    format!("{:02}:{:02}", t.tm_hour, t.tm_min)
}

pub fn utc_offset_minutes() -> i16 {
    (now().tm_gmtoff / 60) as i16
}

pub fn timestamp() -> String {
    let t = now();
    format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}", t.tm_year + 1900, t.tm_mon + 1, t.tm_mday, t.tm_hour, t.tm_min, t.tm_sec)
}

pub fn open_path(path: &Path) {
    if !CString::new(path.as_os_str().as_bytes()).is_ok_and(|path| unsafe { detent_open_path(path.as_ptr()) }) {
        log(&format!("couldn’t open {}", path.display()));
    }
}

fn app_bundle(exe: &Path) -> Option<&Path> {
    let macos = exe.parent().filter(|dir| dir.ends_with("MacOS"))?;
    let contents = macos.parent().filter(|dir| dir.ends_with("Contents"))?;
    contents.parent().filter(|dir| dir.extension().is_some_and(|ext| ext == "app"))
}

pub fn is_installed() -> bool {
    std::env::current_exe().is_ok_and(|exe| app_bundle(&exe).is_some())
}

pub fn set_autostart(enabled: bool) -> io::Result<()> {
    let dir = std::env::home_dir().expect("home directory unavailable").join("Library/LaunchAgents");
    let path = dir.join("com.detent.Detent.plist");
    if !enabled {
        return match fs::remove_file(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        };
    }
    let exe = std::env::current_exe()?;
    fs::create_dir_all(dir)?;
    let dest = CString::new(path.as_os_str().as_bytes())?;
    let binary = CString::new(exe.as_os_str().as_bytes())?;
    if unsafe { detent_login_agent(dest.as_ptr(), binary.as_ptr()) } {
        Ok(())
    } else {
        Err(io::Error::other(format!("Could not write {}", path.display())))
    }
}

/// Returns false after asking the running instance to show its window.
pub fn single_instance(on_show: impl Fn() + Send + 'static) -> io::Result<bool> {
    let dir = detent::settings::dir();
    fs::create_dir_all(&dir)?;
    let lock = OpenOptions::new().write(true).create(true).truncate(false).mode(0o600).open(dir.join("instance.lock"))?;
    // Darwin's per-user temp directory keeps the socket below sockaddr_un's path limit.
    // Identify the profile by the lock file so path aliases reach the same listener.
    let mut temp = [0; libc::PATH_MAX as usize];
    let len = unsafe { libc::confstr(libc::_CS_DARWIN_USER_TEMP_DIR, temp.as_mut_ptr().cast(), temp.len()) };
    if len == 0 || len > temp.len() {
        return Err(io::Error::other("couldn’t find the per-user temporary directory"));
    }
    let meta = lock.metadata()?;
    let path = Path::new(OsStr::from_bytes(&temp[..len - 1])).join(format!("d-{:x}-{:x}.sock", meta.dev(), meta.ino()));
    match lock.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            let deadline = Instant::now() + Duration::from_secs(1);
            loop {
                match UnixStream::connect(&path) {
                    Ok(_) => return Ok(false),
                    Err(error) if Instant::now() >= deadline => {
                        return Err(io::Error::other(format!("couldn’t contact the running instance: {error}")));
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(25)),
                }
            }
        }
        Err(TryLockError::Error(error)) => return Err(error),
    }
    match fs::remove_file(&path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        result => result?,
    }
    let listener = UnixListener::bind(path)?;
    std::thread::Builder::new().name("detent-instance".into()).spawn(move || {
        let _lock = lock;
        while let Ok((_stream, _)) = listener.accept() { on_show(); }
    })?;
    Ok(true)
}

/// Takes ownership of a NUL-terminated UTF-8 string allocated by the native layer.
pub(super) unsafe fn take_string(text: *mut c_char) -> Option<String> {
    if text.is_null() { return None; }
    let value = CStr::from_ptr(text).to_string_lossy().into_owned();
    libc::free(text.cast());
    Some(value)
}

/// Native paths are returned as malloc-owned bytes to preserve their filesystem encoding.
pub(super) unsafe fn take_path(path: *mut c_char) -> Option<PathBuf> {
    if path.is_null() { return None; }
    let bytes = CStr::from_ptr(path).to_bytes().to_vec();
    libc::free(path.cast());
    Some(PathBuf::from(OsString::from_vec(bytes)))
}

pub fn pick_firmware(done: impl FnOnce(Option<PathBuf>) + Send + 'static) {
    let path = unsafe { take_path(detent_pick_file(c"Knob firmware".as_ptr(), c"bin".as_ptr(), false)) };
    std::thread::spawn(move || done(path));
}

pub fn pick_app() -> Option<PathBuf> {
    unsafe { take_path(detent_pick_file(c"Add an app turn rule".as_ptr(), c"app".as_ptr(), true)) }
}
