//! `config.toml` в `%APPDATA%\genshin-tracker`. При первом запуске создаётся
//! файл с настройками по умолчанию и комментариями.

use std::collections::HashMap;
use std::path::Path;

use anyhow::{bail, Context, Result};
use serde::Deserialize;

use crate::hoyolab::marks::DEFAULT_MAP_VERSION_HEADER;
use crate::locate::categories::{default_categories, Category};
use crate::hoyolab::Label;

pub const DEFAULT_TEXT: &str = r#"# Настройки genshin-tracker. После изменения перезапустите приложение.

# Горячие клавиши: F1–F24, A–Z, 0–9, а также модификаторы Ctrl, Alt, Shift, Win через «+».
# Клавиша перехватывается глобально, поэтому выбирайте ту, что не занята в игре.
hotkey_mark = "F8"
hotkey_undo = "Shift+F8"

# Звук при отметке и при ошибке (уведомления Windows в полноэкранной игре часто скрыты).
sound = true

# Через сколько минут без нажатий выгружать данные карты из памяти.
idle_unload_minutes = 15

# Калибровка масштаба миникарты: единиц карты на пиксель миникарты при высоте кадра 1440.
ratio_1440 = 0.415

# Прямоугольник миникарты [x, y, ширина, высота] в пикселях клиентской области окна игры.
# Закомментировано — рассчитывается от разрешения.
# minimap_rect = [83, 25, 283, 283]

# Язык названий точек и версия клиента карты для API HoYoLAB.
lang = "ru-ru"
map_version_header = "4.5"

[categories]
# По умолчанию отмечаются сундуки, ценные предметы (окулусы и пр.), все «Сокровища с загадкой»
# и тотемные испытания; задания мира не отмечаются.
# id категорий — в файле categories.txt рядом с этим конфигом.
# Выключить категории по id:
disabled = []

# Включить дополнительные категории: "id" = радиус в единицах карты.
[categories.extra]
# "52" = 30
"#;

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub hotkey_mark: String,
    pub hotkey_undo: String,
    pub sound: bool,
    pub idle_unload_minutes: u64,
    pub ratio_1440: f64,
    pub minimap_rect: Option<[i32; 4]>,
    pub lang: String,
    pub map_version_header: String,
    pub categories: CategoriesConfig,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct CategoriesConfig {
    pub disabled: Vec<u32>,
    pub extra: HashMap<String, f64>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            hotkey_mark: "F8".into(),
            hotkey_undo: "Shift+F8".into(),
            sound: true,
            idle_unload_minutes: 15,
            ratio_1440: 0.415,
            minimap_rect: None,
            lang: "ru-ru".into(),
            map_version_header: DEFAULT_MAP_VERSION_HEADER.into(),
            categories: CategoriesConfig::default(),
        }
    }
}

impl Config {
    pub fn parse(text: &str) -> Result<Self> {
        let cfg: Config = toml::from_str(text).context("ошибка в config.toml")?;
        if !(0.05..=5.0).contains(&cfg.ratio_1440) {
            bail!("ratio_1440 = {} вне разумных пределов 0.05–5", cfg.ratio_1440);
        }
        for key in cfg.categories.extra.keys() {
            key.parse::<u32>().with_context(|| format!("categories.extra: «{key}» не является id категории"))?;
        }
        Ok(cfg)
    }

    /// Читает конфиг; если файла нет — создаёт его с настройками по умолчанию.
    pub fn load_or_create(path: &Path) -> Result<Self> {
        if !path.exists() {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            std::fs::write(path, DEFAULT_TEXT).with_context(|| format!("создание {}", path.display()))?;
        }
        let text = std::fs::read_to_string(path).with_context(|| format!("чтение {}", path.display()))?;
        Self::parse(&text)
    }

    /// Категории по умолчанию с учётом `disabled` и `extra`.
    pub fn categories(&self, tree: &[Label]) -> Vec<Category> {
        let mut cats: Vec<Category> = default_categories(tree)
            .into_iter()
            .filter(|c| !self.categories.disabled.contains(&c.label_id))
            .collect();
        let names: HashMap<u32, &str> = tree.iter().flat_map(|g| g.children.iter()).map(|l| (l.id, l.name.as_str())).collect();
        for (key, &reach) in &self.categories.extra {
            let Ok(id) = key.parse::<u32>() else { continue };
            cats.retain(|c| c.label_id != id);
            cats.push(Category { label_id: id, name: names.get(&id).unwrap_or(&"?").to_string(), reach });
        }
        cats
    }
}

/// Справочник id категорий для ручной настройки.
pub fn categories_reference(tree: &[Label], enabled: &[Category]) -> String {
    let mut out = String::from("# Категории карты HoYoLAB: id, название, [x] — отмечается сейчас\n");
    for g in tree {
        out.push_str(&format!("\n## {} (группа {})\n", g.name, g.id));
        for l in &g.children {
            let on = enabled.iter().find(|c| c.label_id == l.id);
            let mark = on.map_or("[ ]".to_string(), |c| format!("[x] радиус {}", c.reach));
            out.push_str(&format!("{:>5}  {mark}  {} ({} точек)\n", l.id, l.name, l.point_count));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_text_matches_default() {
        assert_eq!(Config::parse(DEFAULT_TEXT).unwrap(), Config::default());
    }

    #[test]
    fn overrides_and_validation() {
        let cfg = Config::parse("hotkey_mark = \"Ctrl+F9\"\nminimap_rect = [1, 2, 3, 4]\n[categories]\ndisabled = [17]\n[categories.extra]\n\"52\" = 30\n").unwrap();
        assert_eq!(cfg.hotkey_mark, "Ctrl+F9");
        assert_eq!(cfg.minimap_rect, Some([1, 2, 3, 4]));
        assert!(Config::parse("ratio_1440 = 9").is_err());
        assert!(Config::parse("[categories.extra]\n\"abc\" = 1").is_err());
        assert!(Config::parse("unknown_key = 1").is_err());
    }

    #[test]
    fn categories_apply_disabled_and_extra() {
        let label = |id, name: &str| Label { id, name: name.into(), parent_id: 0, point_count: 1, children: vec![] };
        let tree = vec![
            Label { children: vec![label(17, "Обычный сундук"), label(44, "Богатый сундук")], ..label(13, "Сокровища") },
            Label { children: vec![label(52, "Задания мира")], ..label(51, "Опыт") },
        ];
        let cfg = Config::parse("[categories]\ndisabled = [44]\n[categories.extra]\n\"52\" = 30\n").unwrap();
        let cats = cfg.categories(&tree);
        assert!(cats.iter().any(|c| c.label_id == 17));
        assert!(!cats.iter().any(|c| c.label_id == 44));
        let wq = cats.iter().find(|c| c.label_id == 52).unwrap();
        assert_eq!((wq.reach, wq.name.as_str()), (30.0, "Задания мира"));
    }
}
