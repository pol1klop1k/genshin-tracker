//! Фрагмент карты HoYoLAB вокруг отмеченной точки для плашки: цветные тайлы
//! (или картинка этажа), метка в стиле сайта — тёмный кружок с золотым ободком
//! и значком категории, — зелёная галочка «отмечено» и позиция игрока.

use anyhow::Result;
use opencv::core::{Mat, Point, Rect, Scalar, Size, Vector, CV_8UC3};
use opencv::imgproc;
use opencv::prelude::*;

use crate::locate::layers::{LayerStore, SURFACE};
use crate::locate::{Frame, TileStore};

/// Что показать на фрагменте.
pub struct SnippetSpec<'a> {
    /// Отмеченная точка (центр фрагмента), координаты карты.
    pub point: [f64; 2],
    pub floor: u32,
    /// Где стоял игрок.
    pub player: [f64; 2],
    /// Значок категории (BGRA или BGR).
    pub icon: Option<&'a Mat>,
    /// Размер картинки в пикселях.
    pub size: Size,
    /// Сколько единиц карты помещается по ширине.
    pub width_units: f64,
    /// Масштаб интерфейса (DPI / 96).
    pub ui_scale: f64,
}

const GOLD: (f64, f64, f64) = (110.0, 183.0, 217.0); // BGR #D9B76E
const PIN_FILL: (f64, f64, f64) = (50.0, 35.0, 29.0); // BGR #1D2332
const CHECK: (f64, f64, f64) = (151.0, 220.0, 61.0); // BGR #3DDC97
const PLAYER: (f64, f64, f64) = (247.0, 195.0, 79.0); // BGR #4FC3F7

fn sc(c: (f64, f64, f64)) -> Scalar {
    Scalar::new(c.0, c.1, c.2, 255.0)
}

pub fn render(tiles: &TileStore, layers: &LayerStore, frame: &Frame, spec: &SnippetSpec) -> Result<Mat> {
    let (w, h) = (spec.size.width, spec.size.height);
    let units_per_px = spec.width_units / w as f64;
    let (uw, uh) = (spec.width_units, h as f64 * units_per_px);
    let left = [spec.point[0] - uw / 2.0, spec.point[1] - uh / 2.0];

    // Участок карты в натуральном размере (1 единица = 1 px), затем увеличение.
    let raw = if spec.floor == SURFACE {
        let p = frame.pos_to_map_px(left);
        tiles.crop_color(p[0].round() as i32, p[1].round() as i32, uw.ceil() as i32, uh.ceil() as i32)?
    } else {
        floor_crop(layers, spec.floor, left, uw.ceil() as i32, uh.ceil() as i32)?
    };
    let mut img = Mat::default();
    imgproc::resize(&raw, &mut img, spec.size, 0.0, 0.0, imgproc::INTER_CUBIC)?;

    let s = spec.ui_scale;
    let to_px = |pos: [f64; 2]| Point::new(((pos[0] - left[0]) / units_per_px).round() as i32, ((pos[1] - left[1]) / units_per_px).round() as i32);

    // Игрок: белая точка с голубым ободком.
    let pp = to_px(spec.player);
    if pp.x >= 0 && pp.y >= 0 && pp.x < w && pp.y < h {
        imgproc::circle(&mut img, pp, (6.0 * s) as i32, sc(PLAYER), -1, imgproc::LINE_AA, 0)?;
        imgproc::circle(&mut img, pp, (3.5 * s) as i32, Scalar::all(255.0), -1, imgproc::LINE_AA, 0)?;
    }

    // Метка: тень, хвостик, кружок с золотым ободком, значок.
    let c = to_px(spec.point);
    let r = (15.0 * s) as i32;
    let shadow_off = Point::new(0, (2.0 * s) as i32);
    blend_circle(&mut img, Point::new(c.x + shadow_off.x, c.y + shadow_off.y), r + (2.0 * s) as i32, Scalar::all(0.0), 0.35)?;
    let tail = Vector::<Point>::from_iter([
        Point::new(c.x - (5.0 * s) as i32, c.y + r - (3.0 * s) as i32),
        Point::new(c.x + (5.0 * s) as i32, c.y + r - (3.0 * s) as i32),
        Point::new(c.x, c.y + r + (7.0 * s) as i32),
    ]);
    imgproc::fill_convex_poly(&mut img, &tail, sc(GOLD), imgproc::LINE_AA, 0)?;
    imgproc::circle(&mut img, c, r, sc(PIN_FILL), -1, imgproc::LINE_AA, 0)?;
    imgproc::circle(&mut img, c, r, sc(GOLD), (2.0 * s).max(1.0) as i32, imgproc::LINE_AA, 0)?;
    if let Some(icon) = spec.icon {
        let side = (24.0 * s) as i32;
        paste_icon(&mut img, icon, Rect::new(c.x - side / 2, c.y - side / 2, side, side))?;
    }

    // Галочка «отмечено».
    let bc = Point::new(c.x + (r as f64 * 0.78) as i32, c.y - (r as f64 * 0.78) as i32);
    let br = (7.5 * s) as i32;
    imgproc::circle(&mut img, bc, br + (1.5 * s) as i32, sc(PIN_FILL), -1, imgproc::LINE_AA, 0)?;
    imgproc::circle(&mut img, bc, br, sc(CHECK), -1, imgproc::LINE_AA, 0)?;
    let check = Vector::<Point>::from_iter([
        Point::new(bc.x - (3.5 * s) as i32, bc.y),
        Point::new(bc.x - (1.0 * s) as i32, bc.y + (2.8 * s) as i32),
        Point::new(bc.x + (3.8 * s) as i32, bc.y - (2.8 * s) as i32),
    ]);
    imgproc::polylines(&mut img, &Vector::<Vector<Point>>::from_iter([check]), false, Scalar::all(255.0), (1.8 * s).max(1.0) as i32, imgproc::LINE_AA, 0)?;
    Ok(img)
}

/// Круг с прозрачностью `alpha` поверх картинки (для мягкой тени).
fn blend_circle(img: &mut Mat, c: Point, r: i32, color: Scalar, alpha: f64) -> Result<()> {
    let mut layer = img.try_clone()?;
    imgproc::circle(&mut layer, c, r, color, -1, imgproc::LINE_AA, 0)?;
    let mut blurred = Mat::default();
    imgproc::gaussian_blur_def(&layer, &mut blurred, Size::new(0, 0), (r as f64 * 0.25).max(1.0))?;
    let mut out = Mat::default();
    opencv::core::add_weighted_def(&blurred, alpha, img, 1.0 - alpha, 0.0, &mut out)?;
    *img = out;
    Ok(())
}

/// Значок с альфа-каналом поверх картинки в прямоугольнике `dst` (с обрезкой по краям).
fn paste_icon(img: &mut Mat, icon: &Mat, dst: Rect) -> Result<()> {
    let mut sized = Mat::default();
    imgproc::resize(icon, &mut sized, dst.size(), 0.0, 0.0, imgproc::INTER_AREA)?;
    let clip = dst & Rect::new(0, 0, img.cols(), img.rows());
    if clip.width <= 0 || clip.height <= 0 {
        return Ok(());
    }
    let ch = sized.channels() as usize;
    let iw = sized.cols() as usize;
    let src = sized.data_bytes()?.to_vec();
    let cols = img.cols() as usize;
    let out = img.data_bytes_mut()?;
    for y in clip.y..clip.y + clip.height {
        for x in clip.x..clip.x + clip.width {
            let (sx, sy) = ((x - dst.x) as usize, (y - dst.y) as usize);
            let si = (sy * iw + sx) * ch;
            let a = if ch == 4 { src[si + 3] as f32 / 255.0 } else { 1.0 };
            let di = (y as usize * cols + x as usize) * 3;
            for k in 0..3 {
                out[di + k] = (src[si + k] as f32 * a + out[di + k] as f32 * (1.0 - a)).round() as u8;
            }
        }
    }
    Ok(())
}

/// Вырез картинки этажа (1 px = 1 единица) поверх тёмного фона.
fn floor_crop(layers: &LayerStore, floor: u32, left: [f64; 2], w: i32, h: i32) -> Result<Mat> {
    let mut out = Mat::new_rows_cols_with_default(h, w, CV_8UC3, Scalar::new(40.0, 30.0, 24.0, 0.0))?;
    let Some(f) = layers.floor(floor) else { return Ok(out) };
    let Some(img) = layers.load(f)? else { return Ok(out) };
    let x0 = (left[0] - f.overlay.l_x).round() as i32;
    let y0 = (left[1] - f.overlay.l_y).round() as i32;
    let src = Rect::new(x0, y0, w, h);
    let clip = src & Rect::new(0, 0, img.cols(), img.rows());
    if clip.width <= 0 || clip.height <= 0 {
        return Ok(out);
    }
    let part = Mat::roi(&img, clip)?.try_clone()?;
    paste_icon(&mut out, &part, Rect::new(clip.x - x0, clip.y - y0, clip.width, clip.height))?;
    Ok(out)
}
