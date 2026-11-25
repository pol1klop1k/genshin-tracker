//! Вырезание миникарты из кадра игры и маска для матчинга.

use anyhow::{ensure, Result};
use opencv::core::{Mat, Point, Rect, Scalar, CV_8UC1};
use opencv::imgproc;
use opencv::prelude::*;

/// Положение миникарты в кадре 1920x1080 (интерфейс игры масштабируется по высоте
/// и привязан к левому верхнему углу). Уточняется на этапе 0 по скриншотам.
pub const REF_RECT_1080: (f64, f64, f64, f64) = (62.0, 19.0, 212.0, 212.0);

/// Кадр меньше этого размера считается уже вырезанной миникартой.
const PRECROPPED_MAX_SIDE: i32 = 400;

pub fn default_rect(frame_w: i32, frame_h: i32) -> Rect {
    let k = frame_h as f64 / 1080.0;
    let (x, y, w, h) = REF_RECT_1080;
    let r = Rect::new((x * k).round() as i32, (y * k).round() as i32, (w * k).round() as i32, (h * k).round() as i32);
    Rect::new(r.x, r.y, r.width.min(frame_w - r.x), r.height.min(frame_h - r.y))
}

/// Возвращает серую миникарту: либо вырез из полного кадра, либо сам кадр,
/// если он уже является вырезом.
pub fn extract(frame: &Mat, rect: Option<Rect>) -> Result<Mat> {
    let gray = to_gray(frame)?;
    let small = gray.cols() <= PRECROPPED_MAX_SIDE && gray.rows() <= PRECROPPED_MAX_SIDE;
    if rect.is_none() && small {
        return Ok(gray);
    }
    let r = rect.unwrap_or_else(|| default_rect(gray.cols(), gray.rows()));
    ensure!(
        r.x >= 0 && r.y >= 0 && r.x + r.width <= gray.cols() && r.y + r.height <= gray.rows() && r.width > 16,
        "прямоугольник миникарты {r:?} не помещается в кадр {}x{}",
        gray.cols(),
        gray.rows()
    );
    Ok(Mat::roi(&gray, r)?.try_clone()?)
}

/// Цветной вырез миникарты (BGR), по тем же правилам, что `extract`.
pub fn extract_color(frame: &Mat, rect: Option<Rect>) -> Result<Mat> {
    let small = frame.cols() <= PRECROPPED_MAX_SIDE && frame.rows() <= PRECROPPED_MAX_SIDE;
    let bgr = if frame.channels() == 4 {
        let mut c = Mat::default();
        imgproc::cvt_color_def(frame, &mut c, imgproc::COLOR_BGRA2BGR)?;
        c
    } else {
        frame.try_clone()?
    };
    if rect.is_none() && small {
        return Ok(bgr);
    }
    let r = rect.unwrap_or_else(|| default_rect(bgr.cols(), bgr.rows()));
    Ok(Mat::roi(&bgr, r)?.try_clone()?)
}

/// Маска «это карта, а не значок»: 255 — использовать пиксель, 0 — нет.
/// Исключаются насыщенные цветные значки (стрелка игрока, метки, золото) и
/// центр со стрелкой и конусом обзора. Белое не исключается: в снежных районах
/// это сама карта.
pub fn icon_mask(bgr: &Mat) -> Result<Mat> {
    let mut hsv = Mat::default();
    imgproc::cvt_color_def(bgr, &mut hsv, imgproc::COLOR_BGR2HSV)?;
    let (w, h) = (bgr.cols(), bgr.rows());
    let mut mask = Mat::new_rows_cols_with_default(h, w, CV_8UC1, Scalar::all(255.0))?;
    let data = hsv.data_bytes()?.to_vec();
    {
        let m = mask.data_bytes_mut()?;
        for i in 0..(w * h) as usize {
            let (s, v) = (data[i * 3 + 1], data[i * 3 + 2]);
            if s > 130 && v > 110 {
                m[i] = 0;
            }
        }
    }
    // Значки с контуром: расширяем исключённые области — контур значка даёт
    // сильный градиент и на пару пикселей шире самого значка.
    let kernel = imgproc::get_structuring_element_def(imgproc::MORPH_ELLIPSE, opencv::core::Size::new(9, 9))?;
    let mut eroded = Mat::default();
    imgproc::erode_def(&mask, &mut eroded, &kernel)?;
    let c = Point::new(w / 2, h / 2);
    imgproc::circle(&mut eroded, c, (w.min(h) as f64 * 0.12) as i32, Scalar::all(0.0), -1, imgproc::LINE_8, 0)?;
    Ok(eroded)
}

pub fn to_gray(img: &Mat) -> Result<Mat> {
    if img.channels() == 1 {
        return Ok(img.try_clone()?);
    }
    let code = if img.channels() == 4 { imgproc::COLOR_BGRA2GRAY } else { imgproc::COLOR_BGR2GRAY };
    let mut g = Mat::default();
    imgproc::cvt_color_def(img, &mut g, code)?;
    Ok(g)
}

/// Маска миникарты: круг без рамки и без стрелки игрока в центре.
pub fn mask(w: i32, h: i32) -> Result<Mat> {
    let mut m = Mat::new_rows_cols_with_default(h, w, CV_8UC1, Scalar::all(0.0))?;
    let c = Point::new(w / 2, h / 2);
    let side = w.min(h) as f64;
    imgproc::circle(&mut m, c, (side * 0.45) as i32, Scalar::all(255.0), -1, imgproc::LINE_8, 0)?;
    imgproc::circle(&mut m, c, (side * 0.12) as i32, Scalar::all(0.0), -1, imgproc::LINE_8, 0)?;
    Ok(m)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_rect_scales_with_height() {
        assert_eq!(default_rect(1920, 1080), Rect::new(62, 19, 212, 212));
        assert_eq!(default_rect(2560, 1440), Rect::new(83, 25, 283, 283));
        // 21:9 — интерфейс привязан к левому краю, масштаб по высоте.
        assert_eq!(default_rect(2560, 1080), Rect::new(62, 19, 212, 212));
    }
}
