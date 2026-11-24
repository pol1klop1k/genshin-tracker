//! Проверка локализации по миникарте на скриншотах.
//!
//! ```text
//! locate-probe prepare                          # тайлы z0 и этажи вокруг кандидатов → растр поиска
//! locate-probe locate shot1.png shot2.png ...   # полный кадр игры или вырез миникарты
//! locate-probe locate --chain shots/*.png       # каждая следующая позиция ищется сначала рядом с прошлой
//! locate-probe crop -- -4364 -6935 -3721 -6333  # вырез поверхности в PNG
//! locate-probe diag shot.png --area=x0,y0,x1,y1 # полный перебор масштабов в области
//! ```

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use opencv::core::{Mat, Point, Rect, Size, Vector};
use opencv::prelude::*;
use opencv::{imgcodecs, imgproc};

use genshin_tracker::hoyolab::Client;
use genshin_tracker::locate::categories::default_categories;
use genshin_tracker::locate::coords::{map_px_to_zoom_px, zoom_factor};
use genshin_tracker::locate::layers::{decode_file, SURFACE};
use genshin_tracker::locate::prepare::{ensure_raster, raster_path, tile_store};
use genshin_tracker::locate::{candidates, minimap, Frame, LayerStore, Raster, SearchParams, Searcher, TileStore};

#[derive(Parser)]
#[command(about = "Проверка локализации по миникарте")]
struct Cli {
    /// Каталог кеша. По умолчанию %LOCALAPPDATA%\genshin-tracker.
    #[arg(long, global = true)]
    cache_dir: Option<PathBuf>,
    #[arg(long, global = true, default_value_t = 2)]
    map_id: u32,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Скачать тайлы z0 и этажи вокруг кандидатов и собрать растр поиска.
    Prepare {
        #[arg(long, default_value_t = 12)]
        threads: usize,
    },
    /// Найти игрока и ближайшие точки на скриншотах.
    Locate {
        files: Vec<PathBuf>,
        /// Начальная позиция для локального поиска: x,y.
        #[arg(long, value_delimiter = ',', allow_hyphen_values = true)]
        prior: Option<Vec<f64>>,
        /// Использовать позицию предыдущего файла как начальную для следующего.
        #[arg(long)]
        chain: bool,
        /// Прямоугольник миникарты в кадре: x,y,w,h.
        #[arg(long, value_parser = parse_rect)]
        rect: Option<Rect>,
        #[arg(long, default_value_t = 0.415)]
        ratio_1440: f64,
    },
    /// Загрузить данные так же, как приложение (config.toml, кеш API, растр).
    AppData {
        /// Принудительно перечитать ответы API.
        #[arg(long)]
        refresh: bool,
    },
    /// Вырезать участок поверхности (координаты точек) в PNG, zoom 0.
    Crop {
        #[arg(allow_hyphen_values = true)]
        l_x: f64,
        #[arg(allow_hyphen_values = true)]
        l_y: f64,
        #[arg(allow_hyphen_values = true)]
        r_x: f64,
        #[arg(allow_hyphen_values = true)]
        r_y: f64,
        #[arg(long, default_value = "debug/crop.png")]
        out: PathBuf,
    },
    /// Полный перебор масштабов шаблона в области поверхности (zoom 0).
    Diag {
        file: PathBuf,
        #[arg(long, value_delimiter = ',', allow_hyphen_values = true)]
        area: Vec<f64>,
        /// Перебираемые отношения «map px на пиксель миникарты».
        #[arg(long, default_value = "0.3,0.35,0.4,0.45,0.5,0.6", value_delimiter = ',')]
        ratios: Vec<f64>,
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
    let frame = Frame::from_geometry(&geom);
    let tiles = tile_store(&root, &geom);
    let raster_path = raster_path(&root, &geom);

    match cli.cmd {
        Cmd::Prepare { threads } => {
            let t = Instant::now();
            let tree = client.label_tree(geom.map_id)?;
            let cats = default_categories(&tree);
            let points = client.point_list(geom.map_id)?;
            let groups = client.point_groups(geom.map_id)?;
            let cands = candidates::select(&points, &cats, &groups);
            let on_floors = cands.iter().filter(|c| c.floor != SURFACE).count();
            println!("категорий {}, кандидатов {} (на этажах {on_floors})", cats.len(), cands.len());
            let layers = LayerStore::new(&root.join("floors"), geom.map_id, &groups);
            let (raster, st) = ensure_raster(&client, &root, &geom, &cands, &layers, threads, |m: &str| eprintln!("  {m}"))?;
            println!(
                "растр: {} тайлов, {} этажей, {:.1} МБ; пересобран: {}, тайлов скачано {}, этажей {}; {:.1} с → {}",
                raster.tile_count(),
                raster.floor_count(),
                raster.bytes() as f64 / 1_048_576.0,
                st.rebuilt,
                st.tiles_downloaded,
                st.floors_downloaded,
                t.elapsed().as_secs_f64(),
                raster_path.display()
            );
        }
        Cmd::Locate { files, prior, chain, rect, ratio_1440 } => {
            let t = Instant::now();
            let tree = client.label_tree(geom.map_id)?;
            let cats = default_categories(&tree);
            let names: HashMap<u32, String> = cats.iter().map(|c| (c.label_id, c.name.clone())).collect();
            let points = client.point_list(geom.map_id)?;
            let groups = client.point_groups(geom.map_id)?;
            let cands = candidates::select(&points, &cats, &groups);
            let fetched_ms = t.elapsed().as_millis();
            let t = Instant::now();
            let raster = Raster::load(&raster_path).context("сначала выполните `prepare`")?;
            let raster_ms = t.elapsed().as_millis();
            let layers = LayerStore::new(&root.join("floors"), geom.map_id, &groups);
            let params = SearchParams { ratio_1440, ..Default::default() };
            eprintln!(
                "кандидатов {}, растр {:.1} МБ загружен за {raster_ms} мс (API {fetched_ms} мс), потоков {}",
                cands.len(),
                raster.bytes() as f64 / 1_048_576.0,
                params.threads
            );
            let searcher = Searcher::new(cands, raster, frame, tiles, layers, params);

            let mut last = prior.and_then(|p| (p.len() == 2).then(|| [p[0], p[1]]));
            for f in &files {
                match locate_file(&searcher, &names, f, rect, last) {
                    Ok(fix) => {
                        if chain {
                            last = fix.or(last);
                        }
                    }
                    Err(e) => println!("{}: ошибка: {e:#}", f.display()),
                }
            }
        }
        Cmd::AppData { refresh } => {
            let paths = genshin_tracker::app::mapdata::Paths::detect()?;
            let cfg = genshin_tracker::app::config::Config::load_or_create(&paths.config_file())?;
            for pass in 1..=2 {
                let t = Instant::now();
                let data = genshin_tracker::app::mapdata::load(&paths, &cfg, refresh && pass == 1, |m: &str| eprintln!("  {m}"))?;
                println!("проход {pass}: кандидатов {}, {} мс", data.searcher.candidates.len(), t.elapsed().as_millis());
            }
        }
        Cmd::Crop { l_x, l_y, r_x, r_y, out } => {
            let a = frame.pos_to_map_px([l_x, l_y]);
            let b = frame.pos_to_map_px([r_x, r_y]);
            let img = tiles.crop(a[0] as i32, a[1] as i32, (b[0] - a[0]) as i32, (b[1] - a[1]) as i32)?;
            if let Some(dir) = out.parent() {
                std::fs::create_dir_all(dir)?;
            }
            imgcodecs::imwrite(&out, &img, &Vector::new())?;
            println!("{}x{} → {}", img.cols(), img.rows(), out.display());
        }
        Cmd::Diag { file, area, ratios } => {
            let &[l_x, l_y, r_x, r_y] = area.as_slice() else { bail!("--area ожидает l_x,l_y,r_x,r_y") };
            diag(&tiles, &frame, &file, [l_x, l_y, r_x, r_y], &ratios)?;
        }
    }
    Ok(())
}

fn locate_file(searcher: &Searcher, names: &HashMap<u32, String>, path: &Path, rect: Option<Rect>, prior: Option<[f64; 2]>) -> Result<Option<[f64; 2]>> {
    let img = decode_file(path, imgcodecs::IMREAD_COLOR)?;
    if img.empty() {
        bail!("не удалось прочитать изображение");
    }
    let mm = minimap::extract(&img, rect)?;
    let stem = path.file_stem().unwrap_or_default().to_string_lossy().to_string();
    let t = Instant::now();
    let fix = searcher.search(&mm, img.rows(), prior, &HashSet::new())?;
    let ms = t.elapsed().as_millis();
    let Some(fix) = fix else {
        println!("{stem}: позиция не найдена [{ms} мс]");
        return Ok(None);
    };
    let floor = if fix.floor == SURFACE { "поверхность".to_string() } else { format!("этаж {}", fix.floor) };
    let near: Vec<String> = fix
        .nearby
        .iter()
        .take(3)
        .map(|n| format!("{} id={} {:.0} ед.", names.get(&n.label_id).map_or("?", |s| s.as_str()), n.point_id, n.dist))
        .collect();
    println!(
        "{stem}: ({:.0}, {:.0}) {floor} score={:.2} {} поиск, {} канд. [{ms} мс] → {}",
        fix.player[0],
        fix.player[1],
        fix.score,
        if fix.global { "глобальный" } else { "локальный" },
        fix.scanned,
        if near.is_empty() { "рядом нет точек".to_string() } else { near.join("; ") }
    );
    Ok(Some(fix.player))
}

/// Полный перебор масштабов шаблона в прямоугольнике поверхности: отделяет
/// «нет на карте» от «не тот масштаб».
fn diag(tiles: &TileStore, frame: &Frame, file: &Path, area: [f64; 4], ratios: &[f64]) -> Result<()> {
    let img = decode_file(file, imgcodecs::IMREAD_COLOR)?;
    let mm = minimap::to_gray(&minimap::extract(&img, None)?)?;
    let side = (mm.cols().min(mm.rows()) as f64 * 0.6) as i32;
    let tpl = Mat::roi(&mm, Rect::new((mm.cols() - side) / 2, (mm.rows() - side) / 2, side, side))?.try_clone()?;
    let k = zoom_factor(tiles.zoom);
    let a = map_px_to_zoom_px(frame.pos_to_map_px([area[0], area[1]]), tiles.zoom);
    let b = map_px_to_zoom_px(frame.pos_to_map_px([area[2], area[3]]), tiles.zoom);
    let target = tiles.crop(a[0] as i32, a[1] as i32, (b[0] - a[0]) as i32, (b[1] - a[1]) as i32)?;
    let mut results = Vec::new();
    for &r in ratios {
        let ts = (tpl.cols() as f64 * r * k).round() as i32;
        if ts < 16 || ts >= target.cols() || ts >= target.rows() {
            continue;
        }
        let mut t = Mat::default();
        imgproc::resize(&tpl, &mut t, Size::new(ts, ts), 0.0, 0.0, imgproc::INTER_AREA)?;
        let mut res = Mat::default();
        imgproc::match_template_def(&target, &t, &mut res, imgproc::TM_CCOEFF_NORMED)?;
        let mut max_v = 0.0;
        let mut max_l = Point::default();
        opencv::core::min_max_loc(&res, None, Some(&mut max_v), None, Some(&mut max_l), &opencv::core::no_array())?;
        let pos = [area[0] + (max_l.x as f64 + ts as f64 / 2.0) / k, area[1] + (max_l.y as f64 + ts as f64 / 2.0) / k];
        results.push((max_v, r, pos));
    }
    results.sort_by(|a, b| b.0.total_cmp(&a.0));
    for (score, r, pos) in results {
        println!("{score:.3}  r={r:<5} pos=({:.0}, {:.0})", pos[0], pos[1]);
    }
    Ok(())
}
