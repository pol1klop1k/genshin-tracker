//! Картинки этажей многоуровневых локаций (`v2/map/point_group`).
//!
//! В многоуровневой локации игра показывает на миникарте карту этажа, а не
//! поверхность, поэтому этажи индексируются вместе с тайлами поверхности.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use anyhow::{Context, Result};
use opencv::core::{Mat, Vector};
use opencv::imgcodecs;
use opencv::prelude::*;

use crate::hoyolab::api::{Overlay, PointGroup};
use crate::hoyolab::Client;

/// Тег слоя поверхности в индексе; этажи помечаются своим `floor.id`.
pub const SURFACE: u32 = 0;

#[derive(Debug, Clone)]
pub struct FloorImage {
    pub id: u32,
    /// «Локация / этаж» для логов и уведомлений.
    pub name: String,
    pub overlay: Overlay,
}

#[derive(Clone)]
pub struct LayerStore {
    pub floors: Vec<FloorImage>,
    dir: PathBuf,
}

impl LayerStore {
    pub fn new(root: &Path, map_id: u32, groups: &[PointGroup]) -> Self {
        let floors = groups
            .iter()
            .flat_map(|g| {
                // id 0 занят тегом поверхности (`SURFACE`).
                g.floors.iter().filter(|f| f.id != SURFACE).filter_map(move |f| {
                    let overlay = f.overlay.clone()?;
                    let name = if g.g_floor_name.is_empty() || f.floor_name.starts_with(&g.g_floor_name) {
                        f.floor_name.clone()
                    } else {
                        format!("{} / {}", g.g_floor_name, f.floor_name)
                    };
                    Some(FloorImage { id: f.id, name, overlay })
                })
            })
            .collect();
        Self { floors, dir: root.join(map_id.to_string()) }
    }

    pub fn floor(&self, id: u32) -> Option<&FloorImage> {
        if id == SURFACE {
            return None;
        }
        self.floors.iter().find(|f| f.id == id)
    }

    /// Имя файла берём из URL: при обновлении картинки HoYoLAB выдаёт новый URL,
    /// и старый кеш просто перестаёт использоваться.
    fn path(&self, f: &FloorImage) -> PathBuf {
        let name = f.overlay.url.rsplit('/').next().unwrap_or("overlay.png");
        self.dir.join(format!("{}_{name}", f.id))
    }

    pub fn fetch_all(&self, client: &Client, threads: usize) -> Result<usize> {
        fs::create_dir_all(&self.dir).with_context(|| format!("создание {}", self.dir.display()))?;
        let next = AtomicUsize::new(0);
        let downloaded = AtomicUsize::new(0);
        let first_err: Mutex<Option<anyhow::Error>> = Mutex::new(None);
        std::thread::scope(|s| {
            for _ in 0..threads.max(1) {
                s.spawn(|| loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(f) = self.floors.get(i) else { break };
                    if first_err.lock().unwrap().is_some() {
                        break;
                    }
                    let path = self.path(f);
                    if path.exists() {
                        continue;
                    }
                    let res = client.download(&f.overlay.url).and_then(|bytes| {
                        let tmp = path.with_extension("part");
                        fs::write(&tmp, bytes)?;
                        fs::rename(&tmp, &path)?;
                        Ok(())
                    });
                    match res {
                        Ok(()) => {
                            downloaded.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(e) => {
                            first_err.lock().unwrap().get_or_insert(e);
                        }
                    }
                });
            }
        });
        if let Some(e) = first_err.into_inner().unwrap() {
            return Err(e);
        }
        Ok(downloaded.into_inner())
    }

    /// Картинка этажа как есть (обычно BGRA). `None` — не скачана.
    pub fn load(&self, f: &FloorImage) -> Result<Option<Mat>> {
        let path = self.path(f);
        if !path.exists() {
            return Ok(None);
        }
        let img = decode_file(&path, imgcodecs::IMREAD_UNCHANGED)?;
        Ok((!img.empty()).then_some(img))
    }
}

/// Чтение картинки через байты: `imread` не открывает пути с не-ASCII символами на Windows.
pub fn decode_file(path: &Path, flags: i32) -> Result<Mat> {
    let bytes = fs::read(path).with_context(|| format!("чтение {}", path.display()))?;
    Ok(imgcodecs::imdecode(&Vector::<u8>::from_slice(&bytes), flags)?)
}
