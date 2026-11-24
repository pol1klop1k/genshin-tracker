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
use windows::Win32::UI::WindowsAndMessaging::{GetClassNameW, GetClientRect, GetForegroundWindow, GetWindowThreadProcessId, IsIconic};

use crate::locate::minimap::default_rect;

const GAME_CLASS: &str = "UnityWndClass";
const GAME_EXES: [&str; 2] = ["genshinimpact.exe", "yuanshen.exe"];

pub struct Capture {
    /// Вырез миникарты, BGRA.
    pub minimap: Mat,
    /// Высота клиентской области окна игры (для масштаба).
    pub frame_h: i32,
}

#[derive(Debug)]
pub enum CaptureError {
    NotInGame,
    Black,
}

impl std::fmt::Display for CaptureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotInGame => write!(f, "окно игры не активно"),
            Self::Black => write!(f, "захват вернул чёрный кадр: переключите игру в оконный режим или «Полноэкранный без рамки»"),
        }
    }
}

impl std::error::Error for CaptureError {}

fn class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 64];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) };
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

/// Активное окно игры, если оно на переднем плане и не свёрнуто.
pub fn game_window() -> Option<HWND> {
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.is_invalid() || unsafe { IsIconic(hwnd) }.as_bool() || class_name(hwnd) != GAME_CLASS {
        return None;
    }
    let exe = exe_name(hwnd)?;
    GAME_EXES.contains(&exe.as_str()).then_some(hwnd)
}

/// Захватывает миникарту из активного окна игры. `rect` — прямоугольник
/// миникарты в клиентской области (по умолчанию — расчёт от разрешения).
pub fn capture_minimap(rect: Option<[i32; 4]>) -> Result<Capture> {
    let hwnd = game_window().ok_or(CaptureError::NotInGame)?;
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
