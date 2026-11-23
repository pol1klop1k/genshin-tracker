//! Этап 0: проверка, что миникарта игры надёжно находится на карте HoYoLAB.
//!
//! ```text
//! locate-probe fetch                 # скачать тайлы уровня --zoom
//! locate-probe build                 # построить индекс признаков
//! locate-probe selftest --n 100      # синтетическая проверка на вырезах из самой карты
//! locate-probe locate shot1.png ...  # реальные скриншоты (полный кадр или вырез миникарты)
//! ```

use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use opencv::core::{Mat, Point, Rect, Scalar, Size, Vector, CV_8UC1};
use opencv::prelude::*;
use opencv::{imgcodecs, imgproc};

use genshin_tracker::hoyolab::Client;
use genshin_tracker::locate::coords::{distance, map_px_to_zoom_px, zoom_factor};
use genshin_tracker::locate::global::LocateParams;
use genshin_tracker::locate::index::BuildParams;
use genshin_tracker::locate::{minimap, FeatureIndex, Frame, Locator, TileStore};

#[derive(Parser)]
#[command(about = "Проверка локализации по миникарте (этап 0)")]
struct Cli {
    /// Каталог кеша (тайлы и индекс). По умолчанию %LOCALAPPDATA%\genshin-tracker.
    #[arg(long, global = true)]
    cache_dir: Option<PathBuf>,
    #[arg(long, global = true, default_value_t = 2)]
    map_id: u32,
    /// Уровень зума тайлов для индекса (0 — натуральный размер, -1 — вдвое меньше...).
    #[arg(long, global = true, default_value_t = -2, allow_hyphen_values = true)]
    zoom: i32,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Скачать тайлы карты.
    Fetch {
        #[arg(long, default_value_t = 8)]
        threads: usize,
    },
    /// Построить индекс признаков по скачанным тайлам.
    Build {
        #[arg(long, default_value_t = 1500)]
        features_per_block: i32,
    },
    /// Синтетическая проверка: случайные вырезы карты как «миникарты».
    Selftest {
        #[arg(long, default_value_t = 100)]
        n: usize,
        /// Сколько map px видно по ширине миникарты.
        #[arg(long, default_value_t = 400.0)]
        view: f64,
        /// Сторона синтетической миникарты в пикселях экрана.
        #[arg(long, default_value_t = 212)]
        side: i32,
        #[arg(long, default_value_t = 1.0)]
        query_scale: f64,
        #[arg(long, default_value_t = 1)]
        seed: u64,
        #[arg(long, default_value_t = 0.8)]
        ratio: f32,
        #[arg(long, default_value_t = 12)]
        min_inliers: usize,
    },
    /// Локализовать реальные скриншоты.
    Locate {
        files: Vec<PathBuf>,
        /// Прямоугольник миникарты в кадре: x,y,w,h. По умолчанию — расчёт от 1920x1080.
        #[arg(long, value_parser = parse_rect)]
        rect: Option<Rect>,
        /// Перебираемые масштабы запроса, через запятую.
        #[arg(long, default_value = "0.5,0.7,1.0,1.4,2.0", value_delimiter = ',')]
        scales: Vec<f64>,
        /// Куда сложить отладочные картинки (вырез + найденный участок карты).
        #[arg(long, default_value = "debug")]
        debug_dir: PathBuf,
    },
}

fn parse_rect(s: &str) -> Result<Rect, String> {
    let v: Vec<i32> = s.split(',').map(|p| p.trim().parse().map_err(|e| format!("{e}"))).collect::<Result<_, _>>()?;
    match v[..] {
        [x, y, w, h] => Ok(Rect::new(x, y, w, h)),
        _ => Err("ожидается x,y,w,h".into()),
    }
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let root = cli
        .cache_dir
        .clone()
        .or_else(|| dirs::cache_dir().map(|d| d.join("genshin-tracker")))
        .context("не удалось определить каталог кеша")?;
    let client = Client::new("ru-ru");
    let geom = client.map_info(cli.map_id)?;
    if cli.zoom < geom.min_zoom || cli.zoom > geom.max_zoom {
        bail!("zoom {} вне диапазона карты {}..{}", cli.zoom, geom.min_zoom, geom.max_zoom);
    }
    let frame = Frame::from_geometry(&geom);
    let store = TileStore::new(&root.join("tiles"), geom.clone(), cli.zoom);
    let index_path = root
        .join("index")
        .join(format!("{}_{}_z{}.idx", geom.map_id, geom.map_version, cli.zoom));
    println!(
        "карта {} версии {}: {}x{} px, origin {:?}; zoom {} → {}x{} тайлов",
        geom.map_id, geom.map_version, geom.total_size[0], geom.total_size[1], geom.origin, cli.zoom, store.cols, store.rows
    );

    match cli.cmd {
        Cmd::Fetch { threads } => {
            let t = Instant::now();
            let st = store.fetch_all(&client, threads, |done, total| {
                if done % 200 == 0 || done == total {
                    eprintln!("  тайлы: {done}/{total}");
                }
            })?;
            println!("готово за {:.1} с: скачано {}, из кеша {}, пустых {}", t.elapsed().as_secs_f64(), st.downloaded, st.cached, st.empty);
        }
        Cmd::Build { features_per_block } => {
            let t = Instant::now();
            let params = BuildParams { features_per_block, ..Default::default() };
            let idx = FeatureIndex::build(&store, params, |done, total| {
                if done % 50 == 0 || done == total {
                    eprintln!("  блоки: {done}/{total}");
                }
            })?;
            idx.save(&index_path)?;
            let size = std::fs::metadata(&index_path)?.len();
            println!(
                "индекс: {} признаков, {:.1} МБ, {:.1} с → {}",
                idx.len(),
                size as f64 / 1_048_576.0,
                t.elapsed().as_secs_f64(),
                index_path.display()
            );
        }
        Cmd::Selftest { n, view, side, query_scale, seed, ratio, min_inliers } => {
            let mut loc = load_locator(&index_path)?;
            let params = LocateParams { query_scale, ratio, min_inliers, ..Default::default() };
            selftest(&store, &mut loc, n, view, side, params, seed)?;
        }
        Cmd::Locate { files, rect, scales, debug_dir } => {
            let mut loc = load_locator(&index_path)?;
            std::fs::create_dir_all(&debug_dir)?;
            for f in &files {
                if let Err(e) = locate_file(&store, &mut loc, &frame, f, rect, &scales, &debug_dir) {
                    println!("{}: ошибка: {e:#}", f.display());
                }
            }
        }
    }
    Ok(())
}

fn load_locator(path: &Path) -> Result<Locator> {
    let t = Instant::now();
    let idx = FeatureIndex::load(path).context("сначала выполните `fetch` и `build`")?;
    let n = idx.len();
    let loc = Locator::new(idx)?;
    eprintln!("индекс загружен: {n} признаков за {} мс", t.elapsed().as_millis());
    Ok(loc)
}

fn selftest(store: &TileStore, loc: &mut Locator, n: usize, view: f64, side: i32, params: LocateParams, seed: u64) -> Result<()> {
    let mut rng = XorShift(seed.max(1));
    let k = zoom_factor(store.zoom);
    let patch = (view * k).round() as i32;
    let (w, h) = store.size_px();
    let mask = minimap::mask(side, side)?;
    let mut errors = Vec::with_capacity(n);
    let mut times = Vec::with_capacity(n);
    let mut failed = 0usize;
    let mut done = 0usize;
    let mut attempts = 0usize;
    while done < n && attempts < n * 50 {
        attempts += 1;
        let cx = patch + (rng.next() % (w - 2 * patch).max(1) as u64) as i32;
        let cy = patch + (rng.next() % (h - 2 * patch).max(1) as u64) as i32;
        let crop = store.crop(cx - patch / 2, cy - patch / 2, patch, patch)?;
        if !textured(&crop)? {
            continue;
        }
        done += 1;
        let mut q = Mat::default();
        imgproc::resize(&crop, &mut q, Size::new(side, side), 0.0, 0.0, imgproc::INTER_AREA)?;
        add_fake_icons(&mut q, &mut rng)?;

        let t = Instant::now();
        let fix = loc.locate(&q, &mask, params)?;
        times.push(t.elapsed().as_secs_f64() * 1000.0);
        let truth = [cx as f64 / k, cy as f64 / k];
        match fix {
            Some(f) => errors.push(distance(f.map_px, truth)),
            None => {
                failed += 1;
                if failed <= 8 {
                    std::fs::create_dir_all("debug")?;
                    imgcodecs::imwrite(&format!("debug/selftest_fail_{failed}.png"), &q, &Vector::new())?;
                }
            }
        }
    }

    errors.sort_by(|a, b| a.partial_cmp(b).unwrap());
    times.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let within = |lim: f64| errors.iter().filter(|e| **e <= lim).count();
    println!("selftest: {done} проб, view={view} map px, side={side}, {params:?}");
    println!("  не найдено: {failed}");
    println!("  ошибка ≤5: {}, ≤15: {}, ≤50: {}, >50: {}", within(5.0), within(15.0), within(50.0), errors.len() - within(50.0));
    if !errors.is_empty() {
        println!("  медиана ошибки: {:.1} map px", errors[errors.len() / 2]);
    }
    if !times.is_empty() {
        println!("  время: медиана {:.0} мс, p95 {:.0} мс", times[times.len() / 2], times[times.len() * 95 / 100]);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn locate_file(
    store: &TileStore,
    loc: &mut Locator,
    frame: &Frame,
    path: &Path,
    rect: Option<Rect>,
    scales: &[f64],
    debug_dir: &Path,
) -> Result<()> {
    let img = imgcodecs::imread(path, imgcodecs::IMREAD_COLOR)?;
    if img.empty() {
        bail!("не удалось прочитать изображение");
    }
    let mm = minimap::extract(&img, rect)?;
    let mask = minimap::mask(mm.cols(), mm.rows())?;
    let stem = path.file_stem().unwrap_or_default().to_string_lossy().to_string();
    imgcodecs::imwrite(&debug_dir.join(format!("{stem}_minimap.png")), &mm, &Vector::new())?;

    let t = Instant::now();
    let mut best = None;
    for &s in scales {
        let fix = loc.locate(&mm, &mask, LocateParams { query_scale: s, ..Default::default() })?;
        if let Some(f) = fix {
            if best.map_or(true, |(_, b): (f64, genshin_tracker::locate::Fix)| f.inliers > b.inliers) {
                best = Some((s, f));
            }
        }
    }
    let ms = t.elapsed().as_millis();
    let Some((s, f)) = best else {
        println!("{stem}: позиция не найдена ({ms} мс на {} масштабов)", scales.len());
        return Ok(());
    };
    let pos = frame.map_px_to_pos(f.map_px);
    println!(
        "{stem}: pos=({:.1}, {:.1}) map_px=({:.0}, {:.0}) inliers={}/{} query_scale={s} scale={:.3} angle={:.1}° [{ms} мс]",
        pos[0], pos[1], f.map_px[0], f.map_px[1], f.inliers, f.good_matches, f.scale, f.angle_deg
    );

    // Участок карты вокруг найденной позиции в том же масштабе, что и миникарта.
    let z = map_px_to_zoom_px(f.map_px, store.zoom);
    let side = (mm.cols() as f64 * f.scale).round().max(16.0) as i32;
    let patch = store.crop(z[0] as i32 - side / 2, z[1] as i32 - side / 2, side, side)?;
    let mut resized = Mat::default();
    imgproc::resize(&patch, &mut resized, Size::new(mm.cols(), mm.rows()), 0.0, 0.0, imgproc::INTER_AREA)?;
    imgcodecs::imwrite(&debug_dir.join(format!("{stem}_map.png")), &resized, &Vector::new())?;
    Ok(())
}

fn textured(img: &Mat) -> Result<bool> {
    let mut mean = Mat::default();
    let mut std = Mat::default();
    opencv::core::mean_std_dev(img, &mut mean, &mut std, &opencv::core::no_array())?;
    let zeros = img.total() as i32 - opencv::core::count_non_zero(img)?;
    Ok(*std.at::<f64>(0)? > 18.0 && (zeros as f64) < img.total() as f64 * 0.05)
}

/// Имитация значков на миникарте (телепорты, сундуки, метки заданий).
fn add_fake_icons(img: &mut Mat, rng: &mut XorShift) -> Result<()> {
    debug_assert_eq!(img.typ(), CV_8UC1);
    let (w, h) = (img.cols(), img.rows());
    for _ in 0..(3 + rng.next() % 4) {
        let c = Point::new((rng.next() % w as u64) as i32, (rng.next() % h as u64) as i32);
        let r = 5 + (rng.next() % 6) as i32;
        let v = (rng.next() % 256) as f64;
        imgproc::circle(img, c, r, Scalar::all(v), -1, imgproc::LINE_AA, 0)?;
    }
    Ok(())
}

struct XorShift(u64);

impl XorShift {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
}
