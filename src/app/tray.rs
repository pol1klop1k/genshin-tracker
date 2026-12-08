//! Значок в трее, его меню, всплывающие уведомления и мелкие помощники WinAPI
//! (буфер обмена, открытие папки, звук).

use std::path::Path;

use anyhow::{bail, Context, Result};
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{HGLOBAL, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard};
use windows::Win32::System::Diagnostics::Debug::MessageBeep;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{GlobalLock, GlobalUnlock};
use windows::Win32::UI::Shell::{
    ShellExecuteW, Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_ERROR, NIIF_INFO, NIIF_NOSOUND, NIIF_WARNING, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NOTIFYICONDATAW, NOTIFY_ICON_INFOTIP_FLAGS,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DestroyMenu, GetCursorPos, LoadIconW, PostMessageW, RegisterClassW, SetForegroundWindow, TrackPopupMenu,
    IDI_APPLICATION, MB_ICONASTERISK, MB_ICONHAND, MB_OK, MF_GRAYED, MF_SEPARATOR, MF_STRING, SW_SHOWNORMAL, TPM_RETURNCMD, TPM_RIGHTBUTTON, WINDOW_EX_STYLE,
    WM_APP, WM_NULL, WNDCLASSW, WS_OVERLAPPED,
};

/// Сообщение от значка в трее.
pub const WM_TRAY: u32 = WM_APP + 1;
const ICON_ID: u32 = 1;

pub const CMD_COOKIE: u32 = 100;
pub const CMD_REFRESH: u32 = 101;
pub const CMD_CONFIG: u32 = 102;
pub const CMD_LOG: u32 = 103;
pub const CMD_EXIT: u32 = 104;
pub const CMD_KEY_MARK: u32 = 105;
pub const CMD_KEY_UNDO: u32 = 106;
pub const CMD_MAP: u32 = 107;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Info,
    Success,
    Warning,
    Error,
}

fn copy_wide(dst: &mut [u16], s: &str) {
    let mut i = 0;
    for u in s.encode_utf16() {
        if i + 1 >= dst.len() {
            break;
        }
        dst[i] = u;
        i += 1;
    }
    dst[i] = 0;
}

fn base_data(hwnd: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW { cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32, hWnd: hwnd, uID: ICON_ID, ..Default::default() }
}

/// Скрытое окно, которое получает хоткеи и сообщения трея.
pub fn create_window(wndproc: unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT) -> Result<HWND> {
    unsafe {
        let instance = GetModuleHandleW(None).context("GetModuleHandleW")?;
        let class = w!("GenshinTrackerTray");
        let wc = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: instance.into(), lpszClassName: class, ..Default::default() };
        if RegisterClassW(&wc) == 0 {
            bail!("RegisterClassW не сработал");
        }
        let hwnd = CreateWindowExW(WINDOW_EX_STYLE(0), class, w!("genshin-tracker"), WS_OVERLAPPED, 0, 0, 0, 0, None, None, Some(instance.into()), None)
            .context("CreateWindowExW")?;
        Ok(hwnd)
    }
}

pub fn add_icon(hwnd: HWND, tip: &str) -> Result<()> {
    let mut nid = base_data(hwnd);
    nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    nid.uCallbackMessage = WM_TRAY;
    nid.hIcon = unsafe { LoadIconW(None, IDI_APPLICATION) }.context("LoadIconW")?;
    copy_wide(&mut nid.szTip, tip);
    if !unsafe { Shell_NotifyIconW(NIM_ADD, &nid) }.as_bool() {
        bail!("не удалось добавить значок в трей");
    }
    Ok(())
}

pub fn remove_icon(hwnd: HWND) {
    let nid = base_data(hwnd);
    unsafe {
        let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
    }
}

/// Отправляет уведомления из любого потока: хранит окна как числа, потому что
/// `HWND` не `Send`. Если задано окно плашки — показывает плашку, иначе
/// обычное уведомление Windows.
#[derive(Clone, Copy)]
pub struct Notifier {
    hwnd: isize,
    overlay: isize,
    sound: bool,
    seconds: f64,
}

impl Notifier {
    /// `overlay` — окно плашки (`None` — уведомления Windows).
    pub fn new(hwnd: HWND, overlay: Option<HWND>, sound: bool, seconds: f64) -> Self {
        Self { hwnd: hwnd.0 as isize, overlay: overlay.map_or(0, |h| h.0 as isize), sound, seconds }
    }

    /// Масштаб и размер фрагмента карты для плашки (если плашка включена).
    pub fn image_size(&self) -> Option<(f64, opencv::core::Size)> {
        (self.overlay != 0).then(|| {
            let s = super::overlay::ui_scale();
            (s, super::overlay::image_size(s))
        })
    }

    pub fn notify(&self, kind: Kind, title: &str, text: &str) {
        self.notify_image(kind, title, text, None);
    }

    /// Уведомление с фрагментом карты (показывается только на плашке).
    pub fn notify_image(&self, kind: Kind, title: &str, text: &str, image: Option<opencv::core::Mat>) {
        if self.overlay != 0 {
            let spec = super::overlay::PanelSpec { kind, title: title.to_string(), text: text.to_string(), image };
            match super::overlay::render_panel(&spec, super::overlay::ui_scale(), self.seconds) {
                Ok(panel) => {
                    let ptr = Box::into_raw(Box::new(panel));
                    let sent = unsafe { PostMessageW(Some(HWND(self.overlay as *mut _)), super::overlay::WM_OVERLAY_SHOW, WPARAM(0), LPARAM(ptr as isize)) };
                    if sent.is_err() {
                        // SAFETY: сообщение не ушло — владение осталось у нас.
                        drop(unsafe { Box::from_raw(ptr) });
                    }
                }
                Err(e) => crate::log!("плашка не нарисована: {e:#}"),
            }
        } else {
            self.balloon(kind, title, text);
        }
        self.beep(kind);
    }

    fn balloon(&self, kind: Kind, title: &str, text: &str) {
        let mut nid = base_data(HWND(self.hwnd as *mut _));
        nid.uFlags = NIF_INFO;
        copy_wide(&mut nid.szInfoTitle, title);
        copy_wide(&mut nid.szInfo, text);
        let icon = match kind {
            Kind::Info | Kind::Success => NIIF_INFO,
            Kind::Warning => NIIF_WARNING,
            Kind::Error => NIIF_ERROR,
        };
        // Звук свой (короткий системный), стандартный звук уведомления отключаем.
        nid.dwInfoFlags = NOTIFY_ICON_INFOTIP_FLAGS(icon.0 | NIIF_NOSOUND.0);
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    }

    fn beep(&self, kind: Kind) {
        if self.sound {
            let beep = match kind {
                Kind::Success => Some(MB_OK),
                Kind::Warning | Kind::Error => Some(MB_ICONHAND),
                Kind::Info => None,
            };
            if let Some(b) = beep {
                unsafe {
                    let _ = MessageBeep(b);
                }
            }
        }
    }

    /// Разбудить главный поток (например, чтобы завершить приложение).
    pub fn post(&self, msg: u32) {
        unsafe {
            let _ = PostMessageW(Some(HWND(self.hwnd as *mut _)), msg, WPARAM(0), LPARAM(0));
        }
    }
}

/// Меняет подсказку значка в трее.
pub fn set_tip(hwnd: HWND, tip: &str) {
    let mut nid = base_data(hwnd);
    nid.uFlags = NIF_TIP;
    copy_wide(&mut nid.szTip, tip);
    unsafe {
        let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
    }
}

/// Показывает меню трея у курсора и возвращает выбранную команду (0 — ничего).
pub fn show_menu(hwnd: HWND, has_cookie: bool, status: &str, mark_key: &str, undo_key: &str) -> u32 {
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return 0 };
        let status = HSTRING::from(status);
        let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, PCWSTR(status.as_ptr()));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, CMD_MAP as usize, w!("Открыть карту HoYoLAB"));
        let cookie_label = if has_cookie { w!("Обновить cookie HoYoLAB из буфера обмена") } else { w!("Вставить cookie HoYoLAB из буфера обмена") };
        let _ = AppendMenuW(menu, MF_STRING, CMD_COOKIE as usize, cookie_label);
        let mark_label = HSTRING::from(format!("Клавиша отметки: {mark_key} — изменить…"));
        let undo_label = HSTRING::from(format!("Клавиша отмены: {undo_key} — изменить…"));
        let _ = AppendMenuW(menu, MF_STRING, CMD_KEY_MARK as usize, PCWSTR(mark_label.as_ptr()));
        let _ = AppendMenuW(menu, MF_STRING, CMD_KEY_UNDO as usize, PCWSTR(undo_label.as_ptr()));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, CMD_REFRESH as usize, w!("Обновить данные карты"));
        let _ = AppendMenuW(menu, MF_STRING, CMD_CONFIG as usize, w!("Открыть папку настроек"));
        let _ = AppendMenuW(menu, MF_STRING, CMD_LOG as usize, w!("Открыть лог"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, CMD_EXIT as usize, w!("Выход"));
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        // Без этого меню не закрывается по клику мимо него.
        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, pt.x, pt.y, None, hwnd, None);
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        cmd.0 as u32
    }
}

/// Текст из буфера обмена.
pub fn read_clipboard(hwnd: HWND) -> Option<String> {
    const CF_UNICODETEXT: u32 = 13;
    unsafe {
        OpenClipboard(Some(hwnd)).ok()?;
        let text = (|| {
            let handle = GetClipboardData(CF_UNICODETEXT).ok()?;
            let global = HGLOBAL(handle.0);
            let ptr = GlobalLock(global) as *const u16;
            if ptr.is_null() {
                return None;
            }
            let mut len = 0;
            while *ptr.add(len) != 0 && len < 1 << 20 {
                len += 1;
            }
            let s = String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len));
            let _ = GlobalUnlock(global);
            Some(s)
        })();
        let _ = CloseClipboard();
        text
    }
}

/// Открывает файл или папку в проводнике / программе по умолчанию.
pub fn open_path(path: &Path) {
    let p = HSTRING::from(path.as_os_str());
    unsafe {
        ShellExecuteW(None, w!("open"), &p, None, None, SW_SHOWNORMAL);
    }
}

/// Открывает ссылку в браузере по умолчанию.
pub fn open_url(url: &str) {
    let u = HSTRING::from(url);
    unsafe {
        ShellExecuteW(None, w!("open"), &u, None, None, SW_SHOWNORMAL);
    }
}

/// Короткий звук «информация» (для старта приложения).
pub fn beep_info() {
    unsafe {
        let _ = MessageBeep(MB_ICONASTERISK);
    }
}
