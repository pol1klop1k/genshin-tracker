//! Захват миникарты: активное окно должно быть окном игры; с экрана копируется
//! только прямоугольник миникарты (BitBlt из экранного DC, ~300×300 px).
//!
//! Работает в оконном и «полноэкранном без рамки» режимах. В эксклюзивном
//! полноэкранном режиме экранный DC может отдавать чёрный кадр — тогда
//! возвращается понятная ошибка.

use std::ffi::c_void;

use anyhow::{bail, Context, Result};
use opencv::core::{Mat, Rect, Scalar, CV_8UC4};
use opencv::prelude::*;
use windows::Win32::Foundation::{CloseHandle, HWND, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    BitBlt, ClientToScreen, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER,
    BI_RGB, DIB_RGB_COLORS, SRCCOPY,
};
use windows::Win32::System::Threading::{OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION};
use windows::Win32::UI::WindowsAndMessaging::{GetClassNameW, GetClientRect, GetForegroundWindow, GetWindowTextW, GetWindowThreadProcessId, IsIconic};

use crate::locate::minimap::default_rect;

const GAME_CLASS: &str = "UnityWndClass";
const GAME_EXES: [&str; 2] = ["genshinimpact.exe", "yuanshen.exe"];
const GAME_TITLES: [&str; 2] = ["Genshin Impact", "原神"];

pub struct Capture {
    /// Вырез миникарты, BGRA.
    pub minimap: Mat,
    /// Высота клиентской области окна игры (для масштаба).
    pub frame_h: i32,
}

#[derive(Debug)]
pub enum CaptureError {
    /// Активно другое окно; внутри — его описание для лога.
    NotInGame(String),
    Black,
}

impl std::fmt::Display for CaptureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotInGame(active) => write!(f, "окно игры не активно (активно: {active})"),
            Self::Black => write!(f, "захват вернул чёрный кадр: переключите игру в оконный режим или «Полноэкранный без рамки»"),
        }
    }
}

impl std::error::Error for CaptureError {}

/// Что известно об окне: класс, заголовок и, если процесс удалось открыть, имя exe.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowInfo {
    pub class: String,
    pub title: String,
    /// `None` — процесс не открылся (античит игры запрещает даже чтение имени).
    pub exe: Option<String>,
    pub iconic: bool,
}

impl std::fmt::Display for WindowInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "«{}», класс {}, exe {}", self.title, self.class, self.exe.as_deref().unwrap_or("недоступен"))?;
        if self.iconic {
            write!(f, ", свёрнуто")?;
        }
        Ok(())
    }
}

/// Окно игры: по имени exe, а если процесс открыть нельзя — по классу и
/// заголовку окна Unity-клиента.
pub fn is_game(w: &WindowInfo) -> bool {
    if w.iconic {
        return false;
    }
    match &w.exe {
        Some(exe) => GAME_EXES.contains(&exe.as_str()),
        None => w.class == GAME_CLASS && GAME_TITLES.iter().any(|t| w.title.trim() == *t),
    }
}

fn class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

fn window_title(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { GetWindowTextW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

fn exe_name(hwnd: HWND) -> Option<String> {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if pid == 0 {
        return None;
    }
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, windows::core::PWSTR(buf.as_mut_ptr()), &mut len).is_ok();
        let _ = CloseHandle(h);
        ok.then(|| {
            let path = String::from_utf16_lossy(&buf[..len as usize]);
            path.rsplit('\\').next().unwrap_or("").to_ascii_lowercase()
        })
    }
}

pub fn describe(hwnd: HWND) -> WindowInfo {
    WindowInfo { class: class_name(hwnd), title: window_title(hwnd), exe: exe_name(hwnd), iconic: unsafe { IsIconic(hwnd) }.as_bool() }
}

/// Активное окно игры. `Err` — описание активного окна, если это не игра.
pub fn game_window() -> Result<HWND, CaptureError> {
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.is_invalid() {
        return Err(CaptureError::NotInGame("нет активного окна".into()));
    }
    let info = describe(hwnd);
    if is_game(&info) {
        Ok(hwnd)
    } else {
        Err(CaptureError::NotInGame(info.to_string()))
    }
}

/// Захватывает миникарту из активного окна игры. `rect` — прямоугольник
/// миникарты в клиентской области (по умолчанию — расчёт от разрешения).
pub fn capture_minimap(rect: Option<[i32; 4]>) -> Result<Capture> {
    let hwnd = game_window()?;
    let mut client = RECT::default();
    unsafe { GetClientRect(hwnd, &mut client) }.context("GetClientRect")?;
    let (cw, ch) = (client.right - client.left, client.bottom - client.top);
    if cw < 320 || ch < 240 {
        bail!("окно игры слишком маленькое: {cw}x{ch}");
    }
    let mut origin = POINT { x: 0, y: 0 };
    if !unsafe { ClientToScreen(hwnd, &mut origin) }.as_bool() {
        bail!("ClientToScreen не сработал");
    }
    let r = match rect {
        Some([x, y, w, h]) => Rect::new(x, y, w, h),
        None => default_rect(cw, ch),
    };
    let minimap = grab_screen(origin.x + r.x, origin.y + r.y, r.width, r.height)?;

    let mean = opencv::core::mean_def(&minimap)?;
    if mean[0] + mean[1] + mean[2] < 9.0 {
        return Err(CaptureError::Black.into());
    }
    Ok(Capture { minimap, frame_h: ch })
}

/// Копия прямоугольника экрана в `Mat` BGRA.
fn grab_screen(x: i32, y: i32, w: i32, h: i32) -> Result<Mat> {
    unsafe {
        let screen = GetDC(None);
        if screen.is_invalid() {
            bail!("GetDC(экран) не сработал");
        }
        let mem = CreateCompatibleDC(Some(screen));
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h, // сверху вниз
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        let result = (|| -> Result<Mat> {
            let bmp = CreateDIBSection(Some(mem), &info, DIB_RGB_COLORS, &mut bits, None, 0).context("CreateDIBSection")?;
            let old = SelectObject(mem, bmp.into());
            let blit = BitBlt(mem, 0, 0, w, h, Some(screen), x, y, SRCCOPY);
            let mut out = Mat::new_rows_cols_with_default(h, w, CV_8UC4, Scalar::all(0.0))?;
            if blit.is_ok() && !bits.is_null() {
                let src = std::slice::from_raw_parts(bits as *const u8, (w * h * 4) as usize);
                out.data_bytes_mut()?.copy_from_slice(src);
            }
            SelectObject(mem, old);
            let _ = DeleteObject(bmp.into());
            blit.context("BitBlt")?;
            Ok(out)
        })();
        let _ = DeleteDC(mem);
        ReleaseDC(None, screen);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn win(class: &str, title: &str, exe: Option<&str>) -> WindowInfo {
        WindowInfo { class: class.into(), title: title.into(), exe: exe.map(str::to_string), iconic: false }
    }

    #[test]
    fn game_by_exe() {
        assert!(is_game(&win("UnityWndClass", "Genshin Impact", Some("genshinimpact.exe"))));
        assert!(is_game(&win("UnityWndClass", "原神", Some("yuanshen.exe"))));
        assert!(!is_game(&win("UnityWndClass", "Genshin Impact", Some("someunitygame.exe"))));
    }

    #[test]
    fn game_by_title_when_process_is_protected() {
        assert!(is_game(&win("UnityWndClass", "Genshin Impact", None)));
        assert!(!is_game(&win("Chrome_WidgetWin_1", "Genshin Impact", None)), "вкладка браузера с таким заголовком — не игра");
        assert!(!is_game(&win("UnityWndClass", "Other", None)));
    }

    /// Ручная проверка: `cargo test print_foreground -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn print_foreground() {
        let info = describe(unsafe { GetForegroundWindow() });
        println!("активное окно: {info}; игра: {}", is_game(&info));
        assert!(!info.class.is_empty());
    }

    #[test]
    fn minimized_is_not_game() {
        let mut w = win("UnityWndClass", "Genshin Impact", Some("genshinimpact.exe"));
        w.iconic = true;
        assert!(!is_game(&w));
    }
}
