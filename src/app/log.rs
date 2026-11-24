//! Минимальный лог в файл (`%LOCALAPPDATA%\genshin-tracker\genshin-tracker.log`).
//! Cookie и токены сюда не пишутся.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::Mutex;

use windows::Win32::System::SystemInformation::GetLocalTime;

static FILE: Mutex<Option<File>> = Mutex::new(None);
/// Лог больше этого размера при запуске начинается заново.
const MAX_SIZE: u64 = 1024 * 1024;

pub fn init(path: &Path) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let truncate = std::fs::metadata(path).is_ok_and(|m| m.len() > MAX_SIZE);
    let file = OpenOptions::new().create(true).append(!truncate).write(true).truncate(truncate).open(path).ok();
    *FILE.lock().unwrap() = file;
}

pub fn write(line: &str) {
    let t = unsafe { GetLocalTime() };
    let stamp = format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond);
    if let Some(f) = FILE.lock().unwrap().as_mut() {
        let _ = writeln!(f, "{stamp} {line}");
    }
}

#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => { $crate::app::log::write(&format!($($arg)*)) };
}
