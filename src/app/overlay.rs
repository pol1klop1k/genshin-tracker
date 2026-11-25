//! Плашка справа снизу вместо уведомлений Windows (их в игре прячет режим
//! «Не беспокоить»). Тёмная карточка со скруглёнными углами: значок события,
//! заголовок, подпись и — при отметке — фрагмент карты с меткой.
//!
//! Отрисовка (`render_panel`) идёт в любом потоке; показ — в окне главного
//! потока (`create_window`), которому готовая картинка передаётся сообщением.
//! Окно поверх всех, сквозь него проходят клики, фокус оно не забирает; таймер
//! работает только пока плашка видна.

use std::cell::RefCell;
use std::ffi::c_void;
use std::time::Instant;

use anyhow::{bail, Context, Result};
use opencv::core::{Mat, Point, Rect, Scalar, Size, CV_8UC1, CV_8UC3};
use opencv::imgproc;
use opencv::prelude::*;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC, DeleteObject, DrawTextW, GdiFlush, GetDC, GetMonitorInfoW, MonitorFromWindow,
    ReleaseDC, SelectObject, SetBkMode, SetTextColor, AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, CLEARTYPE_QUALITY,
    CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DIB_RGB_COLORS, DT_CENTER, DT_END_ELLIPSIS, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DT_WORDBREAK, MONITORINFO,
    MONITOR_DEFAULTTOPRIMARY, OUT_DEFAULT_PRECIS, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, GetForegroundWindow, KillTimer, RegisterClassW, SetTimer, SetWindowPos, ShowWindow, UpdateLayeredWindow, HTTRANSPARENT,
    HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOSIZE, SW_HIDE, SW_SHOWNOACTIVATE, ULW_ALPHA, WM_APP, WM_NCHITTEST, WM_TIMER, WNDCLASSW, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

use super::tray::Kind;

/// Показать плашку: LPARAM — `Box<Panel>`, владение переходит окну.
pub const WM_OVERLAY_SHOW: u32 = WM_APP + 2;
const TIMER_ID: usize = 1;

/// Ширина карточки в логических пикселях (при 96 DPI).
pub const PANEL_WIDTH: f64 = 340.0;
/// Высота фрагмента карты в логических пикселях.
pub const IMAGE_HEIGHT: f64 = 180.0;
const PAD: f64 = 14.0;
const RADIUS: f64 = 14.0;
const BADGE: f64 = 30.0;
const HEADER: f64 = 36.0;
const GAP: f64 = 10.0;
const MARGIN: f64 = 18.0;
/// Непрозрачность карточки в покое (из 255).
const OPACITY: f64 = 246.0;
const FADE_IN_MS: f64 = 170.0;
const FADE_OUT_MS: f64 = 260.0;
const SLIDE: f64 = 12.0;

// Палитра (RGB).
const BG: (u8, u8, u8) = (0x14, 0x17, 0x1F);
const TITLE: (u8, u8, u8) = (0xF3, 0xF5, 0xF9);
const SUBTITLE: (u8, u8, u8) = (0xA3, 0xAC, 0xBA);

fn accent(kind: Kind) -> (u8, u8, u8) {
    match kind {
        Kind::Success => (0x3D, 0xDC, 0x97),
        Kind::Info => (0x5A, 0xA9, 0xFF),
        Kind::Warning => (0xFF, 0xB5, 0x47),
        Kind::Error => (0xFF, 0x5C, 0x5C),
    }
}

fn glyph(kind: Kind) -> &'static str {
    match kind {
        Kind::Success => "✓",
        Kind::Info => "i",
        Kind::Warning => "!",
        Kind::Error => "✕",
    }
}

fn bgr(c: (u8, u8, u8)) -> Scalar {
    Scalar::new(c.2 as f64, c.1 as f64, c.0 as f64, 255.0)
}

fn mix(a: (u8, u8, u8), b: (u8, u8, u8), t: f64) -> (u8, u8, u8) {
    let m = |x: u8, y: u8| (x as f64 * t + y as f64 * (1.0 - t)).round() as u8;
    (m(a.0, b.0), m(a.1, b.1), m(a.2, b.2))
}

pub struct PanelSpec {
    pub kind: Kind,
    pub title: String,
    pub text: String,
    /// Фрагмент карты (BGR) шириной `image_width(scale)`.
    pub image: Option<Mat>,
}

/// Готовая картинка карточки: BGRA с предумноженной альфой.
pub struct Panel {
    pub w: i32,
    pub h: i32,
    pub bgra: Vec<u8>,
    pub seconds: f64,
    pub scale: f64,
}

/// Ширина фрагмента карты в физических пикселях.
pub fn image_size(scale: f64) -> Size {
    Size::new(((PANEL_WIDTH - 2.0 * PAD) * scale).round() as i32, (IMAGE_HEIGHT * scale).round() as i32)
}

/// Масштаб интерфейса монитора, на котором сейчас активное окно (игра).
pub fn ui_scale() -> f64 {
    unsafe {
        let mon = MonitorFromWindow(GetForegroundWindow(), MONITOR_DEFAULTTOPRIMARY);
        let (mut x, mut y) = (96u32, 96u32);
        if GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &mut x, &mut y).is_ok() && x > 0 {
            x as f64 / 96.0
        } else {
            1.0
        }
    }
}

/// Маска скруглённого прямоугольника со сглаживанием (рисуется в 4× и уменьшается).
fn rounded_mask(w: i32, h: i32, r: f64) -> Result<Mat> {
    const SS: i32 = 4;
    let (bw, bh, br) = (w * SS, h * SS, (r * SS as f64).round() as i32);
    let mut big = Mat::new_rows_cols_with_default(bh, bw, CV_8UC1, Scalar::all(0.0))?;
    let white = Scalar::all(255.0);
    imgproc::rectangle(&mut big, Rect::new(br, 0, bw - 2 * br, bh), white, -1, imgproc::LINE_8, 0)?;
    imgproc::rectangle(&mut big, Rect::new(0, br, bw, bh - 2 * br), white, -1, imgproc::LINE_8, 0)?;
    for (cx, cy) in [(br, br), (bw - br - 1, br), (br, bh - br - 1), (bw - br - 1, bh - br - 1)] {
        imgproc::circle(&mut big, Point::new(cx, cy), br, white, -1, imgproc::LINE_8, 0)?;
    }
    let mut out = Mat::default();
    imgproc::resize(&big, &mut out, Size::new(w, h), 0.0, 0.0, imgproc::INTER_AREA)?;
    Ok(out)
}

/// `dst = src * a + dst * (1 - a)` по маске `a` (0–255) в прямоугольнике `at`.
fn blend_masked(dst: &mut Mat, src: &Mat, mask: &Mat, at: Point, opacity: f64) -> Result<()> {
    let (w, h) = (src.cols(), src.rows());
    let dcols = dst.cols() as usize;
    let s = src.data_bytes()?.to_vec();
    let m = mask.data_bytes()?.to_vec();
    let d = dst.data_bytes_mut()?;
    for y in 0..h as usize {
        for x in 0..w as usize {
            let a = m[y * w as usize + x] as f64 / 255.0 * opacity;
            if a <= 0.0 {
                continue;
            }
            let di = ((at.y as usize + y) * dcols + at.x as usize + x) * 3;
            let si = (y * w as usize + x) * 3;
            for k in 0..3 {
                d[di + k] = (s[si + k] as f64 * a + d[di + k] as f64 * (1.0 - a)).round() as u8;
            }
        }
    }
    Ok(())
}

/// Однотонная заливка по маске (для рамок).
fn tint_masked(dst: &mut Mat, mask: &Mat, at: Point, color: (u8, u8, u8), opacity: f64) -> Result<()> {
    let mut solid = Mat::new_rows_cols_with_default(mask.rows(), mask.cols(), CV_8UC3, bgr(color))?;
    let _ = &mut solid;
    blend_masked(dst, &solid, mask, at, opacity)
}

/// Тонкий контур скруглённого прямоугольника: маска минус маска, сжатая на `t` px.
fn outline_mask(w: i32, h: i32, r: f64, t: i32) -> Result<Mat> {
    let outer = rounded_mask(w, h, r)?;
    let inner = rounded_mask(w - 2 * t, h - 2 * t, (r - t as f64).max(1.0))?;
    let mut padded = Mat::new_rows_cols_with_default(h, w, CV_8UC1, Scalar::all(0.0))?;
    inner.copy_to(&mut Mat::roi_mut(&mut padded, Rect::new(t, t, w - 2 * t, h - 2 * t))?)?;
    let mut out = Mat::default();
    opencv::core::subtract_def(&outer, &padded, &mut out)?;
    Ok(out)
}

struct TextItem<'a> {
    text: &'a str,
    rect: RECT,
    size: f64,
    weight: i32,
    face: PCWSTR,
    color: (u8, u8, u8),
    centered: bool,
    /// Перенос по словам (в пределах `rect`), иначе одна строка с многоточием.
    wrap: bool,
}

/// Текст средствами GDI поверх BGRA-буфера (OpenCV не рисует кириллицу).
fn draw_texts(bgra: &mut [u8], w: i32, h: i32, items: &[TextItem]) -> Result<()> {
    unsafe {
        let dc = CreateCompatibleDC(None);
        if dc.is_invalid() {
            bail!("CreateCompatibleDC не сработал");
        }
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        let result = (|| -> Result<()> {
            let bmp = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0).context("CreateDIBSection")?;
            let old = SelectObject(dc, bmp.into());
            std::ptr::copy_nonoverlapping(bgra.as_ptr(), bits as *mut u8, bgra.len());
            SetBkMode(dc, TRANSPARENT);
            for it in items {
                let font = CreateFontW(
                    -(it.size.round() as i32),
                    0,
                    0,
                    0,
                    it.weight,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET,
                    OUT_DEFAULT_PRECIS,
                    CLIP_DEFAULT_PRECIS,
                    CLEARTYPE_QUALITY,
                    0,
                    it.face,
                );
                let old_font = SelectObject(dc, font.into());
                SetTextColor(dc, COLORREF(it.color.0 as u32 | (it.color.1 as u32) << 8 | (it.color.2 as u32) << 16));
                let mut text: Vec<u16> = it.text.encode_utf16().collect();
                let mut rect = it.rect;
                let align = if it.centered { DT_CENTER | DT_VCENTER } else { Default::default() };
                let lines = if it.wrap { DT_WORDBREAK } else { DT_SINGLELINE };
                DrawTextW(dc, &mut text, &mut rect, lines | DT_END_ELLIPSIS | DT_NOPREFIX | align);
                SelectObject(dc, old_font);
                let _ = DeleteObject(font.into());
            }
            let _ = GdiFlush();
            std::ptr::copy_nonoverlapping(bits as *const u8, bgra.as_mut_ptr(), bgra.len());
            SelectObject(dc, old);
            let _ = DeleteObject(bmp.into());
            Ok(())
        })();
        let _ = DeleteDC(dc);
        result
    }
}

/// Рисует карточку целиком в BGRA с предумноженной альфой.
pub fn render_panel(spec: &PanelSpec, scale: f64, seconds: f64) -> Result<Panel> {
    let s = scale;
    let px = |v: f64| (v * s).round() as i32;
    let w = px(PANEL_WIDTH);
    let (pad, gap) = (px(PAD), px(GAP));
    let title_size = 15.5 * s;
    let sub_size = 12.5 * s;
    let text_x = pad + px(BADGE) + px(11.0);
    let text_r = w - pad;
    // Длинная подпись (обычно текст ошибки) — в две строки, а не с многоточием.
    // Средняя ширина символа Segoe UI ≈ 0.53 размера шрифта.
    let two_lines = spec.text.chars().count() as f64 * sub_size * 0.53 > (text_r - text_x) as f64;
    let header = px(HEADER) + if two_lines { (sub_size * 1.35).round() as i32 } else { 0 };
    let img_y = pad + header + gap;
    let h = match &spec.image {
        Some(img) => img_y + img.rows() + pad,
        None => pad + header + pad,
    };
    let acc = accent(spec.kind);

    let mut base = Mat::new_rows_cols_with_default(h, w, CV_8UC3, bgr(BG))?;
    // Лёгкий цветной отсвет сверху — тон события.
    let glow_h = (h / 2).max(1);
    for y in 0..glow_h {
        let t = 0.10 * (1.0 - y as f64 / glow_h as f64).powi(2);
        let row = mix(acc, BG, t);
        imgproc::line(&mut base, Point::new(0, y), Point::new(w - 1, y), bgr(row), 1, imgproc::LINE_8, 0)?;
    }

    // Значок события.
    let badge_r = px(BADGE) / 2;
    let badge_c = Point::new(pad + badge_r, pad + header / 2);
    imgproc::circle(&mut base, badge_c, badge_r, bgr(mix(acc, BG, 0.20)), -1, imgproc::LINE_AA, 0)?;
    imgproc::circle(&mut base, badge_c, badge_r, bgr(mix(acc, BG, 0.65)), px(1.4).max(1), imgproc::LINE_AA, 0)?;

    // Фрагмент карты со скруглёнными углами и тонкой рамкой.
    if let Some(img) = &spec.image {
        let (iw, ih) = (img.cols(), img.rows());
        let at = Point::new(pad, img_y);
        blend_masked(&mut base, img, &rounded_mask(iw, ih, 10.0 * s)?, at, 1.0)?;
        tint_masked(&mut base, &outline_mask(iw, ih, 10.0 * s, px(1.0).max(1))?, at, (0xFF, 0xFF, 0xFF), 0.10)?;
    }

    // Рамка карточки.
    tint_masked(&mut base, &outline_mask(w, h, RADIUS * s, px(1.0).max(1))?, Point::new(0, 0), (0xFF, 0xFF, 0xFF), 0.09)?;

    // В BGRA для GDI.
    let mut bgra = vec![0u8; (w * h * 4) as usize];
    let src = base.data_bytes()?;
    for i in 0..(w * h) as usize {
        bgra[i * 4..i * 4 + 3].copy_from_slice(&src[i * 3..i * 3 + 3]);
        bgra[i * 4 + 3] = 255;
    }
    let sub_lines = if two_lines { 2.0 } else { 1.0 };
    let title_top = pad + (header - (title_size * 1.3 + sub_size * 1.3 * sub_lines) as i32) / 2;
    let items = [
        TextItem {
            text: glyph(spec.kind),
            rect: RECT { left: badge_c.x - badge_r, top: badge_c.y - badge_r, right: badge_c.x + badge_r, bottom: badge_c.y + badge_r },
            size: 16.0 * s,
            weight: 700,
            face: w!("Segoe UI Symbol"),
            color: acc,
            centered: true,
            wrap: false,
        },
        TextItem {
            text: &spec.title,
            rect: RECT { left: text_x, top: title_top, right: text_r, bottom: title_top + (title_size * 1.4) as i32 },
            size: title_size,
            weight: 600,
            face: w!("Segoe UI Semibold"),
            color: TITLE,
            centered: false,
            wrap: false,
        },
        TextItem {
            text: &spec.text,
            rect: RECT {
                left: text_x,
                top: title_top + (title_size * 1.3) as i32,
                right: text_r,
                bottom: title_top + (title_size * 1.3 + sub_size * 1.4 * sub_lines) as i32,
            },
            size: sub_size,
            weight: 400,
            face: w!("Segoe UI"),
            color: SUBTITLE,
            centered: false,
            wrap: two_lines,
        },
    ];
    draw_texts(&mut bgra, w, h, &items)?;

    // Альфа по форме карточки и предумножение цвета.
    let mask = rounded_mask(w, h, RADIUS * s)?;
    let m = mask.data_bytes()?;
    for i in 0..(w * h) as usize {
        let a = m[i] as u32;
        for k in 0..3 {
            bgra[i * 4 + k] = ((bgra[i * 4 + k] as u32 * a + 127) / 255) as u8;
        }
        bgra[i * 4 + 3] = a as u8;
    }
    Ok(Panel { w, h, bgra, seconds, scale })
}

// ---- окно (только главный поток) ----

#[derive(Clone, Copy, PartialEq)]
enum Phase {
    Hidden,
    In,
    Hold,
    Out,
}

struct State {
    phase: Phase,
    since: Instant,
    hold_ms: f64,
    x: i32,
    y: i32,
    slide: i32,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State { phase: Phase::Hidden, since: Instant::now(), hold_ms: 0.0, x: 0, y: 0, slide: 0 });
}

pub fn create_window() -> Result<HWND> {
    unsafe {
        let instance = GetModuleHandleW(None).context("GetModuleHandleW")?;
        let class = w!("GenshinTrackerOverlay");
        let wc = WNDCLASSW { lpfnWndProc: Some(overlay_proc), hInstance: instance.into(), lpszClassName: class, ..Default::default() };
        if RegisterClassW(&wc) == 0 {
            bail!("RegisterClassW (overlay) не сработал");
        }
        let ex = WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
        let hwnd = CreateWindowExW(ex, class, w!("genshin-tracker"), WS_POPUP, 0, 0, 0, 0, None, None, Some(instance.into()), None)
            .context("CreateWindowExW (overlay)")?;
        Ok(hwnd)
    }
}

fn set_alpha(hwnd: HWND, alpha: f64) {
    let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: alpha.clamp(0.0, 255.0) as u8, AlphaFormat: AC_SRC_ALPHA as u8 };
    unsafe {
        let _ = UpdateLayeredWindow(hwnd, None, None, None, None, None, COLORREF(0), Some(&blend), ULW_ALPHA);
    }
}

fn show(hwnd: HWND, panel: &Panel) -> Result<()> {
    unsafe {
        // Правый нижний угол рабочей области монитора, где сейчас игра.
        let mon = MonitorFromWindow(GetForegroundWindow(), MONITOR_DEFAULTTOPRIMARY);
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        if !GetMonitorInfoW(mon, &mut mi).as_bool() {
            bail!("GetMonitorInfoW не сработал");
        }
        let margin = (MARGIN * panel.scale).round() as i32;
        let x = mi.rcWork.right - panel.w - margin;
        let y = mi.rcWork.bottom - panel.h - margin;
        let slide = (SLIDE * panel.scale).round() as i32;

        let screen = GetDC(None);
        let dc = CreateCompatibleDC(Some(screen));
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: panel.w,
                biHeight: -panel.h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        let result = (|| -> Result<()> {
            let bmp = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0).context("CreateDIBSection")?;
            let old = SelectObject(dc, bmp.into());
            std::ptr::copy_nonoverlapping(panel.bgra.as_ptr(), bits as *mut u8, panel.bgra.len());
            let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: 0, AlphaFormat: AC_SRC_ALPHA as u8 };
            let pos = POINT { x, y: y + slide };
            let size = SIZE { cx: panel.w, cy: panel.h };
            let src = POINT { x: 0, y: 0 };
            let r = UpdateLayeredWindow(hwnd, Some(screen), Some(&pos), Some(&size), Some(dc), Some(&src), COLORREF(0), Some(&blend), ULW_ALPHA);
            SelectObject(dc, old);
            let _ = DeleteObject(bmp.into());
            r.context("UpdateLayeredWindow")
        })();
        let _ = DeleteDC(dc);
        ReleaseDC(None, screen);
        result?;

        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), x, y + slide, 0, 0, SWP_NOACTIVATE | SWP_NOSIZE);
        STATE.with(|st| {
            *st.borrow_mut() = State { phase: Phase::In, since: Instant::now(), hold_ms: panel.seconds * 1000.0, x, y, slide };
        });
        SetTimer(Some(hwnd), TIMER_ID, 15, None);
    }
    Ok(())
}

fn ease_out(t: f64) -> f64 {
    1.0 - (1.0 - t.clamp(0.0, 1.0)).powi(3)
}

fn tick(hwnd: HWND) {
    STATE.with(|st| {
        let mut s = st.borrow_mut();
        let ms = s.since.elapsed().as_secs_f64() * 1000.0;
        match s.phase {
            Phase::In => {
                let p = ease_out(ms / FADE_IN_MS);
                set_alpha(hwnd, OPACITY * p);
                let dy = ((1.0 - p) * s.slide as f64).round() as i32;
                unsafe {
                    let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), s.x, s.y + dy, 0, 0, SWP_NOACTIVATE | SWP_NOSIZE);
                }
                if ms >= FADE_IN_MS {
                    s.phase = Phase::Hold;
                    s.since = Instant::now();
                }
            }
            Phase::Hold => {
                if ms >= s.hold_ms {
                    s.phase = Phase::Out;
                    s.since = Instant::now();
                }
            }
            Phase::Out => {
                let p = (ms / FADE_OUT_MS).clamp(0.0, 1.0);
                set_alpha(hwnd, OPACITY * (1.0 - p));
                if p >= 1.0 {
                    s.phase = Phase::Hidden;
                    unsafe {
                        let _ = KillTimer(Some(hwnd), TIMER_ID);
                        let _ = ShowWindow(hwnd, SW_HIDE);
                    }
                }
            }
            Phase::Hidden => unsafe {
                let _ = KillTimer(Some(hwnd), TIMER_ID);
            },
        }
    });
}

unsafe extern "system" fn overlay_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_OVERLAY_SHOW => {
            // SAFETY: отправитель передал владение Box<Panel> через LPARAM.
            let panel = unsafe { Box::from_raw(lparam.0 as *mut Panel) };
            if let Err(e) = show(hwnd, &panel) {
                crate::log!("плашка: {e:#}");
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_ID => {
            tick(hwnd);
            LRESULT(0)
        }
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// Сохраняет карточку в PNG (для проверки внешнего вида без игры).
pub fn save_png(panel: &Panel, path: &std::path::Path, background: (u8, u8, u8)) -> Result<()> {
    let mut img = Mat::new_rows_cols_with_default(panel.h, panel.w, CV_8UC3, bgr(background))?;
    let d = img.data_bytes_mut()?;
    for i in 0..(panel.w * panel.h) as usize {
        let a = panel.bgra[i * 4 + 3] as u32;
        for k in 0..3 {
            // Предумноженный цвет поверх фона.
            d[i * 3 + k] = (panel.bgra[i * 4 + k] as u32 + d[i * 3 + k] as u32 * (255 - a) / 255).min(255) as u8;
        }
    }
    opencv::imgcodecs::imwrite(path, &img, &opencv::core::Vector::new())?;
    Ok(())
}
