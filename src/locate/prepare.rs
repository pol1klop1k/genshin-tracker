//! Подготовка растра поиска: докачка тайлов z0 и картинок этажей вокруг
//! кандидатов, сборка и кеширование на диске.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::Result;

use super::candidates::Candidate;
use super::coords::Frame;
use super::layers::{LayerStore, SURFACE};
use super::raster::{needed_tiles, Raster};
use super::search::SearchParams;
use super::tiles::TileStore;
use crate::hoyolab::{Client, MapGeometry};

/// Наибольшая сторона шаблона миникарты в map px с запасом на округление.
pub const TEMPLATE_SIDE_MAX: f64 = super::search::TEMPLATE_MAX_UNITS + 5.0;

pub fn raster_path(root: &Path, geom: &MapGeometry) -> PathBuf {
    root.join("search").join(format!("{}_{}.ras", geom.map_id, geom.map_version))
}

pub fn tile_store(root: &Path, geom: &MapGeometry) -> TileStore {
    TileStore::new(&root.join("tiles"), geom.clone(), 0)
}

pub fn wanted_tiles(cands: &[Candidate], frame: &Frame) -> HashSet<(i32, i32)> {
    let margin = SearchParams::default().margin;
    needed_tiles(cands, frame, |c| TEMPLATE_SIDE_MAX + 2.0 * (c.reach + margin))
}

#[derive(Debug, Default, Clone, Copy)]
pub struct PrepareStats {
    pub rebuilt: bool,
    pub tiles_downloaded: usize,
    pub floors_downloaded: usize,
}

/// Загружает растр с диска; если в нём не хватает тайлов или этажей для
/// текущих кандидатов (появились новые точки или регион), докачивает и пересобирает.
pub fn ensure_raster(
    client: &Client,
    root: &Path,
    geom: &MapGeometry,
    cands: &[Candidate],
    layers: &LayerStore,
    threads: usize,
    progress: impl Fn(&str) + Sync,
) -> Result<(Raster, PrepareStats)> {
    let frame = Frame::from_geometry(geom);
    let tiles = tile_store(root, geom);
    let path = raster_path(root, geom);
    let need = wanted_tiles(cands, &frame);
    let floor_ids: HashSet<u32> = cands.iter().map(|c| c.floor).filter(|&f| f != SURFACE).collect();

    if path.exists() {
        if let Ok(r) = Raster::load(&path) {
            let tiles_ok = need.iter().all(|&t| r.has_tile(t) || t.0 < 0 || t.1 < 0 || tiles.is_known_empty(t.0 as u32, t.1 as u32));
            let floors_ok = floor_ids.iter().all(|&f| r.floor(f).is_some() || layers.floor(f).is_none());
            if tiles_ok && floors_ok {
                return Ok((r, PrepareStats::default()));
            }
        }
    }

    progress("скачиваю фрагменты карты");
    let wanted: Vec<(u32, u32)> = need.iter().filter(|t| t.0 >= 0 && t.1 >= 0).map(|t| (t.0 as u32, t.1 as u32)).collect();
    let st = tiles.fetch(client, &wanted, threads, |done, total| {
        if done == total || done % 250 == 0 {
            progress(&format!("фрагменты карты: {done}/{total}"));
        }
    })?;
    let floors_downloaded = layers.fetch_all(client, threads)?;
    progress("собираю данные для поиска");
    let raster = Raster::build(&need, &tiles, layers, &floor_ids)?;
    raster.save(&path)?;
    Ok((raster, PrepareStats { rebuilt: true, tiles_downloaded: st.downloaded, floors_downloaded }))
}
