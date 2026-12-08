//! Поиск игрока среди окрестностей точек-кандидатов.
//!
//! Центральный квадрат миникарты сравнивается (`matchTemplate`, нормированная
//! корреляция величины градиента, то есть контуров дорог, берегов и построек:
//! яркость в снежных районах почти однородна и совпадает со многими местами)
//! с окном вокруг каждой точки включённых категорий — отмеченной
//! или нет: позиция определяется по всем точкам, а отмеченные отсеиваются
//! только при выборе, что отмечать.
//!
//! Масштаб миникарты в игре не постоянный (в разных местах отличается в разы),
//! поэтому перебирается несколько масштабов: рядом с прошлой позицией — все
//! сразу, глобально — начиная с последнего удачного. Позиция принимается, только
//! если совпадение достаточно сильное и уникальное: ложные совпадения обычно
//! средние и находятся сразу в нескольких местах.

use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result};
use opencv::core::{Mat, Point, Rect, Size};
use opencv::imgproc;
use opencv::prelude::*;

use super::candidates::Candidate;
use super::coords::{distance, Frame};
use super::layers::{LayerStore, SURFACE};
use super::minimap::{icon_mask, to_gray};
use super::raster::{Gray, Raster};
use super::tiles::TileStore;

/// Множители к откалиброванному масштабу, в порядке перебора по умолчанию.
/// ×1 и ×3.04 — уровни приближения миникарты, подтверждённые на скриншотах
/// (порт Беловодье и Центральный узел); остальные — на случай других уровней.
pub const SCALE_STEPS: [f64; 6] = [1.0, 3.04, 2.0, 1.5, 2.5, 0.75];
/// Уточнение масштаба вокруг найденного: корреляция падает уже при ошибке в 3%.
pub const FINE_STEPS: [f64; 4] = [0.94, 0.97, 1.03, 1.06];
/// Сколько лучших мест уточнять по масштабу.
const FINE_TOP: usize = 3;
/// Сторона шаблона в единицах карты не больше этого: при «отдалённой» миникарте
/// берётся меньше пикселей вокруг центра, чтобы окна поиска не разрастались.
pub const TEMPLATE_MAX_UNITS: f64 = 220.0;

#[derive(Debug, Clone, Copy)]
pub struct SearchParams {
    /// Базовый масштаб: единиц карты на пиксель миникарты при высоте кадра 1440.
    pub ratio_1440: f64,
    /// Минимальная корреляция в полном разрешении, чтобы принять позицию.
    pub accept: f64,
    /// Насколько лучшее совпадение должно опережать лучшее в другом месте.
    pub unique_margin: f64,
    /// Более строгие порог и запас для локального поиска: в нём перебираются все
    /// масштабы сразу, а настоящего места среди кандидатов может не быть
    /// (игрок телепортировался), поэтому слабое совпадение уходит в глобальный поиск.
    pub accept_local: f64,
    pub unique_margin_local: f64,
    /// С какого расстояния (единицы карты) совпадение считается «в другом месте».
    pub distinct_dist: f64,
    /// Сколько лучших кандидатов половинного прохода уточнять.
    pub refine_top: usize,
    /// Радиус локального поиска вокруг прошлой позиции.
    pub local_radius: f64,
    /// Запас окна сверх радиуса категории.
    pub margin: f64,
    pub threads: usize,
}

impl Default for SearchParams {
    fn default() -> Self {
        let cores = std::thread::available_parallelism().map_or(2, |n| n.get());
        Self {
            ratio_1440: 0.415,
            accept: 0.42,
            unique_margin: 0.08,
            accept_local: 0.5,
            unique_margin_local: 0.1,
            distinct_dist: 30.0,
            refine_top: 12,
            local_radius: 600.0,
            margin: 8.0,
            threads: (cores / 2).max(1),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Nearby {
    pub point_id: u64,
    pub label_id: u32,
    pub dist: f64,
}

#[derive(Debug, Clone)]
pub struct Fix {
    /// Позиция игрока в координатах точек.
    pub player: [f64; 2],
    pub floor: u32,
    pub score: f64,
    /// Лучшая корреляция в другом месте (для диагностики уникальности).
    pub second: f64,
    /// Масштаб, при котором найдено совпадение (в единицах `ratio_1440`).
    pub ratio_1440: f64,
    /// Точка, в окне которой нашлось совпадение.
    pub matched_point: u64,
    /// Понадобился ли глобальный проход.
    pub global: bool,
    /// Сколько пар «кандидат × масштаб» проверено.
    pub scanned: usize,
    /// Неотмеченные точки в пределах радиуса своих категорий, ближайшая первой.
    pub nearby: Vec<Nearby>,
}

pub struct Searcher {
    pub candidates: Vec<Candidate>,
    raster: Raster,
    frame: Frame,
    tiles: TileStore,
    layers: LayerStore,
    pub params: SearchParams,
}

/// Миникарта одного нажатия, подготовленная к поиску (`Searcher::prepare`).
pub struct Prepared<'a> {
    minimap: &'a Mat,
    frame_h: i32,
    tpls: Vec<Template>,
}

/// Шаблон миникарты при одном масштабе.
struct Template {
    full: Mat,
    /// Маска полного шаблона: значки и стрелка игрока исключены.
    mask: Mat,
    half: Gray,
    /// Сторона шаблона в единицах карты (= в пикселях zoom 0).
    ts: i32,
    ratio_1440: f64,
}

#[derive(Debug, Clone, Copy)]
struct Hit {
    score: f64,
    idx: usize,
    /// Индекс шаблона (масштаба) в переданном наборе.
    tpl: usize,
    ratio_1440: f64,
    player: [f64; 2],
}

/// Порядок перебора масштабов: сначала масштаб последнего удачного поиска,
/// затем стандартный порядок (уровни приближения миникарты дискретны, поэтому
/// «соседние» масштабы не вероятнее остальных).
pub fn scale_order(base: f64, preferred: Option<f64>) -> Vec<f64> {
    let defaults = SCALE_STEPS.iter().map(|m| base * m);
    match preferred.filter(|p| *p > 0.0) {
        Some(p) => std::iter::once(p).chain(defaults.filter(|x| (x / p - 1.0).abs() > 0.08)).collect(),
        None => defaults.collect(),
    }
}

/// Лучшее и лучшее «в другом месте» среди уточнённых совпадений.
fn best_and_second(hits: &[Hit], distinct_dist: f64) -> Option<(Hit, f64)> {
    let best = *hits.iter().max_by(|a, b| a.score.total_cmp(&b.score))?;
    let second = hits
        .iter()
        .filter(|h| distance(h.player, best.player) > distinct_dist)
        .map(|h| h.score)
        .fold(f64::NEG_INFINITY, f64::max);
    Some((best, second))
}

impl Searcher {
    pub fn new(candidates: Vec<Candidate>, raster: Raster, frame: Frame, tiles: TileStore, layers: LayerStore, params: SearchParams) -> Self {
        Self { candidates, raster, frame, tiles, layers, params }
    }

    /// Сторона окна поиска (map px) для кандидата при стороне шаблона `ts`.
    pub fn window(&self, c: &Candidate, ts: i32) -> i32 {
        ts + 2 * (c.reach + self.params.margin).ceil() as i32
    }

    /// `minimap` — вырез миникарты (цветной или серый), `frame_h` — высота кадра игры,
    /// `prior`/`prior_ratio` — прошлая позиция и масштаб, `skip` — уже отмеченные точки.
    pub fn search(&self, minimap: &Mat, frame_h: i32, prior: Option<[f64; 2]>, prior_ratio: Option<f64>, skip: &HashSet<u64>) -> Result<Option<Fix>> {
        let prep = self.prepare(minimap, frame_h, prior_ratio)?;
        if let Some(p) = prior {
            if let Some(fix) = self.search_near(&prep, &[p], skip)? {
                return Ok(Some(fix));
            }
        }
        self.search_global(&prep, skip)
    }

    /// Шаблоны миникарты при всех масштабах: готовятся один раз на нажатие и
    /// переиспользуются шагами поиска (`search_near`, `search_global`).
    pub fn prepare<'a>(&self, minimap: &'a Mat, frame_h: i32, prior_ratio: Option<f64>) -> Result<Prepared<'a>> {
        let scales = scale_order(self.params.ratio_1440, prior_ratio);
        let tpls = scales.iter().map(|&r| self.template(minimap, frame_h, r)).collect::<Result<Vec<_>>>()?;
        Ok(Prepared { minimap, frame_h, tpls })
    }

    /// Локальный поиск: только кандидаты в пределах `local_radius` от любой из
    /// `centers`, все масштабы сразу, строгие пороги.
    pub fn search_near(&self, prep: &Prepared, centers: &[[f64; 2]], skip: &HashSet<u64>) -> Result<Option<Fix>> {
        let local: Vec<usize> = (0..self.candidates.len())
            .filter(|&i| centers.iter().any(|&c| distance(self.candidates[i].pos, c) <= self.params.local_radius))
            .collect();
        if local.is_empty() {
            return Ok(None);
        }
        self.run((prep.minimap, prep.frame_h), &prep.tpls, &local, skip, false)
    }

    /// Глобальный поиск по всем кандидатам, масштабы по очереди.
    pub fn search_global(&self, prep: &Prepared, skip: &HashSet<u64>) -> Result<Option<Fix>> {
        let all: Vec<usize> = (0..self.candidates.len()).collect();
        for t in &prep.tpls {
            if let Some(fix) = self.run((prep.minimap, prep.frame_h), std::slice::from_ref(t), &all, skip, true)? {
                return Ok(Some(fix));
            }
        }
        Ok(None)
    }

    fn template(&self, minimap: &Mat, frame_h: i32, ratio_1440: f64) -> Result<Template> {
        let gray = to_gray(minimap)?;
        let bgr = match minimap.channels() {
            4 => {
                let mut c = Mat::default();
                imgproc::cvt_color_def(minimap, &mut c, imgproc::COLOR_BGRA2BGR)?;
                c
            }
            1 => {
                let mut c = Mat::default();
                imgproc::cvt_color_def(minimap, &mut c, imgproc::COLOR_GRAY2BGR)?;
                c
            }
            _ => minimap.try_clone()?,
        };
        let ratio_px = ratio_1440 * 1440.0 / frame_h as f64;
        // Вписанный в круг квадрат (без рамки и значков по краю), но не больше
        // TEMPLATE_MAX_UNITS единиц карты.
        let max_side = (gray.cols().min(gray.rows()) as f64 * 0.6) as i32;
        let side = max_side.min((TEMPLATE_MAX_UNITS / ratio_px) as i32).max(16);
        let sq = Rect::new((gray.cols() - side) / 2, (gray.rows() - side) / 2, side, side);
        let square = Mat::roi(&gray, sq)?;
        let ts = ((side as f64) * ratio_px).round().max(16.0) as i32;
        let mut full = Mat::default();
        imgproc::resize(&square, &mut full, Size::new(ts, ts), 0.0, 0.0, imgproc::INTER_AREA)?;
        let full = gradient(&full)?;
        let icons = icon_mask(&Mat::roi(&bgr, sq)?.try_clone()?)?;
        let mut mask = Mat::default();
        imgproc::resize(&icons, &mut mask, Size::new(ts, ts), 0.0, 0.0, imgproc::INTER_NEAREST)?;
        let mut half = Mat::default();
        imgproc::resize(&square, &mut half, Size::new(ts / 2, ts / 2), 0.0, 0.0, imgproc::INTER_AREA)?;
        Ok(Template { full, mask, half: Gray::from_mat(&half)?, ts, ratio_1440 })
    }

    fn run(&self, ctx: (&Mat, i32), tpls: &[Template], idxs: &[usize], skip: &HashSet<u64>, global: bool) -> Result<Option<Fix>> {
        let mut hits = Vec::new();
        for (ti, t) in tpls.iter().enumerate() {
            hits.extend(self.half_pass(t, ti, idxs)?);
        }
        hits.sort_by(|a, b| b.score.total_cmp(&a.score));

        let mut refined = Vec::new();
        let mut floors_full: HashMap<u32, Gray> = HashMap::new();
        for h in hits.iter().take(self.params.refine_top) {
            if let Some(r) = self.refine(&tpls[h.tpl], h.tpl, h.idx, &mut floors_full)? {
                refined.push(r);
            }
        }

        // Уточнение масштаба у нескольких лучших разных мест.
        refined.sort_by(|a, b| b.score.total_cmp(&a.score));
        let mut leaders: Vec<Hit> = Vec::new();
        for h in &refined {
            if leaders.len() < FINE_TOP && leaders.iter().all(|l| distance(l.player, h.player) > self.params.distinct_dist) {
                leaders.push(*h);
            }
        }
        for l in leaders {
            for m in FINE_STEPS {
                let t = self.template(ctx.0, ctx.1, l.ratio_1440 * m)?;
                if let Some(r) = self.refine(&t, l.tpl, l.idx, &mut floors_full)? {
                    refined.push(r);
                }
            }
        }
        if std::env::var_os("GT_SEARCH_DEBUG").is_some() {
            let mut top = refined.clone();
            top.sort_by(|a, b| b.score.total_cmp(&a.score));
            let half_best: Vec<String> = hits.iter().take(5).map(|h| format!("{:.2}@{}", h.score, self.candidates[h.idx].point_id)).collect();
            eprintln!("  [поиск] масштабов {}, кандидатов {}, грубо: {}", tpls.len(), idxs.len(), half_best.join(" "));
            for h in top.iter().take(6) {
                let c = &self.candidates[h.idx];
                eprintln!("    {:.3} r={:.3} точка {} ({:.0},{:.0}) игрок ({:.0},{:.0})", h.score, h.ratio_1440, c.point_id, c.pos[0], c.pos[1], h.player[0], h.player[1]);
            }
        }
        let Some((best, second)) = best_and_second(&refined, self.params.distinct_dist) else { return Ok(None) };
        let (accept, margin) = if global {
            (self.params.accept, self.params.unique_margin)
        } else {
            (self.params.accept_local.max(self.params.accept), self.params.unique_margin_local.max(self.params.unique_margin))
        };
        if best.score < accept || best.score - second < margin {
            return Ok(None);
        }

        let floor = self.candidates[best.idx].floor;
        let mut seen = HashSet::new();
        let mut nearby: Vec<Nearby> = self
            .candidates
            .iter()
            .filter(|c| c.floor == floor && !skip.contains(&c.point_id))
            .filter_map(|c| {
                let d = distance(c.pos, best.player);
                (d <= c.reach && seen.insert(c.point_id)).then_some(Nearby { point_id: c.point_id, label_id: c.label_id, dist: d })
            })
            .collect();
        nearby.sort_by(|a, b| a.dist.total_cmp(&b.dist));

        Ok(Some(Fix {
            player: best.player,
            floor,
            score: best.score,
            second: if second.is_finite() { second } else { 0.0 },
            ratio_1440: best.ratio_1440,
            matched_point: self.candidates[best.idx].point_id,
            global,
            scanned: idxs.len() * tpls.len(),
            nearby,
        }))
    }

    /// Грубый проход в половинном разрешении по всем `idxs` в несколько потоков.
    fn half_pass(&self, tpl: &Template, ti: usize, idxs: &[usize]) -> Result<Vec<Hit>> {
        let threads = self.params.threads.clamp(1, idxs.len().max(1));
        let chunk = idxs.len().div_ceil(threads).max(1);
        let results: Vec<Result<Vec<Hit>>> = std::thread::scope(|s| {
            let handles: Vec<_> = idxs
                .chunks(chunk)
                .map(|part| {
                    s.spawn(move || -> Result<Vec<Hit>> {
                        // Mat не Sync, поэтому шаблон собирается в каждом потоке.
                        // Крупный шаблон (отдалённая миникарта) грубо сравниваем ещё
                        // вдвое мельче: деталей для отбора хватает, а работы вчетверо меньше.
                        let shrink = if tpl.half.w > COARSE_MAX_SIDE { 2 } else { 1 };
                        let t = gradient(&shrink_by(&tpl.half.to_mat()?, shrink)?)?;
                        let th = t.cols();
                        let px = 2.0 * shrink as f64; // единиц карты на пиксель грубого прохода
                        let mut out = Vec::with_capacity(part.len());
                        for &i in part {
                            let c = &self.candidates[i];
                            let wh = (self.window(c, tpl.ts) + 1) / 2;
                            let (win, origin_pos) = self.half_window(c, wh);
                            let Some(win) = win else { continue };
                            let win = shrink_by(&win.to_mat()?, shrink)?;
                            if win.cols() <= th {
                                continue;
                            }
                            let Some((score, loc)) = match_best(&gradient(&win)?, &t, None)? else { continue };
                            let player = [
                                origin_pos[0] + (loc.x as f64 + th as f64 / 2.0) * px,
                                origin_pos[1] + (loc.y as f64 + th as f64 / 2.0) * px,
                            ];
                            out.push(Hit { score, idx: i, tpl: ti, ratio_1440: tpl.ratio_1440, player });
                        }
                        Ok(out)
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().expect("поток поиска упал")).collect()
        });
        let mut hits = Vec::new();
        for r in results {
            hits.extend(r?);
        }
        Ok(hits)
    }

    /// Окно половинного разрешения вокруг кандидата и координаты (pos) его левого верхнего угла.
    fn half_window(&self, c: &Candidate, wh: i32) -> (Option<Gray>, [f64; 2]) {
        if c.floor == SURFACE {
            let px = self.frame.pos_to_map_px(c.pos);
            let x0 = (px[0] / 2.0).round() as i32 - wh / 2;
            let y0 = (px[1] / 2.0).round() as i32 - wh / 2;
            let origin = self.frame.map_px_to_pos([x0 as f64 * 2.0, y0 as f64 * 2.0]);
            (Some(self.raster.surface_half(x0, y0, wh, wh)), origin)
        } else {
            let Some(f) = self.raster.floor(c.floor) else { return (None, [0.0, 0.0]) };
            let x0 = ((c.pos[0] - f.l[0]) / 2.0).round() as i32 - wh / 2;
            let y0 = ((c.pos[1] - f.l[1]) / 2.0).round() as i32 - wh / 2;
            let origin = [f.l[0] + x0 as f64 * 2.0, f.l[1] + y0 as f64 * 2.0];
            (self.raster.floor_half(c.floor, x0, y0, wh, wh).map(|(_, g)| g), origin)
        }
    }

    /// Уточнение кандидата в полном разрешении (тайлы zoom 0 или картинка этажа с диска).
    fn refine(&self, tpl: &Template, ti: usize, idx: usize, floors_full: &mut HashMap<u32, Gray>) -> Result<Option<Hit>> {
        let c = &self.candidates[idx];
        let w = self.window(c, tpl.ts);
        let (win, origin) = if c.floor == SURFACE {
            let px = self.frame.pos_to_map_px(c.pos);
            let (x0, y0) = (px[0].round() as i32 - w / 2, px[1].round() as i32 - w / 2);
            (self.tiles.crop(x0, y0, w, w)?, self.frame.map_px_to_pos([x0 as f64, y0 as f64]))
        } else {
            let Some(f) = self.layers.floor(c.floor) else { return Ok(None) };
            let g = match floors_full.entry(c.floor) {
                std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                std::collections::hash_map::Entry::Vacant(e) => {
                    let img = self.layers.load(f)?.context("картинка этажа не скачана")?;
                    e.insert(Gray::from_mat(&to_gray(&img)?)?)
                }
            };
            let (x0, y0) = ((c.pos[0] - f.overlay.l_x).round() as i32 - w / 2, (c.pos[1] - f.overlay.l_y).round() as i32 - w / 2);
            (g.crop(x0, y0, w, w).to_mat()?, [f.overlay.l_x + x0 as f64, f.overlay.l_y + y0 as f64])
        };
        let Some((score, loc)) = match_best(&gradient(&win)?, &tpl.full, Some(&tpl.mask))? else { return Ok(None) };
        let ts = tpl.ts as f64;
        Ok(Some(Hit {
            score,
            idx,
            tpl: ti,
            ratio_1440: tpl.ratio_1440,
            player: [origin[0] + loc.x as f64 + ts / 2.0, origin[1] + loc.y as f64 + ts / 2.0],
        }))
    }
}

/// Сторона шаблона грубого прохода, выше которой он идёт на четверти разрешения.
const COARSE_MAX_SIDE: i32 = 70;

/// Уменьшение в `k` раз (1 — без изменений).
fn shrink_by(m: &Mat, k: i32) -> Result<Mat> {
    if k <= 1 {
        return Ok(m.try_clone()?);
    }
    let mut out = Mat::default();
    imgproc::resize(m, &mut out, Size::new((m.cols() / k).max(1), (m.rows() / k).max(1)), 0.0, 0.0, imgproc::INTER_AREA)?;
    Ok(out)
}

/// Величина градиента (Собель, CV_32F): контуры вместо яркости.
pub fn gradient(src: &Mat) -> Result<Mat> {
    let mut f = Mat::default();
    src.convert_to(&mut f, opencv::core::CV_32F, 1.0, 0.0)?;
    let (mut gx, mut gy, mut mag) = (Mat::default(), Mat::default(), Mat::default());
    imgproc::sobel_def(&f, &mut gx, opencv::core::CV_32F, 1, 0)?;
    imgproc::sobel_def(&f, &mut gy, opencv::core::CV_32F, 0, 1)?;
    opencv::core::magnitude(&gx, &gy, &mut mag)?;
    Ok(mag)
}

/// Высокочастотный фильтр: картинка минус её размытая копия (CV_32F).
/// Убирает плавные перепады яркости — виньетку и туман миникарты, — оставляя
/// контуры дорог, построек и берегов. `sigma` — в пикселях картинки.
pub fn highpass(src: &Mat, sigma: f64) -> Result<Mat> {
    let mut f = Mat::default();
    src.convert_to(&mut f, opencv::core::CV_32F, 1.0, 0.0)?;
    let mut blur = Mat::default();
    imgproc::gaussian_blur_def(&f, &mut blur, Size::new(0, 0), sigma)?;
    let mut out = Mat::default();
    opencv::core::subtract_def(&f, &blur, &mut out)?;
    Ok(out)
}

/// Максимум нормированной корреляции. `None` — окно без текстуры (пустота за
/// краем карты даёт вырожденную корреляцию).
/// С маской значки шаблона не участвуют в сравнении.
fn match_best(win: &Mat, tpl: &Mat, mask: Option<&Mat>) -> Result<Option<(f64, Point)>> {
    if win.cols() < tpl.cols() || win.rows() < tpl.rows() {
        return Ok(None);
    }
    let mut mean = Mat::default();
    let mut std = Mat::default();
    opencv::core::mean_std_dev(win, &mut mean, &mut std, &opencv::core::no_array())?;
    // Окно без контуров (пустота за краем карты, сплошное море) — не кандидат.
    if *std.at::<f64>(0)? < 1.0 {
        return Ok(None);
    }
    let mut res = Mat::default();
    match mask {
        Some(m) => {
            imgproc::match_template(win, tpl, &mut res, imgproc::TM_CCOEFF_NORMED, m)?;
            // Маскированная корреляция даёт inf/NaN на однородных участках окна:
            // такие позиции не совпадения, а вырожденный случай — обнуляем.
            opencv::core::patch_na_ns(&mut res, 0.0)?;
            let mut clean = Mat::default();
            imgproc::threshold(&res, &mut clean, 1.0001, 0.0, imgproc::THRESH_TOZERO_INV)?;
            res = clean;
        }
        None => imgproc::match_template_def(win, tpl, &mut res, imgproc::TM_CCOEFF_NORMED)?,
    }
    let mut max_v = 0.0;
    let mut max_l = Point::default();
    opencv::core::min_max_loc(&res, None, Some(&mut max_v), None, Some(&mut max_l), &opencv::core::no_array())?;
    Ok((max_v.is_finite() && max_v <= 1.0001).then_some((max_v, max_l)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scale_order_default_and_preferred() {
        let d = scale_order(0.4, None);
        assert_eq!(d.len(), SCALE_STEPS.len());
        assert!((d[0] - 0.4).abs() < 1e-9);
        // Удачный масштаб из прошлого поиска идёт первым, близкий к нему из сетки
        // выбрасывается, остальные — в стандартном порядке.
        let p = scale_order(0.4, Some(0.41));
        assert!((p[0] - 0.41).abs() < 1e-9);
        assert!((p[1] - 0.4 * 3.04).abs() < 1e-9, "второй — другой уровень приближения");
        assert_eq!(p.len(), SCALE_STEPS.len());
    }

    fn hit(score: f64, x: f64) -> Hit {
        Hit { score, idx: 0, tpl: 0, ratio_1440: 0.4, player: [x, 0.0] }
    }

    #[test]
    fn uniqueness_ignores_same_place() {
        // Два кандидата рядом нашли одно и то же место — это не конкурент.
        let (best, second) = best_and_second(&[hit(0.8, 0.0), hit(0.79, 5.0), hit(0.5, 500.0)], 30.0).unwrap();
        assert_eq!(best.score, 0.8);
        assert_eq!(second, 0.5);
        // Почти такое же совпадение в другом месте — неоднозначно.
        let (_, second) = best_and_second(&[hit(0.66, 0.0), hit(0.64, 900.0)], 30.0).unwrap();
        assert!(0.66 - second < 0.05);
    }
}
