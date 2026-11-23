//! Глобальная локализация: признаки миникарты сопоставляются со всем индексом
//! карты, преобразование оценивается RANSAC-ом.

use anyhow::Result;
use opencv::calib3d;
use opencv::core::{DMatch, KeyPoint, Mat, Point2f, Ptr, Size, Vector, NORM_HAMMING};
use opencv::features2d::{BFMatcher, ORB};
use opencv::imgproc;
use opencv::prelude::*;

use super::coords::zoom_px_to_map_px;
use super::index::{make_orb, FeatureIndex};

/// Результат локализации.
#[derive(Debug, Clone, Copy)]
pub struct Fix {
    /// Позиция центра миникарты в map px (zoom 0).
    pub map_px: [f64; 2],
    pub inliers: usize,
    pub good_matches: usize,
    /// Сколько zoom px индекса приходится на пиксель исходной миникарты.
    pub scale: f64,
    pub angle_deg: f64,
}

#[derive(Debug, Clone, Copy)]
pub struct LocateParams {
    /// Масштаб, с которым миникарта подаётся детектору (подгонка к зуму индекса).
    pub query_scale: f64,
    pub ratio: f32,
    pub min_inliers: usize,
    pub ransac_px: f64,
}

impl Default for LocateParams {
    fn default() -> Self {
        Self { query_scale: 1.0, ratio: 0.8, min_inliers: 12, ransac_px: 4.0 }
    }
}

/// BFMatcher принимает не более 2^18 - 1 строк в одной train-матрице.
const TRAIN_CHUNK: usize = (1 << 18) - 1;

pub struct Locator {
    index: FeatureIndex,
    /// Чанки дескрипторов индекса: (смещение первого признака, матрица).
    train: Vec<(usize, Mat)>,
    orb: Ptr<ORB>,
    matcher: Ptr<BFMatcher>,
}

impl Locator {
    pub fn new(index: FeatureIndex) -> Result<Self> {
        let mut train = Vec::new();
        let mut start = 0;
        while start < index.len() {
            let end = (start + TRAIN_CHUNK).min(index.len());
            train.push((start, index.descriptors_mat(start..end)?));
            start = end;
        }
        Ok(Self { index, train, orb: make_orb(800)?, matcher: BFMatcher::create(NORM_HAMMING, false)? })
    }

    pub fn index(&self) -> &FeatureIndex {
        &self.index
    }

    /// `minimap` — серое изображение миникарты, `mask` — маска того же размера.
    pub fn locate(&mut self, minimap: &Mat, mask: &Mat, p: LocateParams) -> Result<Option<Fix>> {
        let (img, msk) = if (p.query_scale - 1.0).abs() > 1e-3 {
            let size = Size::new(
                (minimap.cols() as f64 * p.query_scale).round() as i32,
                (minimap.rows() as f64 * p.query_scale).round() as i32,
            );
            let mut i = Mat::default();
            let mut m = Mat::default();
            imgproc::resize(minimap, &mut i, size, 0.0, 0.0, imgproc::INTER_AREA)?;
            imgproc::resize(mask, &mut m, size, 0.0, 0.0, imgproc::INTER_NEAREST)?;
            (i, m)
        } else {
            (minimap.try_clone()?, mask.try_clone()?)
        };

        let mut kps = Vector::<KeyPoint>::new();
        let mut desc = Mat::default();
        self.orb.detect_and_compute(&img, &msk, &mut kps, &mut desc, false)?;
        if kps.len() < p.min_inliers {
            return Ok(None);
        }

        // Два ближайших соседа для каждого дескриптора запроса по всем чанкам индекса.
        let mut best: Vec<[(f32, usize); 2]> = vec![[(f32::MAX, 0); 2]; desc.rows() as usize];
        for (offset, chunk) in &self.train {
            let mut knn = Vector::<Vector<DMatch>>::new();
            self.matcher.knn_train_match_def(&desc, chunk, &mut knn, 2)?;
            for pair in knn.iter() {
                for m in pair.iter() {
                    let slot = &mut best[m.query_idx as usize];
                    let cand = (m.distance, offset + m.train_idx as usize);
                    if cand.0 < slot[0].0 {
                        slot[1] = slot[0];
                        slot[0] = cand;
                    } else if cand.0 < slot[1].0 {
                        slot[1] = cand;
                    }
                }
            }
        }

        let mut src = Vector::<Point2f>::new();
        let mut dst = Vector::<Point2f>::new();
        for (qi, [a, b]) in best.iter().enumerate() {
            if b.0 == f32::MAX || a.0 >= p.ratio * b.0 {
                continue;
            }
            src.push(kps.get(qi)?.pt());
            let t = self.index.points[a.1];
            dst.push(Point2f::new(t[0], t[1]));
        }
        let good = src.len();
        if good < p.min_inliers {
            return Ok(None);
        }

        let mut inl = Mat::default();
        let m = calib3d::estimate_affine_partial_2d(&src, &dst, &mut inl, calib3d::RANSAC, p.ransac_px, 2000, 0.99, 10)?;
        if m.empty() {
            return Ok(None);
        }
        let inliers = opencv::core::count_non_zero(&inl)? as usize;
        if inliers < p.min_inliers {
            return Ok(None);
        }

        let (a, b, tx) = (*m.at_2d::<f64>(0, 0)?, *m.at_2d::<f64>(0, 1)?, *m.at_2d::<f64>(0, 2)?);
        let (c, d, ty) = (*m.at_2d::<f64>(1, 0)?, *m.at_2d::<f64>(1, 1)?, *m.at_2d::<f64>(1, 2)?);
        let (cx, cy) = (img.cols() as f64 / 2.0, img.rows() as f64 / 2.0);
        let zoom_px = [a * cx + b * cy + tx, c * cx + d * cy + ty];
        let s = (a * a + c * c).sqrt();

        Ok(Some(Fix {
            map_px: zoom_px_to_map_px(zoom_px, self.index.zoom),
            inliers,
            good_matches: good,
            scale: s * p.query_scale,
            angle_deg: c.atan2(a).to_degrees(),
        }))
    }
}
