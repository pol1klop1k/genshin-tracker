//! Рабочий поток: вся тяжёлая работа (захват, поиск, сеть) идёт здесь, главный
//! поток только принимает хоткеи и команды меню.
//!
//! Поток спит в `recv`/`recv_timeout` (ожидание ядра, 0% CPU). Данные карты
//! загружаются при первом нажатии и выгружаются после `idle_unload_minutes`
//! без нажатий.

use std::collections::HashSet;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use anyhow::Result;

use super::capture::{capture_minimap, CaptureError};
use super::config::Config;
use super::mapdata::{self, MapData, Paths, MAP_ID};
use super::secrets;
use super::tray::{Kind, Notifier};
use crate::hoyolab::{Credentials, MarkClient, MarkError};
use crate::locate::layers::SURFACE;
use crate::log;

/// Сколько прошлая позиция считается «свежей» для локального поиска.
const PRIOR_TTL: Duration = Duration::from_secs(15 * 60);
/// Сколько последних отметок можно отменить.
const UNDO_DEPTH: usize = 20;

/// Ссылка на интерактивную карту HoYoLAB с центром в позиции (сайт ждёт `center=y,x`).
pub fn map_link(lang: &str, pos: [f64; 2]) -> String {
    format!("https://act.hoyolab.com/ys/app/interactive-map/index.html?lang={lang}#/map/{MAP_ID}?center={:.2},{:.2}&zoom=0.00", pos[1], pos[0])
}

#[derive(Debug)]
pub enum Command {
    Mark,
    Undo,
    SetCookie(String),
    Refresh,
    Quit,
}

pub struct Worker {
    paths: Paths,
    cfg: Config,
    notifier: Notifier,
    marks: MarkClient,
    creds: Option<Credentials>,
    data: Option<MapData>,
    marked: Option<HashSet<u64>>,
    /// Время, позиция, этаж и масштаб последнего удачного поиска.
    last_fix: Option<(Instant, [f64; 2], u32, f64)>,
    undo: Vec<(u64, String)>,
}

impl Worker {
    pub fn new(paths: Paths, cfg: Config, notifier: Notifier) -> Self {
        let creds = match secrets::load(&paths.cookie_file()) {
            Ok(c) => c,
            Err(e) => {
                log!("cookie не загружены: {e:#}");
                None
            }
        };
        let marks = MarkClient::new(cfg.lang.clone(), cfg.map_version_header.clone());
        Self { paths, cfg, notifier, marks, creds, data: None, marked: None, last_fix: None, undo: Vec::new() }
    }

    pub fn has_cookie(&self) -> bool {
        self.creds.is_some()
    }

    pub fn run(mut self, rx: Receiver<Command>) {
        let idle = Duration::from_secs(self.cfg.idle_unload_minutes.max(1) * 60);
        loop {
            let cmd = if self.data.is_some() {
                match rx.recv_timeout(idle) {
                    Ok(c) => c,
                    Err(RecvTimeoutError::Timeout) => {
                        log!("простой {} мин: данные карты выгружены", idle.as_secs() / 60);
                        self.data = None;
                        continue;
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            } else {
                match rx.recv() {
                    Ok(c) => c,
                    Err(_) => break,
                }
            };
            match cmd {
                Command::Mark => self.mark(),
                Command::Undo => self.undo(),
                Command::SetCookie(text) => self.set_cookie(&text),
                Command::Refresh => self.refresh(),
                Command::Quit => break,
            }
        }
    }

    fn ensure_data(&mut self, refresh: bool) -> Result<&MapData> {
        if self.data.is_none() || refresh {
            let t = Instant::now();
            let notifier = self.notifier;
            let announced = std::sync::atomic::AtomicBool::new(false);
            let data = mapdata::load(&self.paths, &self.cfg, refresh, |msg: &str| {
                log!("подготовка: {msg}");
                if !announced.swap(true, std::sync::atomic::Ordering::Relaxed) {
                    notifier.notify(Kind::Info, "Готовлю данные карты", "Первый запуск: скачиваю фрагменты карты, это займёт около минуты.");
                }
            })?;
            log!("данные карты загружены за {} мс", t.elapsed().as_millis());
            self.data = Some(data);
        }
        Ok(self.data.as_ref().expect("данные только что загружены"))
    }

    fn ensure_marked(&mut self) -> Result<(), MarkError> {
        if self.marked.is_none() {
            let creds = self.creds.as_ref().ok_or(MarkError::LoggedOut)?;
            let list = self.marks.marked(creds, MAP_ID)?;
            log!("на карте уже отмечено точек: {}", list.len());
            self.marked = Some(list.into_iter().collect());
        }
        Ok(())
    }

    fn name_of(&self, label_id: u32) -> String {
        self.data.as_ref().and_then(|d| d.names.get(&label_id).cloned()).unwrap_or_else(|| format!("категория {label_id}"))
    }

    fn report_mark_error(&mut self, e: &MarkError) {
        log!("ошибка HoYoLAB: {e}");
        if matches!(e, MarkError::LoggedOut) {
            self.marked = None;
        }
        self.notifier.notify(Kind::Error, "HoYoLAB", &e.to_string());
    }

    fn mark(&mut self) {
        let t = Instant::now();
        log!("хоткей: отметить");
        if self.creds.is_none() {
            log!("нет cookie HoYoLAB");
            self.notifier.notify(
                Kind::Warning,
                "Нет cookie HoYoLAB",
                "Скопируйте cookie с act.hoyolab.com и выберите в меню значка «Вставить cookie HoYoLAB из буфера обмена».",
            );
            return;
        }
        // Кадр снимаем сразу, пока игрок стоит на месте; данные грузим потом.
        let cap = match capture_minimap(self.cfg.minimap_rect) {
            Ok(c) => c,
            Err(e) => {
                let in_game = !matches!(e.downcast_ref::<CaptureError>(), Some(CaptureError::NotInGame(_)));
                log!("захват: {e:#}");
                if in_game {
                    self.notifier.notify(Kind::Error, "Не удалось снять миникарту", &format!("{e:#}"));
                } else {
                    self.notifier.notify(Kind::Warning, "Окно игры не активно", "Нажмите хоткей, когда игра на переднем плане.");
                }
                return;
            }
        };
        if let Err(e) = self.ensure_data(false) {
            log!("данные карты: {e:#}");
            self.notifier.notify(Kind::Error, "Нет данных карты", &format!("{e:#}"));
            return;
        }
        if let Err(e) = self.ensure_marked() {
            self.report_mark_error(&e);
            return;
        }

        let recent = self.last_fix.filter(|(at, ..)| at.elapsed() < PRIOR_TTL);
        let prior = recent.map(|(_, p, ..)| p);
        // Масштаб помним дольше позиции: он зависит от места и обстановки, а не от времени.
        let prior_ratio = self.last_fix.map(|(.., r)| r);
        let data = self.data.as_ref().expect("данные загружены");
        let marked = self.marked.as_ref().expect("отметки загружены");
        let fix = match data.searcher.search(&cap.minimap, cap.frame_h, prior, prior_ratio, marked) {
            Ok(f) => f,
            Err(e) => {
                log!("поиск: {e:#}");
                self.notifier.notify(Kind::Error, "Ошибка поиска", &format!("{e:#}"));
                return;
            }
        };
        let search_ms = t.elapsed().as_millis();
        let Some(fix) = fix else {
            log!("позиция не определена [{search_ms} мс]");
            self.notifier.notify(
                Kind::Warning,
                "Позиция не определена",
                "Рядом не нашлось неотмеченных точек включённых категорий, или миникарта не распознана.",
            );
            return;
        };
        self.last_fix = Some((Instant::now(), fix.player, fix.floor, fix.ratio_1440));
        log!(
            "позиция ({:.0}, {:.0}){} score {:.2} (в другом месте {:.2}), масштаб {:.3}, по точке {}, {} поиск, {} проверок, {search_ms} мс; карта: {}",
            fix.player[0],
            fix.player[1],
            if fix.floor == SURFACE { String::new() } else { format!(" этаж {}", fix.floor) },
            fix.score,
            fix.second,
            fix.ratio_1440,
            fix.matched_point,
            if fix.global { "глобальный" } else { "локальный" },
            fix.scanned,
            map_link(&self.cfg.lang, fix.player)
        );
        let Some(target) = fix.nearby.first().cloned() else {
            log!("рядом нет неотмеченных точек");
            self.notifier.notify(Kind::Warning, "Рядом нет неотмеченных точек", &format!("Позиция ({:.0}, {:.0}).", fix.player[0], fix.player[1]));
            return;
        };

        let creds = self.creds.as_ref().expect("cookie проверены выше");
        if let Err(e) = self.marks.set_marked(creds, MAP_ID, &[target.point_id], true) {
            self.report_mark_error(&e);
            return;
        }
        let name = self.name_of(target.label_id);
        self.marked.as_mut().expect("отметки загружены").insert(target.point_id);
        self.undo.push((target.point_id, name.clone()));
        if self.undo.len() > UNDO_DEPTH {
            self.undo.remove(0);
        }
        let more = fix.nearby.len() - 1;
        let floor = if fix.floor == SURFACE { String::new() } else { " (подземелье)".to_string() };
        log!(
            "отмечено: {name} id={} в {:.0} ед.{floor}, score {:.2}, {} поиск, {} мс",
            target.point_id,
            target.dist,
            fix.score,
            if fix.global { "глобальный" } else { "локальный" },
            t.elapsed().as_millis()
        );
        let tail = if more > 0 { format!(" · рядом ещё {more}") } else { String::new() };
        let image = self.snippet(&target, fix.floor, fix.player);
        self.notifier.notify_image(Kind::Success, &format!("Отмечено: {name}"), &format!("{:.0} ед. от вас{floor}{tail}", target.dist), image);
    }

    /// Фрагмент карты вокруг отмеченной точки для плашки (`None` — плашка выключена
    /// или картинку собрать не удалось: отметка от этого не зависит).
    fn snippet(&self, target: &crate::locate::Nearby, floor: u32, player: [f64; 2]) -> Option<opencv::core::Mat> {
        let (scale, size) = self.notifier.image_size()?;
        let data = self.data.as_ref()?;
        let c = data.searcher.candidates.iter().find(|c| c.point_id == target.point_id && c.floor == floor)?;
        let icon = data.icons.load(target.label_id);
        let spec = super::snippet::SnippetSpec { point: c.pos, floor, player, icon: icon.as_ref(), size, width_units: 230.0, ui_scale: scale };
        match super::snippet::render(&data.tiles, &data.layers, &data.frame, &spec) {
            Ok(img) => Some(img),
            Err(e) => {
                log!("фрагмент карты: {e:#}");
                None
            }
        }
    }

    fn undo(&mut self) {
        let Some((id, name)) = self.undo.pop() else {
            self.notifier.notify(Kind::Info, "Нечего отменять", "Отмены доступны для отметок, сделанных в этом сеансе.");
            return;
        };
        let Some(creds) = self.creds.as_ref() else { return };
        match self.marks.set_marked(creds, MAP_ID, &[id], false) {
            Ok(()) => {
                if let Some(m) = self.marked.as_mut() {
                    m.remove(&id);
                }
                log!("отметка снята: {name} id={id}");
                self.notifier.notify(Kind::Success, &format!("Отметка снята: {name}"), "Точка снова не отмечена на карте.");
            }
            Err(e) => {
                self.undo.push((id, name));
                self.report_mark_error(&e);
            }
        }
    }

    fn set_cookie(&mut self, text: &str) {
        let Some(creds) = Credentials::parse(text) else {
            self.notifier.notify(
                Kind::Error,
                "Cookie не найдены",
                "В буфере обмена нет ltuid_v2 и ltoken_v2. Скопируйте значение заголовка Cookie запроса к hoyolab.com.",
            );
            return;
        };
        match self.marks.marked(&creds, MAP_ID) {
            Ok(list) => {
                if let Err(e) = secrets::save(&self.paths.cookie_file(), &creds) {
                    log!("сохранение cookie: {e:#}");
                    self.notifier.notify(Kind::Error, "Cookie не сохранены", &format!("{e:#}"));
                    return;
                }
                log!("cookie обновлены (ltuid_v2={}), отмечено на карте: {}", creds.ltuid_v2, list.len());
                self.notifier.notify(Kind::Success, "Cookie сохранены", &format!("Аккаунт подключён, на карте отмечено точек: {}.", list.len()));
                self.creds = Some(creds);
                self.marked = Some(list.into_iter().collect());
                self.undo.clear();
            }
            Err(e) => self.report_mark_error(&e),
        }
    }

    fn refresh(&mut self) {
        self.marked = None;
        match self.ensure_data(true) {
            Ok(d) => {
                let n = d.searcher.candidates.len();
                self.notifier.notify(Kind::Success, "Данные карты обновлены", &format!("Кандидатов для отметки: {n}."));
            }
            Err(e) => {
                log!("обновление данных: {e:#}");
                self.notifier.notify(Kind::Error, "Не удалось обновить данные", &format!("{e:#}"));
            }
        }
    }
}
