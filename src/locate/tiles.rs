//! Локальный кеш тайлов карты HoYoLAB и сборка мозаики из них.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use anyhow::{Context, Result};
use opencv::core::{Mat, Rect, Scalar, Vector, CV_8UC1};
use opencv::imgcodecs;
use opencv::prelude::*;

use crate::hoyolab::api::TILE_SIZE;
use crate::hoyolab::{Client, MapGeometry};

/// Тайлы одного уровня зума одной версии карты на диске:
/// `<root>/<map_id>/<map_version>/z<zoom>/<x>_<y>.png`, пустые тайлы
/// помечаются файлом `<x>_<y>.none`, чтобы не запрашивать их повторно.
pub struct TileStore {
    pub geom: MapGeometry,
    pub zoom: i32,
    pub cols: u32,
    pub rows: u32,
    dir: PathBuf,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct FetchStats {
    pub downloaded: usize,
    pub cached: usize,
    pub empty: usize,
}

impl TileStore {
    pub fn new(root: &Path, geom: MapGeometry, zoom: i32) -> Self {
        let k = super::coords::zoom_factor(zoom);
        let cols = ((geom.total_size[0] as f64 * k) / TILE_SIZE as f64).ceil() as u32;
        let rows = ((geom.total_size[1] as f64 * k) / TILE_SIZE as f64).ceil() as u32;
        let dir = root
            .join(geom.map_id.to_string())
            .join(&geom.map_version)
            .join(format!("z{zoom}"));
        Self { geom, zoom, cols, rows, dir }
    }

    /// Размер мозаики уровня в пикселях.
    pub fn size_px(&self) -> (i32, i32) {
        ((self.cols * TILE_SIZE) as i32, (self.rows * TILE_SIZE) as i32)
    }

    fn png_path(&self, x: u32, y: u32) -> PathBuf {
        self.dir.join(format!("{x}_{y}.png"))
    }

    fn none_path(&self, x: u32, y: u32) -> PathBuf {
        self.dir.join(format!("{x}_{y}.none"))
    }

    /// Докачивает все недостающие тайлы уровня в `threads` потоков.
    pub fn fetch_all(&self, client: &Client, threads: usize, progress: impl Fn(usize, usize) + Sync) -> Result<FetchStats> {
        let all: Vec<(u32, u32)> = (0..self.rows).flat_map(|y| (0..self.cols).map(move |x| (x, y))).collect();
        self.fetch(client, &all, threads, progress)
    }

    /// Докачивает перечисленные тайлы (координаты вне карты пропускаются).
    pub fn fetch(&self, client: &Client, wanted: &[(u32, u32)], threads: usize, progress: impl Fn(usize, usize) + Sync) -> Result<FetchStats> {
        fs::create_dir_all(&self.dir).with_context(|| format!("создание {}", self.dir.display()))?;
        let wanted: Vec<(u32, u32)> = wanted.iter().copied().filter(|&(x, y)| x < self.cols && y < self.rows).collect();
        let total = wanted.len();
        let next = AtomicUsize::new(0);
        let done = AtomicUsize::new(0);
        let stats = Mutex::new(FetchStats::default());
        let first_err: Mutex<Option<anyhow::Error>> = Mutex::new(None);

        std::thread::scope(|s| {
            for _ in 0..threads.max(1) {
                s.spawn(|| loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    if i >= total || first_err.lock().unwrap().is_some() {
                        break;
                    }
                    let (x, y) = wanted[i];
                    match self.fetch_one(client, x, y) {
                        Ok(kind) => {
                            let mut st = stats.lock().unwrap();
                            match kind {
                                Fetched::Downloaded => st.downloaded += 1,
                                Fetched::Cached => st.cached += 1,
                                Fetched::Empty => st.empty += 1,
                            }
                        }
                        Err(e) => {
                            first_err.lock().unwrap().get_or_insert(e);
                        }
                    }
                    progress(done.fetch_add(1, Ordering::Relaxed) + 1, total);
                });
            }
        });

        if let Some(e) = first_err.into_inner().unwrap() {
            return Err(e);
        }
        Ok(stats.into_inner().unwrap())
    }

    fn fetch_one(&self, client: &Client, x: u32, y: u32) -> Result<Fetched> {
        let png = self.png_path(x, y);
        if png.exists() || self.none_path(x, y).exists() {
            return Ok(Fetched::Cached);
        }
        match client.tile_png(&self.geom, x, y, self.zoom)? {
            Some(bytes) => {
                // Пишем через временный файл: прерванная загрузка не оставит битый PNG.
                let tmp = png.with_extension("part");
                fs::write(&tmp, &bytes)?;
                fs::rename(&tmp, &png)?;
                Ok(Fetched::Downloaded)
            }
            None => {
                fs::write(self.none_path(x, y), b"")?;
                Ok(Fetched::Empty)
            }
        }
    }

    /// Тайл известен как пустой (за краем карты), качать его не нужно.
    pub fn is_known_empty(&self, x: u32, y: u32) -> bool {
        x >= self.cols || y >= self.rows || self.none_path(x, y).exists()
    }

    /// Тайл в оттенках серого; `None` — тайла нет или он не скачан.
    pub fn load_gray(&self, x: u32, y: u32) -> Result<Option<Mat>> {
        let path = self.png_path(x, y);
        if !path.exists() {
            return Ok(None);
        }
        let bytes = fs::read(&path)?;
        let img = imgcodecs::imdecode(&Vector::<u8>::from_slice(&bytes), imgcodecs::IMREAD_GRAYSCALE)?;
        if img.empty() {
            return Ok(None);
        }
        Ok(Some(img))
    }

    /// Цветной тайл (BGR); `None` — тайла нет или он не скачан.
    pub fn load_color(&self, x: u32, y: u32) -> Result<Option<Mat>> {
        let path = self.png_path(x, y);
        if !path.exists() {
            return Ok(None);
        }
        let bytes = fs::read(&path)?;
        let img = imgcodecs::imdecode(&Vector::<u8>::from_slice(&bytes), imgcodecs::IMREAD_COLOR)?;
        Ok((!img.empty()).then_some(img))
    }

    /// Вырезает прямоугольник мозаики (в zoom px). Отсутствующие тайлы и
    /// области за пределами карты заполняются нулями.
    pub fn crop(&self, x0: i32, y0: i32, w: i32, h: i32) -> Result<Mat> {
        self.crop_with(x0, y0, w, h, false)
    }

    /// То же в цвете (BGR).
    pub fn crop_color(&self, x0: i32, y0: i32, w: i32, h: i32) -> Result<Mat> {
        self.crop_with(x0, y0, w, h, true)
    }

    fn crop_with(&self, x0: i32, y0: i32, w: i32, h: i32, color: bool) -> Result<Mat> {
        let ts = TILE_SIZE as i32;
        let typ = if color { opencv::core::CV_8UC3 } else { CV_8UC1 };
        let mut out = Mat::new_rows_cols_with_default(h, w, typ, Scalar::all(0.0))?;
        let tx0 = x0.div_euclid(ts).max(0);
        let ty0 = y0.div_euclid(ts).max(0);
        let tx1 = (x0 + w - 1).div_euclid(ts).min(self.cols as i32 - 1);
        let ty1 = (y0 + h - 1).div_euclid(ts).min(self.rows as i32 - 1);
        for ty in ty0..=ty1 {
            for tx in tx0..=tx1 {
                let tile = if color { self.load_color(tx as u32, ty as u32)? } else { self.load_gray(tx as u32, ty as u32)? };
                let Some(tile) = tile else { continue };
                // Пересечение тайла с запрошенной областью в координатах мозаики.
                let ix0 = (tx * ts).max(x0);
                let iy0 = (ty * ts).max(y0);
                let ix1 = ((tx + 1) * ts).min(x0 + w);
                let iy1 = ((ty + 1) * ts).min(y0 + h);
                if ix1 <= ix0 || iy1 <= iy0 {
                    continue;
                }
                let src_rect = Rect::new(ix0 - tx * ts, iy0 - ty * ts, ix1 - ix0, iy1 - iy0);
                let src_rect = clamp_rect(src_rect, tile.cols(), tile.rows());
                if src_rect.width <= 0 || src_rect.height <= 0 {
                    continue;
                }
                let dst_rect = Rect::new(ix0 - x0, iy0 - y0, src_rect.width, src_rect.height);
                let src = Mat::roi(&tile, src_rect)?;
                let mut dst = Mat::roi_mut(&mut out, dst_rect)?;
                src.copy_to(&mut dst)?;
            }
        }
        Ok(out)
    }
}

fn clamp_rect(r: Rect, w: i32, h: i32) -> Rect {
    let x = r.x.clamp(0, w);
    let y = r.y.clamp(0, h);
    Rect::new(x, y, (r.x + r.width).min(w) - x, (r.y + r.height).min(h) - y)
}

enum Fetched {
    Downloaded,
    Cached,
    Empty,
}
