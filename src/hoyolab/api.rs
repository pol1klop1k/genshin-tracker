//! Клиент неофициального API интерактивной карты HoYoLAB.
//!
//! Публичная (static) часть не требует авторизации: геометрия карты, дерево
//! категорий, точки и тайлы. Авторизованная часть (отметки пользователя)
//! добавляется на этапе MVP.

use std::io::Read;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::de::DeserializeOwned;
use serde::Deserialize;

pub const STATIC_ROOT: &str = "https://sg-public-api-static.hoyolab.com/common/map_user/ys_obc";
pub const STATIC_BASE: &str = "https://sg-public-api-static.hoyolab.com/common/map_user/ys_obc/v1/map";
pub const TILE_BASE: &str = "https://act-webstatic.hoyoverse.com/map_manage/map";
pub const APP_SN: &str = "ys_obc";
/// Сторона тайла карты в пикселях (Leaflet GridLayer на сайте).
pub const TILE_SIZE: u32 = 256;

#[derive(Debug, Deserialize)]
struct Envelope<T> {
    retcode: i64,
    message: String,
    data: Option<T>,
}

/// Разбирает стандартную обёртку `{retcode, message, data}`.
pub fn parse_envelope<T: DeserializeOwned>(body: &str) -> Result<T> {
    let env: Envelope<T> = serde_json::from_str(body).context("ответ API не похож на JSON-обёртку HoYoLAB")?;
    if env.retcode != 0 {
        bail!("API HoYoLAB вернул retcode={} ({})", env.retcode, env.message);
    }
    env.data.context("API HoYoLAB вернул retcode=0 без data")
}

/// Геометрия карты из `info.detail_v2`.
///
/// Координаты точек (`x_pos`, `y_pos`) связаны с пикселями полной карты
/// (zoom 0) как `pixel = pos + origin`.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct MapGeometry {
    #[serde(skip)]
    pub map_id: u32,
    pub total_size: [u32; 2],
    pub padding: [i64; 2],
    pub origin: [i64; 2],
    pub map_version: String,
    pub min_zoom: i32,
    pub max_zoom: i32,
}

#[derive(Debug, Deserialize)]
struct InfoData {
    info: InfoRaw,
}

#[derive(Debug, Deserialize)]
struct InfoRaw {
    id: u32,
    detail_v2: MapGeometry,
}

/// Узел дерева категорий (группа или конечная категория точек).
#[derive(Debug, Clone, Deserialize)]
pub struct Label {
    pub id: u32,
    pub name: String,
    /// URL значка категории (PNG с прозрачностью).
    #[serde(default)]
    pub icon: String,
    pub parent_id: u32,
    #[serde(default)]
    pub point_count: u32,
    #[serde(default)]
    pub children: Vec<Label>,
}

#[derive(Debug, Deserialize)]
struct LabelTreeData {
    tree: Vec<Label>,
}

/// Точка на карте.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct Point {
    pub id: u64,
    pub label_id: u32,
    pub x_pos: f64,
    pub y_pos: f64,
    #[serde(default)]
    pub area_id: u32,
    #[serde(default)]
    pub z_level: i32,
}

#[derive(Debug, Deserialize)]
struct PointListData {
    point_list: Vec<Point>,
}

/// Многоуровневая локация (подземелье, многоэтажный город) с этажами.
#[derive(Debug, Clone, Deserialize)]
pub struct PointGroup {
    pub id: u32,
    #[serde(default)]
    pub g_floor_name: String,
    #[serde(default)]
    pub floors: Vec<Floor>,
}

/// Этаж многоуровневой локации: собственная картинка карты и свои точки.
#[derive(Debug, Clone, Deserialize)]
pub struct Floor {
    pub id: u32,
    pub floor_name: String,
    pub overlay: Option<Overlay>,
    #[serde(default)]
    pub point_ids: Vec<u64>,
}

/// Картинка этажа и её привязка: углы `(l_x, l_y)`–`(r_x, r_y)` в координатах точек.
#[derive(Debug, Clone, Deserialize)]
pub struct Overlay {
    pub url: String,
    pub l_x: f64,
    pub l_y: f64,
    pub r_x: f64,
    pub r_y: f64,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Deserialize)]
struct PointGroupData {
    list: Vec<PointGroup>,
}

pub fn parse_point_groups(body: &str) -> Result<Vec<PointGroup>> {
    Ok(parse_envelope::<PointGroupData>(body)?.list)
}

pub fn parse_map_info(body: &str) -> Result<MapGeometry> {
    let data: InfoData = parse_envelope(body)?;
    let mut geom = data.info.detail_v2;
    geom.map_id = data.info.id;
    Ok(geom)
}

pub fn parse_label_tree(body: &str) -> Result<Vec<Label>> {
    Ok(parse_envelope::<LabelTreeData>(body)?.tree)
}

pub fn parse_point_list(body: &str) -> Result<Vec<Point>> {
    Ok(parse_envelope::<PointListData>(body)?.point_list)
}

/// Суффикс уровня зума в имени тайла: `N2` для z=-2, `P0` для z=0.
pub fn zoom_suffix(zoom: i32) -> String {
    format!("{}{}", if zoom < 0 { 'N' } else { 'P' }, zoom.unsigned_abs())
}

pub fn tile_url(map_id: u32, map_version: &str, x: u32, y: u32, zoom: i32) -> String {
    format!("{TILE_BASE}/{map_id}/{map_version}/{x}_{y}_{}.png", zoom_suffix(zoom))
}

pub struct Client {
    agent: ureq::Agent,
    lang: String,
}

/// Публичные эндпоинты карты.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Endpoint {
    Info,
    LabelTree,
    PointList,
    PointGroup,
}

impl Endpoint {
    pub fn path(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::LabelTree => "label/tree",
            Self::PointList => "point/list",
            Self::PointGroup => "v2/map/point_group",
        }
    }

    /// Имя файла кеша.
    pub fn cache_name(self) -> &'static str {
        match self {
            Self::Info => "info.json",
            Self::LabelTree => "label_tree.json",
            Self::PointList => "point_list.json",
            Self::PointGroup => "point_group.json",
        }
    }
}

impl Client {
    pub fn new(lang: impl Into<String>) -> Self {
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(10))
            // Таймаут бездействия, а не на весь запрос: список точек (10+ МБ) и большие
            // картинки этажей на медленном канале качаются дольше минуты.
            .timeout_read(Duration::from_secs(30))
            .timeout_write(Duration::from_secs(30))
            .user_agent(concat!("genshin-tracker/", env!("CARGO_PKG_VERSION")))
            .build();
        Self { agent, lang: lang.into() }
    }

    fn get_static(&self, path: &str, map_id: u32) -> Result<String> {
        self.get_json_text(&format!("{STATIC_BASE}/{path}"), path, map_id)
    }

    fn get_json_text(&self, url: &str, path: &str, map_id: u32) -> Result<String> {
        let resp = self
            .agent
            .get(url)
            .query("map_id", &map_id.to_string())
            .query("app_sn", APP_SN)
            .query("lang", &self.lang)
            .call()
            .with_context(|| format!("запрос {path} (map_id={map_id})"))?;
        // into_string() ограничен 10 МБ, а список точек Тейвата больше.
        let mut body = String::new();
        resp.into_reader()
            .take(256 * 1024 * 1024)
            .read_to_string(&mut body)
            .with_context(|| format!("чтение ответа {path}"))?;
        Ok(body)
    }

    /// Сырой ответ публичного эндпоинта — для кеширования на диске.
    pub fn body(&self, ep: Endpoint, map_id: u32) -> Result<String> {
        match ep {
            Endpoint::PointGroup => self.get_json_text(&format!("{STATIC_ROOT}/{}", ep.path()), ep.path(), map_id),
            _ => self.get_static(ep.path(), map_id),
        }
    }

    pub fn map_info(&self, map_id: u32) -> Result<MapGeometry> {
        parse_map_info(&self.body(Endpoint::Info, map_id)?)
    }

    pub fn label_tree(&self, map_id: u32) -> Result<Vec<Label>> {
        parse_label_tree(&self.body(Endpoint::LabelTree, map_id)?)
    }

    pub fn point_list(&self, map_id: u32) -> Result<Vec<Point>> {
        parse_point_list(&self.body(Endpoint::PointList, map_id)?)
    }

    pub fn point_groups(&self, map_id: u32) -> Result<Vec<PointGroup>> {
        parse_point_groups(&self.body(Endpoint::PointGroup, map_id)?)
    }

    /// Скачивает файл целиком (картинки этажей).
    pub fn download(&self, url: &str) -> Result<Vec<u8>> {
        let resp = self.agent.get(url).call().with_context(|| format!("загрузка {url}"))?;
        let mut buf = Vec::with_capacity(256 * 1024);
        resp.into_reader().take(64 * 1024 * 1024).read_to_end(&mut buf)?;
        Ok(buf)
    }

    /// Скачивает PNG тайла. `Ok(None)` — тайла нет (за пределами карты).
    pub fn tile_png(&self, geom: &MapGeometry, x: u32, y: u32, zoom: i32) -> Result<Option<Vec<u8>>> {
        let url = tile_url(geom.map_id, &geom.map_version, x, y, zoom);
        match self.agent.get(&url).call() {
            Ok(resp) => {
                let mut buf = Vec::with_capacity(64 * 1024);
                resp.into_reader().take(16 * 1024 * 1024).read_to_end(&mut buf)?;
                Ok(Some(buf))
            }
            Err(ureq::Error::Status(403 | 404, _)) => Ok(None),
            Err(e) => Err(e).with_context(|| format!("загрузка тайла {url}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> String {
        std::fs::read_to_string(format!("{}/tests/fixtures/api/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap()
    }

    #[test]
    fn parses_map_info_v2() {
        let g = parse_map_info(&fixture("info.json")).unwrap();
        assert_eq!(g.map_id, 2);
        assert_eq!(g.total_size, [36864, 32768]);
        assert_eq!(g.origin, [24207, 16411]);
        assert_eq!((g.min_zoom, g.max_zoom), (-4, 0));
        assert!(!g.map_version.is_empty());
    }

    #[test]
    fn parses_label_tree() {
        let tree = parse_label_tree(&fixture("label_tree.json")).unwrap();
        let chests = tree.iter().find(|g| g.id == 13).expect("группа «Сокровища»");
        assert!(chests.children.iter().any(|c| c.id == 17 && c.parent_id == 13));
    }

    #[test]
    fn parses_point_list() {
        let pts = parse_point_list(&fixture("point_list.json")).unwrap();
        assert_eq!(pts.len(), 5);
        assert_eq!(pts[0].id, 107746);
        assert_eq!(pts[0].x_pos, -4710.125);
    }

    #[test]
    fn parses_point_groups() {
        let groups = parse_point_groups(&fixture("point_group.json")).unwrap();
        let floor = groups.iter().flat_map(|g| &g.floors).find(|f| f.id == 349).expect("этаж Новокитежграда");
        let o = floor.overlay.as_ref().unwrap();
        assert_eq!((o.width, o.height), (1480, 1388));
        assert!(((o.r_x - o.l_x) - o.width as f64).abs() < 1.0, "1 px картинки = 1 единица координат");
        assert!(!floor.point_ids.is_empty());
    }

    #[test]
    fn non_zero_retcode_is_error() {
        let err = parse_envelope::<serde_json::Value>(r#"{"retcode":-100,"message":"not login","data":null}"#).unwrap_err();
        assert!(err.to_string().contains("-100"));
    }

    #[test]
    fn tile_url_format() {
        assert_eq!(zoom_suffix(-2), "N2");
        assert_eq!(zoom_suffix(0), "P0");
        assert_eq!(
            tile_url(2, "abc", 18, 16, -2),
            "https://act-webstatic.hoyoverse.com/map_manage/map/2/abc/18_16_N2.png"
        );
    }
}
