//! Данные карты для приложения: ответы API с дневным кешем на диске,
//! кандидаты по настройкам и готовый `Searcher`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};

use super::config::{categories_reference, Config};
use crate::hoyolab::api::{parse_label_tree, parse_map_info, parse_point_groups, parse_point_list, Endpoint};
use crate::hoyolab::{Client, MapGeometry};
use crate::locate::prepare::{ensure_raster, tile_store};
use super::icons::IconStore;
use crate::locate::{candidates, Frame, LayerStore, SearchParams, Searcher, TileStore};
use crate::log;

/// Карта Тейвата; подземные локации — этажи внутри неё.
pub const MAP_ID: u32 = 2;
/// Как часто перечитывать точки и категории с HoYoLAB.
const API_TTL: Duration = Duration::from_secs(24 * 3600);

pub struct MapData {
    pub geom: MapGeometry,
    pub frame: Frame,
    /// Названия всех категорий по id (для уведомлений).
    pub names: HashMap<u32, String>,
    /// Координаты всех точек карты, любых категорий: по ним отметка, сделанная
    /// на сайте или в приложении HoYoLAB, подсказывает, где искать игрока.
    pub positions: HashMap<u64, [f64; 2]>,
    pub searcher: Searcher,
    /// Для фрагмента карты на плашке: цветные тайлы, этажи и значки категорий.
    pub tiles: TileStore,
    pub layers: LayerStore,
    pub icons: IconStore,
}

pub struct Paths {
    /// `%LOCALAPPDATA%\genshin-tracker`: тайлы, растр, кеш API, лог.
    pub cache: PathBuf,
    /// `%APPDATA%\genshin-tracker`: конфиг, cookie, справочник категорий.
    pub config: PathBuf,
}

impl Paths {
    pub fn detect() -> Result<Self> {
        Ok(Self {
            cache: dirs::cache_dir().context("не найден %LOCALAPPDATA%")?.join("genshin-tracker"),
            config: dirs::config_dir().context("не найден %APPDATA%")?.join("genshin-tracker"),
        })
    }

    pub fn config_file(&self) -> PathBuf {
        self.config.join("config.toml")
    }

    pub fn cookie_file(&self) -> PathBuf {
        self.config.join("cookie.bin")
    }

    pub fn log_file(&self) -> PathBuf {
        self.cache.join("genshin-tracker.log")
    }

    /// Профиль браузера окна карты (в нём сессия входа в HoYoLAB).
    pub fn browser_profile(&self) -> PathBuf {
        self.cache.join("browser")
    }
}

/// Ответ эндпоинта: из кеша, если он моложе суток, иначе с сервера;
/// при недоступности сервера — устаревший кеш.
fn cached_body(client: &Client, dir: &Path, ep: Endpoint, refresh: bool) -> Result<String> {
    let path = dir.join(ep.cache_name());
    let fresh = std::fs::metadata(&path)
        .and_then(|m| m.modified())
        .map(|t| SystemTime::now().duration_since(t).unwrap_or_default() < API_TTL)
        .unwrap_or(false);
    if fresh && !refresh {
        return Ok(std::fs::read_to_string(&path)?);
    }
    match client.body(ep, MAP_ID) {
        Ok(body) => {
            std::fs::create_dir_all(dir)?;
            let tmp = path.with_extension("part");
            std::fs::write(&tmp, &body)?;
            std::fs::rename(&tmp, &path)?;
            Ok(body)
        }
        Err(e) if path.exists() => {
            log!("{}: сервер недоступен ({e:#}), беру кеш", ep.path());
            Ok(std::fs::read_to_string(&path)?)
        }
        Err(e) => Err(e),
    }
}

pub fn load(paths: &Paths, cfg: &Config, refresh: bool, progress: impl Fn(&str) + Sync) -> Result<MapData> {
    let client = Client::new(cfg.lang.clone());
    let api_dir = paths.cache.join("api").join(MAP_ID.to_string()).join(&cfg.lang);
    let geom = {
        let mut g = parse_map_info(&cached_body(&client, &api_dir, Endpoint::Info, refresh)?)?;
        g.map_id = MAP_ID;
        g
    };
    let tree = parse_label_tree(&cached_body(&client, &api_dir, Endpoint::LabelTree, refresh)?)?;
    let groups = parse_point_groups(&cached_body(&client, &api_dir, Endpoint::PointGroup, refresh)?)?;
    let cats = cfg.categories(&tree);
    let (cands, positions) = {
        let points = parse_point_list(&cached_body(&client, &api_dir, Endpoint::PointList, refresh)?)?;
        let _ = std::fs::write(paths.config.join("categories.txt"), categories_reference(&tree, &cats));
        let positions = points.iter().map(|p| (p.id, [p.x_pos, p.y_pos])).collect();
        (candidates::select(&points, &cats, &groups), positions)
    };
    let names = tree.iter().flat_map(|g| g.children.iter()).map(|l| (l.id, l.name.clone())).collect();

    let layers = LayerStore::new(&paths.cache.join("floors"), MAP_ID, &groups);
    let threads = 8;
    let (raster, st) = ensure_raster(&client, &paths.cache, &geom, &cands, &layers, threads, progress)?;
    if st.rebuilt {
        log!("растр пересобран: тайлов скачано {}, этажей {}", st.tiles_downloaded, st.floors_downloaded);
    }
    let params = SearchParams { ratio_1440: cfg.ratio_1440, ..Default::default() };
    log!("данные карты: версия {}, кандидатов {}, растр {:.1} МБ", geom.map_version, cands.len(), raster.bytes() as f64 / 1_048_576.0);
    let icons = IconStore::new(paths.cache.join("icons"), &tree);
    let labels: Vec<u32> = cats.iter().map(|c| c.label_id).collect();
    match icons.fetch(&client, &labels, threads) {
        Ok(0) => {}
        Ok(n) => log!("скачано значков категорий: {n}"),
        Err(e) => log!("значки категорий: {e:#}"),
    }
    let frame = Frame::from_geometry(&geom);
    let searcher = Searcher::new(cands, raster, frame, tile_store(&paths.cache, &geom), layers.clone(), params);
    Ok(MapData { tiles: tile_store(&paths.cache, &geom), geom, frame, names, positions, searcher, layers, icons })
}
