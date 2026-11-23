//! Индекс ORB-признаков карты: строится один раз по тайлам и хранится на диске.

use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::Path;

use anyhow::{bail, ensure, Context, Result};
use opencv::core::{KeyPoint, Mat, Ptr, Scalar, Vector, CV_8UC1};
use opencv::features2d::{ORB_ScoreType, ORB};
use opencv::prelude::*;

use super::tiles::TileStore;
use crate::hoyolab::api::TILE_SIZE;

const MAGIC: &[u8; 6] = b"GTIDX\x01";
/// Длина ORB-дескриптора в байтах.
pub const DESC_LEN: usize = 32;

/// Параметры ORB, общие для индекса и запросов: разные настройки дадут
/// несопоставимые дескрипторы.
pub fn make_orb(nfeatures: i32) -> Result<Ptr<ORB>> {
    Ok(ORB::create(nfeatures, 1.2, 8, 15, 0, 2, ORB_ScoreType::HARRIS_SCORE, 15, 8)?)
}

pub struct FeatureIndex {
    pub map_id: u32,
    pub map_version: String,
    pub zoom: i32,
    /// Координаты признаков в zoom px.
    pub points: Vec<[f32; 2]>,
    /// Дескрипторы подряд, `DESC_LEN` байт на признак.
    pub desc: Vec<u8>,
}

#[derive(Debug, Clone, Copy)]
pub struct BuildParams {
    /// Сторона блока в тайлах.
    pub block_tiles: u32,
    pub features_per_block: i32,
}

impl Default for BuildParams {
    fn default() -> Self {
        Self { block_tiles: 4, features_per_block: 1500 }
    }
}

impl FeatureIndex {
    pub fn len(&self) -> usize {
        self.points.len()
    }

    pub fn is_empty(&self) -> bool {
        self.points.is_empty()
    }

    /// Строит индекс по скачанным тайлам. Карта обрабатывается блоками
    /// `block_tiles x block_tiles` с полем в один тайл, чтобы признаки у
    /// границ блоков не терялись; в индекс попадают только признаки из
    /// внутренней части блока.
    pub fn build(store: &TileStore, params: BuildParams, progress: impl Fn(usize, usize)) -> Result<Self> {
        let ts = TILE_SIZE as i32;
        let b = params.block_tiles as i32;
        let margin = ts;
        let bx_n = (store.cols as i32 + b - 1) / b;
        let by_n = (store.rows as i32 + b - 1) / b;
        let mut orb = make_orb(params.features_per_block)?;
        let mut points = Vec::new();
        let mut desc = Vec::new();

        for by in 0..by_n {
            for bx in 0..bx_n {
                progress((by * bx_n + bx + 1) as usize, (bx_n * by_n) as usize);
                let (x0, y0) = (bx * b * ts, by * b * ts);
                let side = b * ts;
                let img = store.crop(x0 - margin, y0 - margin, side + 2 * margin, side + 2 * margin)?;
                if !has_content(&img)? {
                    continue;
                }
                let mask = content_mask(&img)?;
                let mut kps = Vector::<KeyPoint>::new();
                let mut d = Mat::default();
                orb.detect_and_compute(&img, &mask, &mut kps, &mut d, false)?;
                if kps.is_empty() {
                    continue;
                }
                ensure!(d.cols() as usize == DESC_LEN, "неожиданная длина дескриптора: {}", d.cols());
                let bytes = d.data_bytes()?;
                for (i, kp) in kps.iter().enumerate() {
                    let p = kp.pt();
                    let (lx, ly) = (p.x - margin as f32, p.y - margin as f32);
                    if lx < 0.0 || ly < 0.0 || lx >= side as f32 || ly >= side as f32 {
                        continue;
                    }
                    points.push([x0 as f32 + lx, y0 as f32 + ly]);
                    desc.extend_from_slice(&bytes[i * DESC_LEN..(i + 1) * DESC_LEN]);
                }
            }
        }

        Ok(Self {
            map_id: store.geom.map_id,
            map_version: store.geom.map_version.clone(),
            zoom: store.zoom,
            points,
            desc,
        })
    }

    /// Дескрипторы диапазона признаков как `Mat` (n x 32, CV_8U) для матчера.
    pub fn descriptors_mat(&self, range: std::ops::Range<usize>) -> Result<Mat> {
        let mut m = Mat::new_rows_cols_with_default(range.len() as i32, DESC_LEN as i32, CV_8UC1, Scalar::all(0.0))?;
        m.data_bytes_mut()?
            .copy_from_slice(&self.desc[range.start * DESC_LEN..range.end * DESC_LEN]);
        Ok(m)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("part");
        {
            let mut w = BufWriter::new(File::create(&tmp)?);
            w.write_all(MAGIC)?;
            w.write_all(&self.map_id.to_le_bytes())?;
            w.write_all(&self.zoom.to_le_bytes())?;
            w.write_all(&(self.map_version.len() as u32).to_le_bytes())?;
            w.write_all(self.map_version.as_bytes())?;
            w.write_all(&(self.len() as u32).to_le_bytes())?;
            for p in &self.points {
                w.write_all(&p[0].to_le_bytes())?;
                w.write_all(&p[1].to_le_bytes())?;
            }
            w.write_all(&self.desc)?;
            w.flush()?;
        }
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    pub fn load(path: &Path) -> Result<Self> {
        let mut r = BufReader::new(File::open(path).with_context(|| format!("открытие индекса {}", path.display()))?);
        let mut magic = [0u8; 6];
        r.read_exact(&mut magic)?;
        if &magic != MAGIC {
            bail!("{} не является индексом genshin-tracker", path.display());
        }
        let map_id = read_u32(&mut r)?;
        let zoom = read_u32(&mut r)? as i32;
        let vlen = read_u32(&mut r)? as usize;
        ensure!(vlen < 256, "повреждённый индекс: длина версии {vlen}");
        let mut v = vec![0u8; vlen];
        r.read_exact(&mut v)?;
        let n = read_u32(&mut r)? as usize;
        let mut raw = vec![0u8; n * 8];
        r.read_exact(&mut raw)?;
        let points = raw
            .chunks_exact(8)
            .map(|c| {
                [
                    f32::from_le_bytes(c[0..4].try_into().unwrap()),
                    f32::from_le_bytes(c[4..8].try_into().unwrap()),
                ]
            })
            .collect();
        let mut desc = vec![0u8; n * DESC_LEN];
        r.read_exact(&mut desc)?;
        Ok(Self { map_id, map_version: String::from_utf8(v)?, zoom, points, desc })
    }
}

fn read_u32(r: &mut impl Read) -> Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}

/// Блок без заметной текстуры (пустота за краем карты, сплошное море) пропускаем.
fn has_content(img: &Mat) -> Result<bool> {
    let mut mean = Mat::default();
    let mut std = Mat::default();
    opencv::core::mean_std_dev(img, &mut mean, &mut std, &opencv::core::no_array())?;
    Ok(*std.at::<f64>(0)? > 4.0)
}

/// Маска «есть изображение»: нулевые пиксели — отсутствующие тайлы.
fn content_mask(img: &Mat) -> Result<Mat> {
    let mut mask = Mat::default();
    opencv::imgproc::threshold(img, &mut mask, 0.0, 255.0, opencv::imgproc::THRESH_BINARY)?;
    Ok(mask)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_load_roundtrip() {
        let idx = FeatureIndex {
            map_id: 2,
            map_version: "v1".into(),
            zoom: -2,
            points: vec![[1.5, 2.5], [100.0, 200.0]],
            desc: (0..64).map(|i| i as u8).collect(),
        };
        let path = std::env::temp_dir().join(format!("gt-index-test-{}.idx", std::process::id()));
        idx.save(&path).unwrap();
        let back = FeatureIndex::load(&path).unwrap();
        std::fs::remove_file(&path).ok();
        assert_eq!(back.map_id, 2);
        assert_eq!(back.zoom, -2);
        assert_eq!(back.map_version, "v1");
        assert_eq!(back.points, idx.points);
        assert_eq!(back.desc, idx.desc);
    }
}
