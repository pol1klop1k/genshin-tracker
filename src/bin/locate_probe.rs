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
        /// Порог корреляции (по умолчанию — как в приложении).
        #[arg(long)]
        accept: Option<f64>,
        /// Запас уникальности (по умолчанию — как в приложении).
        #[arg(long)]
        margin: Option<f64>,
    },
    /// Загрузить данные так же, как приложение (config.toml, кеш API, растр).
    AppData {
        /// Принудительно перечитать ответы API.
        #[arg(long)]
        refresh: bool,
    },
    /// Нарисовать варианты плашки в PNG (для проверки внешнего вида без игры).
    OverlayPreview {
        /// Точка для фрагмента карты (id точки HoYoLAB).
        #[arg(long, default_value_t = 106246)]
        point: u64,
        #[arg(long, default_value_t = 1.0)]
        scale: f64,
        #[arg(long, default_value = "debug/overlay")]
        out: PathBuf,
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
        /// Прямоугольник миникарты в кадре: x,y,w,h (например, для фото экрана).
        #[arg(long, value_parser = parse_rect)]
        rect: Option<Rect>,
        /// Высокочастотный фильтр с таким sigma (единицы карты); 0 — без фильтра.
        #[arg(long, default_value_t = 0.0)]
        highpass: f64,
        /// Маскировать значки и стрелку игрока в шаблоне.
        #[arg(long)]
        mask: bool,
        /// Сторона шаблона как доля стороны миникарты.
        #[arg(long, default_value_t = 0.6)]
        frac: f64,
        /// Что сравнивать: gray, color, grad.
        #[arg(long, default_value = "gray")]
        mode: String,
        /// Истинная позиция x,y: показать, каким по счёту оказалось место рядом с ней.
        #[arg(long, value_delimiter = ',', allow_hyphen_values = true)]
        truth: Option<Vec<f64>>,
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
        Cmd::Locate { files, prior, chain, rect, ratio_1440, accept, margin } => {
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
            let mut params = SearchParams { ratio_1440, ..Default::default() };
            if let Some(a) = accept {
                params.accept = a;
            }
            if let Some(m) = margin {
                params.unique_margin = m;
            }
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
        Cmd::OverlayPreview { point, scale, out } => {
            use genshin_tracker::app::{icons::IconStore, overlay, snippet, tray::Kind};
            std::fs::create_dir_all(&out)?;
            let tree = client.label_tree(geom.map_id)?;
            let names: HashMap<u32, String> = tree.iter().flat_map(|g| g.children.iter()).map(|l| (l.id, l.name.clone())).collect();
            let groups = client.point_groups(geom.map_id)?;
            let points = client.point_list(geom.map_id)?;
            let p = points.iter().find(|p| p.id == point).context("точка не найдена")?;
            let icons = IconStore::new(root.join("icons"), &tree);
            icons.fetch(&client, &[p.label_id], 2)?;
            let icon = icons.load(p.label_id);
            let layers = LayerStore::new(&root.join("floors"), geom.map_id, &groups);
            let spec = snippet::SnippetSpec {
                point: [p.x_pos, p.y_pos],
                floor: SURFACE,
                player: [p.x_pos + 4.0, p.y_pos + 2.0],
                icon: icon.as_ref(),
                size: overlay::image_size(scale),
                width_units: 230.0,
                ui_scale: scale,
            };
            let img = snippet::render(&tiles, &layers, &frame, &spec)?;
            let name = names.get(&p.label_id).cloned().unwrap_or_default();
            let cases = [
                ("success", Kind::Success, format!("Отмечено: {name}"), "3 ед. от вас · рядом ещё 1".to_string(), Some(img)),
                ("warning", Kind::Warning, "Позиция не определена".into(), "Рядом нет неотмеченных точек".into(), None),
                ("error", Kind::Error, "HoYoLAB".into(), "HoYoLAB не принял cookie: обновите их через меню".into(), None),
                ("info", Kind::Info, "genshin-tracker запущен".into(), "F8 — отметить, Shift+F8 — отменить".into(), None),
            ];
            for (file, kind, title, text, image) in cases {
                let panel = overlay::render_panel(&overlay::PanelSpec { kind, title, text, image }, scale, 4.0)?;
                for (bg_name, bg) in [("dark", (0x2B, 0x3A, 0x55)), ("light", (0xD8, 0xE4, 0xEE))] {
                    let path = out.join(format!("{file}_{bg_name}.png"));
                    overlay::save_png(&panel, &path, bg)?;
                }
                println!("{file}: {}x{}", panel.w, panel.h);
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
        Cmd::Diag { file, area, ratios, rect, highpass, mask, frac, mode, truth } => {
            let &[l_x, l_y, r_x, r_y] = area.as_slice() else { bail!("--area ожидает l_x,l_y,r_x,r_y") };
            let opts = DiagOpts { hp: highpass, use_mask: mask, frac, mode, truth: truth.and_then(|t| (t.len() == 2).then(|| [t[0], t[1]])) };
            diag(&tiles, &frame, &file, [l_x, l_y, r_x, r_y], &ratios, rect, &opts)?;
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
    let fix = searcher.search(&mm, img.rows(), prior, None, &HashSet::new())?;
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
        "{stem}: ({:.0}, {:.0}) {floor} score={:.2} (другое место {:.2}) масштаб={:.3} {} поиск, {} проверок [{ms} мс] → {}",
        fix.player[0],
        fix.player[1],
        fix.score,
        fix.second,
        fix.ratio_1440,
        if fix.global { "глобальный" } else { "локальный" },
        fix.scanned,
        if near.is_empty() { "рядом нет точек".to_string() } else { near.join("; ") }
    );
    Ok(Some(fix.player))
}

pub struct DiagOpts {
    hp: f64,
    use_mask: bool,
    frac: f64,
    mode: String,
    truth: Option<[f64; 2]>,
}

/// Подготовка картинки к сравнению по режиму: серый, цвет (BGR) или градиент.
fn diag_prepare(img: &Mat, mode: &str, hp: f64) -> Result<Mat> {
    let base = match mode {
        "color" => img.try_clone()?,
        _ => minimap::to_gray(img)?,
    };
    let base = if mode == "grad" {
        let mut f = Mat::default();
        base.convert_to(&mut f, opencv::core::CV_32F, 1.0, 0.0)?;
        let (mut gx, mut gy, mut mag) = (Mat::default(), Mat::default(), Mat::default());
        imgproc::sobel_def(&f, &mut gx, opencv::core::CV_32F, 1, 0)?;
        imgproc::sobel_def(&f, &mut gy, opencv::core::CV_32F, 0, 1)?;
        opencv::core::magnitude(&gx, &gy, &mut mag)?;
        mag
    } else {
        base
    };
    if hp > 0.0 {
        genshin_tracker::locate::search::highpass(&base, hp)
    } else {
        Ok(base)
    }
}

/// Полный перебор масштабов шаблона в прямоугольнике поверхности: отделяет
/// «нет на карте» от «не тот масштаб» и сравнивает способы сопоставления.
#[allow(clippy::too_many_arguments)]
fn diag(tiles: &TileStore, frame: &Frame, file: &Path, area: [f64; 4], ratios: &[f64], rect: Option<Rect>, o: &DiagOpts) -> Result<()> {
    let img = decode_file(file, imgcodecs::IMREAD_COLOR)?;
    let color = minimap::extract_color(&img, rect)?;
    let side = (color.cols().min(color.rows()) as f64 * o.frac) as i32;
    let sq = Rect::new((color.cols() - side) / 2, (color.rows() - side) / 2, side, side);
    let tpl_src = Mat::roi(&color, sq)?.try_clone()?;
    let tmask = minimap::icon_mask(&tpl_src)?;
    let k = zoom_factor(tiles.zoom);
    let a = map_px_to_zoom_px(frame.pos_to_map_px([area[0], area[1]]), tiles.zoom);
    let b = map_px_to_zoom_px(frame.pos_to_map_px([area[2], area[3]]), tiles.zoom);
    let (w, h) = ((b[0] - a[0]) as i32, (b[1] - a[1]) as i32);
    let target_src = if o.mode == "color" { tiles.crop_color(a[0] as i32, a[1] as i32, w, h)? } else { tiles.crop(a[0] as i32, a[1] as i32, w, h)? };
    let target = diag_prepare(&target_src, &o.mode, o.hp)?;
    let mut results = Vec::new();
    for &r in ratios {
        let ts = (side as f64 * r * k).round() as i32;
        if ts < 16 || ts >= target.cols() || ts >= target.rows() {
            continue;
        }
        let mut t = Mat::default();
        imgproc::resize(&tpl_src, &mut t, Size::new(ts, ts), 0.0, 0.0, imgproc::INTER_AREA)?;
        let t = diag_prepare(&t, &o.mode, o.hp)?;
        let mut res = Mat::default();
        if o.use_mask {
            let mut m = Mat::default();
            imgproc::resize(&tmask, &mut m, Size::new(ts, ts), 0.0, 0.0, imgproc::INTER_NEAREST)?;
            imgproc::match_template(&target, &t, &mut res, imgproc::TM_CCOEFF_NORMED, &m)?;
            opencv::core::patch_na_ns(&mut res, 0.0)?;
            let mut clean = Mat::default();
            imgproc::threshold(&res, &mut clean, 1.0001, 0.0, imgproc::THRESH_TOZERO_INV)?;
            res = clean;
        } else {
            imgproc::match_template_def(&target, &t, &mut res, imgproc::TM_CCOEFF_NORMED)?;
        }
        // Лучшее место в целом и лучшее рядом с истинной позицией (если задана).
        let mut max_v = 0.0;
        let mut max_l = Point::default();
        opencv::core::min_max_loc(&res, None, Some(&mut max_v), None, Some(&mut max_l), &opencv::core::no_array())?;
        let pos = [area[0] + (max_l.x as f64 + ts as f64 / 2.0) / k, area[1] + (max_l.y as f64 + ts as f64 / 2.0) / k];
        let near = match o.truth {
            Some(tr) => {
                let cx = ((tr[0] - area[0]) * k - ts as f64 / 2.0) as i32;
                let cy = ((tr[1] - area[1]) * k - ts as f64 / 2.0) as i32;
                let rad = 20;
                let roi = Rect::new((cx - rad).max(0), (cy - rad).max(0), 2 * rad, 2 * rad) & Rect::new(0, 0, res.cols(), res.rows());
                let mut v = 0.0;
                opencv::core::min_max_loc(&Mat::roi(&res, roi)?, None, Some(&mut v), None, None, &opencv::core::no_array())?;
                // Лучшее вдали от истины (дальше 60 единиц).
                let mut far = res.try_clone()?;
                let excl = Rect::new(cx - 60, cy - 60, 120, 120) & Rect::new(0, 0, res.cols(), res.rows());
                Mat::roi_mut(&mut far, excl)?.set_to_def(&opencv::core::Scalar::all(-1.0))?;
                let mut fv = 0.0;
                opencv::core::min_max_loc(&far, None, Some(&mut fv), None, None, &opencv::core::no_array())?;
                format!("  истина {v:.3}, лучшее вдали {fv:.3}, отрыв {:+.3}", v - fv)
            }
            None => String::new(),
        };
        results.push((max_v, r, pos, near));
    }
    results.sort_by(|a, b| b.0.total_cmp(&a.0));
    for (score, r, pos, near) in results {
        println!("{score:.3}  r={r:<5} pos=({:.0}, {:.0}){near}", pos[0], pos[1]);
    }
    Ok(())
}
