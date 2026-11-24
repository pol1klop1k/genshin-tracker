//! Растр для поиска: тайлы поверхности (zoom 0) и картинки этажей вокруг
//! кандидатов в половинном разрешении. Хранится в одном файле и целиком
//! держится в памяти, пока приложение активно; полное разрешение читается с
//! диска только для нескольких лучших кандидатов.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::Path;

use anyhow::{bail, ensure, Context, Result};
use opencv::core::{Mat, Scalar, Size, CV_8UC1};
use opencv::imgproc;
use opencv::prelude::*;

use super::candidates::Candidate;
use super::coords::Frame;
use super::layers::{LayerStore, SURFACE};
use super::minimap::to_gray;
use super::tiles::TileStore;
use crate::hoyolab::api::TILE_SIZE;

const MAGIC: &[u8; 6] = b"GTRAS\x01";
/// Сторона тайла в половинном разрешении.
pub const HALF_TILE: i32 = TILE_SIZE as i32 / 2;

/// Серое изображение в собственном буфере (без `Mat`, чтобы растр можно было
/// читать из нескольких потоков).
#[derive(Debug, Clone, PartialEq)]
pub struct Gray {
    pub w: i32,
    pub h: i32,
    pub data: Vec<u8>,
}

impl Gray {
    pub fn zeros(w: i32, h: i32) -> Self {
        Self { w, h, data: vec![0; (w.max(0) * h.max(0)) as usize] }
    }

    pub fn from_mat(m: &Mat) -> Result<Self> {
        ensure!(m.typ() == CV_8UC1, "ожидается серое изображение CV_8UC1");
        // try_clone() даёт непрерывный буфер даже для ROI.
        let m = m.try_clone()?;
        Ok(Self { w: m.cols(), h: m.rows(), data: m.data_bytes()?.to_vec() })
    }

    pub fn to_mat(&self) -> Result<Mat> {
        let mut m = Mat::new_rows_cols_with_default(self.h, self.w, CV_8UC1, Scalar::all(0.0))?;
        m.data_bytes_mut()?.copy_from_slice(&self.data);
        Ok(m)
    }

    /// Копирует пересечение `self` с прямоугольником `(x0, y0, w, h)` в `dst`,
    /// где `(ox, oy)` — положение левого верхнего угла `self` в координатах `dst`-области.
    fn blit_into(&self, dst: &mut Gray, x0: i32, y0: i32, ox: i32, oy: i32) {
        // Пересечение в координатах исходника.
        let sx0 = (x0 - ox).max(0);
        let sy0 = (y0 - oy).max(0);
        let sx1 = (x0 + dst.w - ox).min(self.w);
        let sy1 = (y0 + dst.h - oy).min(self.h);
        if sx1 <= sx0 || sy1 <= sy0 {
            return;
        }
        let len = (sx1 - sx0) as usize;
        for sy in sy0..sy1 {
            let src = (sy * self.w + sx0) as usize;
            let dy = sy + oy - y0;
            let dx = sx0 + ox - x0;
            let dst_off = (dy * dst.w + dx) as usize;
            dst.data[dst_off..dst_off + len].copy_from_slice(&self.data[src..src + len]);
        }
    }

    pub fn crop(&self, x0: i32, y0: i32, w: i32, h: i32) -> Gray {
        let mut out = Gray::zeros(w, h);
        self.blit_into(&mut out, x0, y0, 0, 0);
        out
    }
}

/// Картинка этажа в половинном разрешении: 1 px = 2 единицы координат.
#[derive(Debug, Clone)]
pub struct FloorHalf {
    pub l: [f64; 2],
    pub img: Gray,
}

pub struct Raster {
    surface: HashMap<(i32, i32), Gray>,
    floors: HashMap<u32, FloorHalf>,
}

/// Тайлы zoom 0, которые покрывают окна кандидатов поверхности.
pub fn needed_tiles(candidates: &[Candidate], frame: &Frame, window: impl Fn(&Candidate) -> f64) -> HashSet<(i32, i32)> {
    let ts = TILE_SIZE as f64;
    let mut out = HashSet::new();
    for c in candidates.iter().filter(|c| c.floor == SURFACE) {
        let half = window(c) / 2.0;
        let p = frame.pos_to_map_px(c.pos);
        let (tx0, tx1) = (((p[0] - half) / ts).floor() as i32, ((p[0] + half) / ts).floor() as i32);
        let (ty0, ty1) = (((p[1] - half) / ts).floor() as i32, ((p[1] + half) / ts).floor() as i32);
        for ty in ty0..=ty1 {
            for tx in tx0..=tx1 {
                out.insert((tx, ty));
            }
        }
    }
    out
}

impl Raster {
    pub fn build(tiles: &HashSet<(i32, i32)>, store: &TileStore, layers: &LayerStore, floor_ids: &HashSet<u32>) -> Result<Self> {
        ensure!(store.zoom == 0, "растр строится по тайлам zoom 0");
        let mut surface = HashMap::with_capacity(tiles.len());
        for &(tx, ty) in tiles {
            if tx < 0 || ty < 0 {
                continue;
            }
            if let Some(tile) = store.load_gray(tx as u32, ty as u32)? {
                surface.insert((tx, ty), Gray::from_mat(&half(&tile)?)?);
            }
        }
        let mut floors = HashMap::new();
        for f in layers.floors.iter().filter(|f| floor_ids.contains(&f.id)) {
            let Some(img) = layers.load(f)? else { continue };
            floors.insert(f.id, FloorHalf { l: [f.overlay.l_x, f.overlay.l_y], img: Gray::from_mat(&half(&to_gray(&img)?)?)? });
        }
        Ok(Self { surface, floors })
    }

    pub fn tile_count(&self) -> usize {
        self.surface.len()
    }

    pub fn floor_count(&self) -> usize {
        self.floors.len()
    }

    pub fn has_tile(&self, t: (i32, i32)) -> bool {
        self.surface.contains_key(&t)
    }

    pub fn bytes(&self) -> usize {
        self.surface.values().map(|g| g.data.len()).sum::<usize>() + self.floors.values().map(|f| f.img.data.len()).sum::<usize>()
    }

    /// Вырез поверхности в половинных пикселях (map px / 2).
    pub fn surface_half(&self, x0: i32, y0: i32, w: i32, h: i32) -> Gray {
        let mut out = Gray::zeros(w, h);
        let ts = HALF_TILE;
        for ty in y0.div_euclid(ts)..=(y0 + h - 1).div_euclid(ts) {
            for tx in x0.div_euclid(ts)..=(x0 + w - 1).div_euclid(ts) {
                if let Some(tile) = self.surface.get(&(tx, ty)) {
                    tile.blit_into(&mut out, x0, y0, tx * ts, ty * ts);
                }
            }
        }
        out
    }

    /// Вырез этажа в половинных пикселях; `(x0, y0)` — от левого верхнего угла картинки этажа.
    pub fn floor_half(&self, floor: u32, x0: i32, y0: i32, w: i32, h: i32) -> Option<(&FloorHalf, Gray)> {
        let f = self.floors.get(&floor)?;
        Some((f, f.img.crop(x0, y0, w, h)))
    }

    pub fn floor(&self, floor: u32) -> Option<&FloorHalf> {
        self.floors.get(&floor)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("part");
        {
            let mut w = BufWriter::new(File::create(&tmp)?);
            w.write_all(MAGIC)?;
            w.write_all(&(self.surface.len() as u32).to_le_bytes())?;
            for (&(tx, ty), g) in &self.surface {
                w.write_all(&tx.to_le_bytes())?;
                w.write_all(&ty.to_le_bytes())?;
                w.write_all(&g.data)?;
            }
            w.write_all(&(self.floors.len() as u32).to_le_bytes())?;
            for (&id, f) in &self.floors {
                w.write_all(&id.to_le_bytes())?;
                w.write_all(&f.l[0].to_le_bytes())?;
                w.write_all(&f.l[1].to_le_bytes())?;
                w.write_all(&f.img.w.to_le_bytes())?;
                w.write_all(&f.img.h.to_le_bytes())?;
                w.write_all(&f.img.data)?;
            }
            w.flush()?;
        }
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    pub fn load(path: &Path) -> Result<Self> {
        let mut r = BufReader::new(File::open(path).with_context(|| format!("открытие растра {}", path.display()))?);
        let mut magic = [0u8; 6];
        r.read_exact(&mut magic)?;
        if &magic != MAGIC {
            bail!("{} не является растром genshin-tracker", path.display());
        }
        let n = read_u32(&mut r)? as usize;
        let mut surface = HashMap::with_capacity(n);
        let tile_len = (HALF_TILE * HALF_TILE) as usize;
        for _ in 0..n {
            let tx = read_u32(&mut r)? as i32;
            let ty = read_u32(&mut r)? as i32;
            let mut data = vec![0u8; tile_len];
            r.read_exact(&mut data)?;
            surface.insert((tx, ty), Gray { w: HALF_TILE, h: HALF_TILE, data });
        }
        let n = read_u32(&mut r)? as usize;
        let mut floors = HashMap::with_capacity(n);
        for _ in 0..n {
            let id = read_u32(&mut r)?;
            let l = [read_f64(&mut r)?, read_f64(&mut r)?];
            let w = read_u32(&mut r)? as i32;
            let h = read_u32(&mut r)? as i32;
            ensure!(w > 0 && h > 0 && w < 20000 && h < 20000, "повреждённый растр: этаж {id} {w}x{h}");
            let mut data = vec![0u8; (w * h) as usize];
            r.read_exact(&mut data)?;
            floors.insert(id, FloorHalf { l, img: Gray { w, h, data } });
        }
        Ok(Self { surface, floors })
    }
}

fn half(m: &Mat) -> Result<Mat> {
    let mut out = Mat::default();
    let size = Size::new((m.cols() / 2).max(1), (m.rows() / 2).max(1));
    imgproc::resize(m, &mut out, size, 0.0, 0.0, imgproc::INTER_AREA)?;
    Ok(out)
}

fn read_u32(r: &mut impl Read) -> Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}

fn read_f64(r: &mut impl Read) -> Result<f64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b)?;
    Ok(f64::from_le_bytes(b))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ramp(w: i32, h: i32, base: u8) -> Gray {
        Gray { w, h, data: (0..w * h).map(|i| base.wrapping_add(i as u8)).collect() }
    }

    #[test]
    fn crop_fills_outside_with_zeros() {
        let g = ramp(4, 4, 1);
        let c = g.crop(-1, -1, 3, 3);
        assert_eq!(c.data, vec![0, 0, 0, 0, 1, 2, 0, 5, 6]);
    }

    #[test]
    fn surface_half_stitches_tiles() {
        let mut surface = HashMap::new();
        surface.insert((0, 0), Gray { w: HALF_TILE, h: HALF_TILE, data: vec![10; (HALF_TILE * HALF_TILE) as usize] });
        surface.insert((1, 0), Gray { w: HALF_TILE, h: HALF_TILE, data: vec![20; (HALF_TILE * HALF_TILE) as usize] });
        let r = Raster { surface, floors: HashMap::new() };
        let c = r.surface_half(HALF_TILE - 2, 0, 4, 1);
        assert_eq!(c.data, vec![10, 10, 20, 20]);
        let c = r.surface_half(-2, 0, 4, 1);
        assert_eq!(c.data, vec![0, 0, 10, 10]);
    }

    #[test]
    fn save_load_roundtrip() {
        let mut surface = HashMap::new();
        surface.insert((3, 4), Gray { w: HALF_TILE, h: HALF_TILE, data: vec![7; (HALF_TILE * HALF_TILE) as usize] });
        let mut floors = HashMap::new();
        floors.insert(349, FloorHalf { l: [-5903.0, -8186.0], img: ramp(5, 3, 0) });
        let r = Raster { surface, floors };
        let path = std::env::temp_dir().join(format!("gt-raster-test-{}.bin", std::process::id()));
        r.save(&path).unwrap();
        let back = Raster::load(&path).unwrap();
        std::fs::remove_file(&path).ok();
        assert!(back.has_tile((3, 4)));
        let f = back.floor(349).unwrap();
        assert_eq!(f.l, [-5903.0, -8186.0]);
        assert_eq!(f.img, ramp(5, 3, 0));
    }
}
