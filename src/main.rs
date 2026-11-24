//! genshin-tracker: значок в трее. По хоткею снимает миникарту игры, находит
//! ближайшую неотмеченную точку и отмечает её на интерактивной карте HoYoLAB.

#![windows_subsystem = "windows"]

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::OnceLock;

use anyhow::{Context, Result};
use windows::core::{w, HSTRING};
use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
use windows::Win32::UI::Input::KeyboardAndMouse::{RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_NOREPEAT};
use windows::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, DispatchMessageW, GetMessageW, MessageBoxW, PostQuitMessage, RegisterWindowMessageW, TranslateMessage, MB_ICONERROR, MB_ICONWARNING,
    MB_OK, MSG, WM_CLOSE, WM_CONTEXTMENU, WM_HOTKEY, WM_LBUTTONUP, WM_RBUTTONUP,
};

use genshin_tracker::app::config::Config;
use genshin_tracker::app::hotkey::Hotkey;
use genshin_tracker::app::mapdata::Paths;
use genshin_tracker::app::tray::{self, Kind, Notifier, CMD_CONFIG, CMD_COOKIE, CMD_EXIT, CMD_LOG, CMD_REFRESH, WM_TRAY};
use genshin_tracker::app::worker::{Command, Worker};
use genshin_tracker::log;

const HOTKEY_MARK: i32 = 1;
const HOTKEY_UNDO: i32 = 2;

/// Всё, что нужно оконной процедуре (она вызывается системой без контекста).
struct Shared {
    tx: Sender<Command>,
    paths: Paths,
    tip: String,
}

static SHARED: OnceLock<Shared> = OnceLock::new();
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);

fn message_box(text: &str, error: bool) {
    let icon = if error { MB_ICONERROR } else { MB_ICONWARNING };
    unsafe {
        MessageBoxW(None, &HSTRING::from(text), w!("genshin-tracker"), MB_OK | icon);
    }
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

    let hwnd = tray::create_window(wndproc)?;
    TASKBAR_CREATED.store(unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) }, Ordering::Relaxed);
    let tip = format!("genshin-tracker — {} отметить, {} отменить", cfg.hotkey_mark, cfg.hotkey_undo);
    tray::add_icon(hwnd, &tip)?;
    let notifier = Notifier::new(hwnd, cfg.sound);

    let mut failed = Vec::new();
    for (id, key, name) in [(HOTKEY_MARK, mark_key, &cfg.hotkey_mark), (HOTKEY_UNDO, undo_key, &cfg.hotkey_undo)] {
        let mods = HOT_KEY_MODIFIERS(key.modifiers) | MOD_NOREPEAT;
        if unsafe { RegisterHotKey(Some(hwnd), id, mods, key.vk) }.is_err() {
            failed.push(name.clone());
        }
    }

    let (tx, rx) = channel();
    let worker = Worker::new(Paths::detect()?, cfg.clone(), notifier);
    let has_cookie = worker.has_cookie();
    let handle = std::thread::Builder::new().name("worker".into()).spawn(move || worker.run(rx))?;
    let _ = SHARED.set(Shared { tx: tx.clone(), paths, tip });

    if !failed.is_empty() {
        log!("хоткеи заняты: {failed:?}");
        notifier.notify(Kind::Error, "Хоткей занят другой программой", &format!("{} — выберите другой в config.toml.", failed.join(", ")));
    } else if !has_cookie {
        notifier.notify(
            Kind::Info,
            "genshin-tracker запущен",
            "Подключите аккаунт HoYoLAB: скопируйте cookie и выберите «Вставить cookie» в меню значка.",
        );
    } else {
        notifier.notify(Kind::Info, "genshin-tracker запущен", &format!("{} — отметить точку рядом, {} — отменить.", cfg.hotkey_mark, cfg.hotkey_undo));
    }

    let mut msg = MSG::default();
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    log!("выход");
    let _ = tx.send(Command::Quit);
    let _ = handle.join();
    unsafe {
        let _ = UnregisterHotKey(Some(hwnd), HOTKEY_MARK);
        let _ = UnregisterHotKey(Some(hwnd), HOTKEY_UNDO);
    }
    tray::remove_icon(hwnd);
    Ok(())
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let Some(shared) = SHARED.get() else { return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) } };
    match msg {
        WM_HOTKEY => {
            let cmd = if wparam.0 as i32 == HOTKEY_UNDO { Command::Undo } else { Command::Mark };
            let _ = shared.tx.send(cmd);
            LRESULT(0)
        }
        WM_TRAY => {
            let event = (lparam.0 & 0xFFFF) as u32;
            if event == WM_RBUTTONUP || event == WM_LBUTTONUP || event == WM_CONTEXTMENU {
                let has_cookie = shared.paths.cookie_file().exists();
                let status = if has_cookie { "Аккаунт HoYoLAB подключён" } else { "Аккаунт HoYoLAB не подключён" };
                match tray::show_menu(hwnd, has_cookie, status) {
                    CMD_COOKIE => match tray::read_clipboard(hwnd) {
                        Some(text) => {
                            let _ = shared.tx.send(Command::SetCookie(text));
                        }
                        None => Notifier::new(hwnd, false).notify(Kind::Error, "Буфер обмена пуст", "Скопируйте cookie HoYoLAB и повторите."),
                    },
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
            let _ = tray::add_icon(hwnd, &shared.tip);
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}
