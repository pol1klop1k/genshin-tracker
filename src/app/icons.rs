//! Значки категорий HoYoLAB (те же, что на сайте) для плашки с картой.
//! Скачиваются один раз в `%LOCALAPPDATA%\genshin-tracker\icons`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::Result;
use opencv::core::Mat;
use opencv::imgcodecs;
use opencv::prelude::*;

use crate::hoyolab::{Client, Label};
use crate::locate::layers::decode_file;

#[derive(Clone)]
pub struct IconStore {
    dir: PathBuf,
    urls: HashMap<u32, String>,
}

impl IconStore {
    pub fn new(dir: PathBuf, tree: &[Label]) -> Self {
        let urls = tree
            .iter()
            .flat_map(|g| g.children.iter())
            .filter(|l| !l.icon.is_empty())
            .map(|l| (l.id, l.icon.clone()))
            .collect();
        Self { dir, urls }
    }

    fn path(&self, label_id: u32, url: &str) -> PathBuf {
        // Имя файла из URL: новый значок на сайте — новый файл в кеше.
        let name = url.rsplit('/').next().unwrap_or("icon.png");
        self.dir.join(format!("{label_id}_{name}"))
    }

    /// Докачивает значки перечисленных категорий; ошибки отдельных файлов не фатальны.
    pub fn fetch(&self, client: &Client, labels: &[u32], threads: usize) -> Result<usize> {
        std::fs::create_dir_all(&self.dir)?;
        let todo: Vec<(u32, &String)> = labels
            .iter()
            .filter_map(|id| self.urls.get(id).map(|u| (*id, u)))
            .filter(|(id, u)| !self.path(*id, u).exists())
            .collect();
        let next = AtomicUsize::new(0);
        let done = AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..threads.max(1) {
                s.spawn(|| loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some((id, url)) = todo.get(i) else { break };
                    if let Ok(bytes) = client.download(url) {
                        let path = self.path(*id, url);
                        let tmp = path.with_extension("part");
                        if std::fs::write(&tmp, bytes).is_ok() && std::fs::rename(&tmp, &path).is_ok() {
                            done.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                });
            }
        });
        Ok(done.into_inner())
    }

    /// Значок категории (BGRA). `None` — не скачан или не читается.
    pub fn load(&self, label_id: u32) -> Option<Mat> {
        let url = self.urls.get(&label_id)?;
        let img = decode_file(&self.path(label_id, url), imgcodecs::IMREAD_UNCHANGED).ok()?;
        (!img.empty()).then_some(img)
    }
}
