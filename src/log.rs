//! Log file next to the settings, since a tray program has no console.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;
use windows::Win32::System::SystemInformation::GetLocalTime;

static FILE: Mutex<Option<File>> = Mutex::new(None);

pub fn path() -> PathBuf {
    crate::settings::dir().join("glide.log")
}

pub fn init() {
    open(path());
}

pub fn open(path: PathBuf) {
    // Start over once it is large; older entries are no help by then.
    let large = std::fs::metadata(&path).is_ok_and(|m| m.len() > 1 << 20);
    *FILE.lock().unwrap() = OpenOptions::new().create(true).write(true).truncate(large).append(!large).open(path).ok();
}

pub fn write(text: std::fmt::Arguments) {
    let t = unsafe { GetLocalTime() };
    if let Some(file) = FILE.lock().unwrap().as_mut() {
        let _ = writeln!(file, "{:04}-{:02}-{:02} {:02}:{:02}:{:02} {text}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond);
    }
}

#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => { $crate::log::write(format_args!($($arg)*)) };
}
