//! Поиск игрока среди окрестностей точек-кандидатов.
//!
//! Центральный квадрат миникарты при откалиброванном масштабе сравнивается
//! (`matchTemplate`, нормированная корреляция) с окном вокруг каждой
//! неотмеченной точки. Сначала проверяются точки рядом с прошлой позицией,
//! затем, если там нет совпадения, — все кандидаты в половинном разрешении
//! в несколько потоков; несколько лучших уточняются в полном разрешении.

use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result};
use opencv::core::{Mat, Point, Rect, Size};
use opencv::imgproc;
use opencv::prelude::*;

use super::candidates::Candidate;
use super::coords::{distance, Frame};
use super::layers::{LayerStore, SURFACE};
use super::minimap::to_gray;
use super::raster::{Gray, Raster};
use super::tiles::TileStore;

#[derive(Debug, Clone, Copy)]
pub struct SearchParams {
    /// Единиц карты на пиксель миникарты при высоте кадра 1440 (калибровка).
    pub ratio_1440: f64,
    /// Минимальная корреляция в полном разрешении, чтобы принять позицию.
    pub accept: f64,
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
        Self { ratio_1440: 0.415, accept: 0.6, refine_top: 8, local_radius: 600.0, margin: 8.0, threads: (cores / 2).max(1) }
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
    /// Понадобился ли глобальный проход.
    pub global: bool,
    /// Сколько кандидатов проверено.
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

/// Шаблон миникарты в полном и половинном разрешении карты.
struct Template {
    full: Mat,
    half: Gray,
    ts: i32,
}

#[derive(Debug, Clone, Copy)]
struct Hit {
    score: f64,
    idx: usize,
    player: [f64; 2],
}

impl Searcher {
    pub fn new(candidates: Vec<Candidate>, raster: Raster, frame: Frame, tiles: TileStore, layers: LayerStore, params: SearchParams) -> Self {
        Self { candidates, raster, frame, tiles, layers, params }
    }

    /// Сторона окна поиска (map px) для кандидата при стороне шаблона `ts`.
    pub fn window(&self, c: &Candidate, ts: i32) -> i32 {
        ts + 2 * (c.reach + self.params.margin).ceil() as i32
    }

    /// `minimap` — вырез миникарты (цветной или серый), `frame_h` — высота кадра игры.
    pub fn search(&self, minimap: &Mat, frame_h: i32, prior: Option<[f64; 2]>, skip: &HashSet<u64>) -> Result<Option<Fix>> {
        let tpl = self.template(minimap, frame_h)?;
        let open: Vec<usize> = (0..self.candidates.len()).filter(|&i| !skip.contains(&self.candidates[i].point_id)).collect();

        if let Some(p) = prior {
            let local: Vec<usize> = open
                .iter()
                .copied()
                .filter(|&i| distance(self.candidates[i].pos, p) <= self.params.local_radius)
                .collect();
            if !local.is_empty() {
                if let Some(fix) = self.run(&tpl, &local, skip, false)? {
                    return Ok(Some(fix));
                }
            }
        }
        self.run(&tpl, &open, skip, true)
    }

    fn template(&self, minimap: &Mat, frame_h: i32) -> Result<Template> {
        let gray = to_gray(minimap)?;
        // Вписанный в круг квадрат: без рамки и значков по краю.
        let side = (gray.cols().min(gray.rows()) as f64 * 0.6) as i32;
        let square = Mat::roi(&gray, Rect::new((gray.cols() - side) / 2, (gray.rows() - side) / 2, side, side))?;
        let ratio = self.params.ratio_1440 * 1440.0 / frame_h as f64;
        let ts = ((side as f64) * ratio).round().max(16.0) as i32;
        let mut full = Mat::default();
        imgproc::resize(&square, &mut full, Size::new(ts, ts), 0.0, 0.0, imgproc::INTER_AREA)?;
        let mut half = Mat::default();
        imgproc::resize(&square, &mut half, Size::new(ts / 2, ts / 2), 0.0, 0.0, imgproc::INTER_AREA)?;
        Ok(Template { full, half: Gray::from_mat(&half)?, ts })
    }

    fn run(&self, tpl: &Template, idxs: &[usize], skip: &HashSet<u64>, global: bool) -> Result<Option<Fix>> {
        let mut hits = self.half_pass(tpl, idxs)?;
        hits.sort_by(|a, b| b.score.total_cmp(&a.score));

        let mut best: Option<Hit> = None;
        let mut floors_full: HashMap<u32, Gray> = HashMap::new();
        for h in hits.iter().take(self.params.refine_top) {
            let Some(r) = self.refine(tpl, h.idx, &mut floors_full)? else { continue };
            if best.is_none_or(|b| r.score > b.score) {
                best = Some(r);
            }
        }
        let Some(b) = best.filter(|b| b.score >= self.params.accept) else { return Ok(None) };

        let floor = self.candidates[b.idx].floor;
        let mut nearby: Vec<Nearby> = self
            .candidates
            .iter()
            .filter(|c| c.floor == floor && !skip.contains(&c.point_id))
            .filter_map(|c| {
                let d = distance(c.pos, b.player);
                (d <= c.reach).then_some(Nearby { point_id: c.point_id, label_id: c.label_id, dist: d })
            })
            .collect();
        nearby.sort_by(|a, b| a.dist.total_cmp(&b.dist));

        Ok(Some(Fix { player: b.player, floor, score: b.score, global, scanned: idxs.len(), nearby }))
    }

    /// Грубый проход в половинном разрешении по всем `idxs` в несколько потоков.
    fn half_pass(&self, tpl: &Template, idxs: &[usize]) -> Result<Vec<Hit>> {
        let threads = self.params.threads.clamp(1, idxs.len().max(1));
        let chunk = idxs.len().div_ceil(threads).max(1);
        let results: Vec<Result<Vec<Hit>>> = std::thread::scope(|s| {
            let handles: Vec<_> = idxs
                .chunks(chunk)
                .map(|part| {
                    s.spawn(move || -> Result<Vec<Hit>> {
                        // Mat не Sync, поэтому шаблон собирается в каждом потоке.
                        let t = tpl.half.to_mat()?;
                        let th = tpl.half.w;
                        let mut out = Vec::with_capacity(part.len());
                        for &i in part {
                            let c = &self.candidates[i];
                            let wh = (self.window(c, tpl.ts) + 1) / 2;
                            if wh <= th {
                                continue;
                            }
                            let (win, origin_pos) = self.half_window(c, wh);
                            let Some(win) = win else { continue };
                            let Some((score, loc)) = match_best(&win.to_mat()?, &t)? else { continue };
                            let player = [
                                origin_pos[0] + (loc.x as f64 + th as f64 / 2.0) * 2.0,
                                origin_pos[1] + (loc.y as f64 + th as f64 / 2.0) * 2.0,
                            ];
                            out.push(Hit { score, idx: i, player });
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
    fn refine(&self, tpl: &Template, idx: usize, floors_full: &mut HashMap<u32, Gray>) -> Result<Option<Hit>> {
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
        let Some((score, loc)) = match_best(&win, &tpl.full)? else { return Ok(None) };
        let ts = tpl.ts as f64;
        Ok(Some(Hit { score, idx, player: [origin[0] + loc.x as f64 + ts / 2.0, origin[1] + loc.y as f64 + ts / 2.0] }))
    }
}

/// Максимум нормированной корреляции. `None` — окно без текстуры (пустота за
/// краем карты даёт вырожденную корреляцию).
fn match_best(win: &Mat, tpl: &Mat) -> Result<Option<(f64, Point)>> {
    if win.cols() < tpl.cols() || win.rows() < tpl.rows() {
        return Ok(None);
    }
    let mut mean = Mat::default();
    let mut std = Mat::default();
    opencv::core::mean_std_dev(win, &mut mean, &mut std, &opencv::core::no_array())?;
    if *std.at::<f64>(0)? < 2.0 {
        return Ok(None);
    }
    let mut res = Mat::default();
    imgproc::match_template_def(win, tpl, &mut res, imgproc::TM_CCOEFF_NORMED)?;
    let mut max_v = 0.0;
    let mut max_l = Point::default();
    opencv::core::min_max_loc(&res, None, Some(&mut max_v), None, Some(&mut max_l), &opencv::core::no_array())?;
    Ok((max_v.is_finite() && max_v <= 1.0001).then_some((max_v, max_l)))
}
