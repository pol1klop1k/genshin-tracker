//! genshin-tracker: значок в трее. По хоткею снимает миникарту игры, находит
//! ближайшую неотмеченную точку и отмечает её на интерактивной карте HoYoLAB.

#![windows_subsystem = "windows"]

use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Mutex, OnceLock};

use anyhow::{Context, Result};
use windows::core::{w, HSTRING};
use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_NOREPEAT};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DefWindowProcW, DispatchMessageW, GetMessageW, KillTimer, MessageBoxW, PostMessageW, PostQuitMessage, RegisterWindowMessageW,
    SetTimer, SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, HHOOK, KBDLLHOOKSTRUCT, MB_ICONERROR, MB_ICONWARNING, MB_OK, MSG, WH_KEYBOARD_LL,
    WM_APP, WM_CLOSE, WM_CONTEXTMENU, WM_HOTKEY, WM_KEYDOWN, WM_LBUTTONUP, WM_RBUTTONUP, WM_SYSKEYDOWN, WM_TIMER,
};

use genshin_tracker::app::config::{self, Config};
use genshin_tracker::app::hotkey::{is_modifier_vk, Hotkey, MOD_ALT, MOD_CONTROL, MOD_SHIFT, MOD_WIN};
use genshin_tracker::app::mapdata::Paths;
use genshin_tracker::app::tray::{self, Kind, Notifier, CMD_CONFIG, CMD_COOKIE, CMD_EXIT, CMD_KEY_MARK, CMD_KEY_UNDO, CMD_LOG, CMD_MAP, CMD_REFRESH, WM_TRAY};
use genshin_tracker::app::worker::{Command, Worker};
use genshin_tracker::app::overlay;
use genshin_tracker::log;

const HOTKEY_MARK: i32 = 1;
const HOTKEY_UNDO: i32 = 2;
/// Нажатие, перехваченное при выборе новой клавиши: WPARAM — vk, LPARAM — модификаторы.
const WM_KEY_CAPTURED: u32 = WM_APP + 3;
/// Выбор клавиши отменён (Esc или таймаут).
const WM_KEY_CANCELLED: u32 = WM_APP + 4;
const CAPTURE_TIMER: usize = 99;
const CAPTURE_TIMEOUT_MS: u32 = 15_000;

/// Всё, что нужно оконной процедуре (она вызывается системой без контекста).
struct Shared {
    tx: Sender<Command>,
    paths: Paths,
    notifier: Notifier,
}

static SHARED: OnceLock<Shared> = OnceLock::new();
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);
/// Текущие клавиши: (отметить, отменить).
static KEYS: Mutex<Option<(Hotkey, Hotkey)>> = Mutex::new(None);
/// Окно трея — куда хук отправляет перехваченное нажатие.
static TRAY_HWND: AtomicIsize = AtomicIsize::new(0);
/// Активный хук клавиатуры (только на время выбора клавиши).
static HOOK: AtomicIsize = AtomicIsize::new(0);
/// Какую клавишу выбираем: HOTKEY_MARK / HOTKEY_UNDO, 0 — не выбираем.
static CAPTURE: AtomicIsize = AtomicIsize::new(0);

fn message_box(text: &str, error: bool) {
    let icon = if error { MB_ICONERROR } else { MB_ICONWARNING };
    unsafe {
        MessageBoxW(None, &HSTRING::from(text), w!("genshin-tracker"), MB_OK | icon);
    }
}

fn keys() -> (Hotkey, Hotkey) {
    KEYS.lock().unwrap().expect("клавиши заданы при запуске")
}

fn tip() -> String {
    let (m, u) = keys();
    format!("genshin-tracker — {m} отметить, {u} отменить")
}

fn register(hwnd: HWND, id: i32, key: Hotkey) -> bool {
    let mods = HOT_KEY_MODIFIERS(key.modifiers) | MOD_NOREPEAT;
    unsafe { RegisterHotKey(Some(hwnd), id, mods, key.vk) }.is_ok()
}

fn main() {
    if let Err(e) = run() {
        log!("фатальная ошибка: {e:#}");
        message_box(&format!("{e:#}"), true);
    }
}

fn run() -> Result<()> {
    // Один экземпляр: второй запуск только предупреждает.
    let _mutex = unsafe { CreateMutexW(None, true, w!("Local\\genshin-tracker")) }.context("CreateMutexW")?;
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        message_box("genshin-tracker уже запущен — значок в трее.", false);
        return Ok(());
    }
    // Реальные пиксели экрана при масштабе Windows 125–200%.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    let paths = Paths::detect()?;
    genshin_tracker::app::log::init(&paths.log_file());
    log!("запуск genshin-tracker {}", env!("CARGO_PKG_VERSION"));
    let cfg = Config::load_or_create(&paths.config_file()).with_context(|| format!("настройки: {}", paths.config_file().display()))?;
    let mark_key = Hotkey::parse(&cfg.hotkey_mark).context("hotkey_mark")?;
    let undo_key = Hotkey::parse(&cfg.hotkey_undo).context("hotkey_undo")?;
    *KEYS.lock().unwrap() = Some((mark_key, undo_key));

    let hwnd = tray::create_window(wndproc)?;
    TRAY_HWND.store(hwnd.0 as isize, Ordering::Relaxed);
    TASKBAR_CREATED.store(unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) }, Ordering::Relaxed);
    tray::add_icon(hwnd, &tip())?;
    let overlay_hwnd = if cfg.overlay {
        match overlay::create_window() {
            Ok(h) => Some(h),
            Err(e) => {
                log!("плашка недоступна, будут уведомления Windows: {e:#}");
                None
            }
        }
    } else {
        None
    };
    let notifier = Notifier::new(hwnd, overlay_hwnd, cfg.sound, cfg.overlay_seconds);

    let mut failed = Vec::new();
    for (id, key) in [(HOTKEY_MARK, mark_key), (HOTKEY_UNDO, undo_key)] {
        if !register(hwnd, id, key) {
            failed.push(key.to_string());
        }
    }

    let (tx, rx) = channel();
    let worker = Worker::new(Paths::detect()?, cfg.clone(), notifier);
    let has_cookie = worker.has_cookie();
    let handle = std::thread::Builder::new().name("worker".into()).spawn(move || worker.run(rx))?;
    let _ = SHARED.set(Shared { tx: tx.clone(), paths, notifier });

    if !failed.is_empty() {
        log!("хоткеи заняты: {failed:?}");
        notifier.notify(Kind::Error, "Клавиша занята другой программой", &format!("{} — выберите другую в меню значка", failed.join(", ")));
    } else if !has_cookie {
        notifier.notify(Kind::Info, "genshin-tracker запущен", "Подключите HoYoLAB: «Вставить cookie» в меню значка");
    } else {
        notifier.notify(Kind::Info, "genshin-tracker запущен", &format!("{mark_key} — отметить, {undo_key} — отменить"));
    }

    let mut msg = MSG::default();
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    log!("выход");
    stop_capture(hwnd);
    let _ = tx.send(Command::Quit);
    let _ = handle.join();
    unsafe {
        let _ = UnregisterHotKey(Some(hwnd), HOTKEY_MARK);
        let _ = UnregisterHotKey(Some(hwnd), HOTKEY_UNDO);
    }
    tray::remove_icon(hwnd);
    Ok(())
}

// ---- выбор новой клавиши ----

fn start_capture(hwnd: HWND, target: i32, notifier: &Notifier) {
    stop_capture(hwnd);
    let hook = unsafe {
        let instance = GetModuleHandleW(None).ok();
        SetWindowsHookExW(WH_KEYBOARD_LL, Some(capture_hook), instance.map(Into::into), 0)
    };
    match hook {
        Ok(h) => {
            HOOK.store(h.0 as isize, Ordering::SeqCst);
            CAPTURE.store(target as isize, Ordering::SeqCst);
            unsafe { SetTimer(Some(hwnd), CAPTURE_TIMER, CAPTURE_TIMEOUT_MS, None) };
            let what = if target == HOTKEY_MARK { "отметки" } else { "отмены" };
            notifier.notify(Kind::Info, &format!("Нажмите новую клавишу {what}"), "Можно с Ctrl, Alt, Shift · Esc — отмена");
        }
        Err(e) => {
            log!("хук клавиатуры: {e}");
            notifier.notify(Kind::Error, "Не удалось перехватить клавиатуру", "Задайте клавишу в config.toml");
        }
    }
}

fn stop_capture(hwnd: HWND) {
    CAPTURE.store(0, Ordering::SeqCst);
    let h = HOOK.swap(0, Ordering::SeqCst);
    if h != 0 {
        unsafe {
            let _ = UnhookWindowsHookEx(HHOOK(h as *mut _));
        }
    }
    unsafe {
        let _ = KillTimer(Some(hwnd), CAPTURE_TIMER);
    }
}

fn current_modifiers() -> u32 {
    let down = |vk: i32| unsafe { GetAsyncKeyState(vk) } as u16 & 0x8000 != 0;
    let mut m = 0;
    if down(0x11) {
        m |= MOD_CONTROL;
    }
    if down(0x12) {
        m |= MOD_ALT;
    }
    if down(0x10) {
        m |= MOD_SHIFT;
    }
    if down(0x5B) || down(0x5C) {
        m |= MOD_WIN;
    }
    m
}

/// Низкоуровневый хук: первое нажатие не-модификатора уходит окну трея и не
/// доходит до других программ.
unsafe extern "system" fn capture_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 && CAPTURE.load(Ordering::SeqCst) != 0 && (wparam.0 as u32 == WM_KEYDOWN || wparam.0 as u32 == WM_SYSKEYDOWN) {
        // SAFETY: для WH_KEYBOARD_LL lparam указывает на KBDLLHOOKSTRUCT.
        let info = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        let vk = info.vkCode;
        if !is_modifier_vk(vk) {
            let tray = HWND(TRAY_HWND.load(Ordering::Relaxed) as *mut _);
            let msg = if vk == 0x1B { (WM_KEY_CANCELLED, 0, 0) } else { (WM_KEY_CAPTURED, vk as usize, current_modifiers() as isize) };
            unsafe {
                let _ = PostMessageW(Some(tray), msg.0, WPARAM(msg.1), LPARAM(msg.2));
            }
            return LRESULT(1);
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// Применяет новую клавишу: регистрирует, сохраняет в config.toml, обновляет подсказку.
fn rebind(hwnd: HWND, target: i32, new: Hotkey, shared: &Shared) {
    let (mark, undo) = keys();
    let (old, other, what, key_name) = if target == HOTKEY_MARK { (mark, undo, "отметки", "hotkey_mark") } else { (undo, mark, "отмены", "hotkey_undo") };
    let n = &shared.notifier;
    if new == old {
        n.notify(Kind::Info, &format!("Клавиша {what} не изменилась"), &new.to_string());
        return;
    }
    if new == other {
        n.notify(Kind::Warning, &format!("{new} уже занята"), "Эта клавиша назначена на другое действие");
        return;
    }
    unsafe {
        let _ = UnregisterHotKey(Some(hwnd), target);
    }
    if !register(hwnd, target, new) {
        register(hwnd, target, old);
        n.notify(Kind::Error, &format!("{new} занята другой программой"), &format!("Осталась прежняя: {old}"));
        return;
    }
    let path = shared.paths.config_file();
    if let Err(e) = config::set_value(&path, key_name, &config::toml_string(&new.to_string())) {
        log!("сохранение клавиши: {e:#}");
        n.notify(Kind::Warning, &format!("Клавиша {what}: {new}"), "Работает до перезапуска — config.toml не сохранён");
    } else if new.steals_game_key() {
        n.notify(Kind::Warning, &format!("Клавиша {what}: {new}"), "В игре эта клавиша перестанет работать");
    } else {
        n.notify(Kind::Success, &format!("Клавиша {what}: {new}"), "Сохранено в настройках");
    }
    let mut keys = KEYS.lock().unwrap();
    *keys = Some(if target == HOTKEY_MARK { (new, undo) } else { (mark, new) });
    drop(keys);
    log!("клавиша {what}: {new}");
    tray::set_tip(hwnd, &tip());
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let Some(shared) = SHARED.get() else { return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) } };
    match msg {
        WM_HOTKEY => {
            let cmd = if wparam.0 as i32 == HOTKEY_UNDO { Command::Undo } else { Command::Mark };
            let _ = shared.tx.send(cmd);
            LRESULT(0)
        }
        WM_KEY_CAPTURED => {
            let target = CAPTURE.load(Ordering::SeqCst) as i32;
            stop_capture(hwnd);
            if target != 0 {
                rebind(hwnd, target, Hotkey { modifiers: lparam.0 as u32, vk: wparam.0 as u32 }, shared);
            }
            LRESULT(0)
        }
        WM_KEY_CANCELLED => {
            stop_capture(hwnd);
            shared.notifier.notify(Kind::Info, "Выбор клавиши отменён", "Клавиши остались прежними");
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == CAPTURE_TIMER => {
            if CAPTURE.load(Ordering::SeqCst) != 0 {
                stop_capture(hwnd);
                shared.notifier.notify(Kind::Info, "Выбор клавиши отменён", "Клавиша не была нажата за 15 секунд");
            }
            LRESULT(0)
        }
        WM_TRAY => {
            let event = (lparam.0 & 0xFFFF) as u32;
            if event == WM_RBUTTONUP || event == WM_LBUTTONUP || event == WM_CONTEXTMENU {
                let has_cookie = shared.paths.cookie_file().exists();
                let status = if has_cookie { "Аккаунт HoYoLAB подключён" } else { "Аккаунт HoYoLAB не подключён" };
                let (mark, undo) = keys();
                match tray::show_menu(hwnd, has_cookie, status, &mark.to_string(), &undo.to_string()) {
                    CMD_COOKIE => match tray::read_clipboard(hwnd) {
                        Some(text) => {
                            let _ = shared.tx.send(Command::SetCookie(text));
                        }
                        None => shared.notifier.notify(Kind::Error, "Буфер обмена пуст", "Скопируйте cookie HoYoLAB и повторите"),
                    },
                    CMD_MAP => {
                        let _ = shared.tx.send(Command::OpenMap);
                    }
                    CMD_KEY_MARK => start_capture(hwnd, HOTKEY_MARK, &shared.notifier),
                    CMD_KEY_UNDO => start_capture(hwnd, HOTKEY_UNDO, &shared.notifier),
                    CMD_REFRESH => {
                        let _ = shared.tx.send(Command::Refresh);
                    }
                    CMD_CONFIG => tray::open_path(&shared.paths.config),
                    CMD_LOG => tray::open_path(&shared.paths.log_file()),
                    CMD_EXIT => unsafe { PostQuitMessage(0) },
                    _ => {}
                }
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        m if m != 0 && m == TASKBAR_CREATED.load(Ordering::Relaxed) => {
            // Проводник перезапустился — значок нужно добавить заново.
            let _ = tray::add_icon(hwnd, &tip());
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}
