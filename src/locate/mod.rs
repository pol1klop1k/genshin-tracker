//! Определение позиции игрока на карте HoYoLAB по изображению миникарты.
//!
//! Игрок нажимает хоткей у собираемого объекта, поэтому позиция ищется среди
//! окрестностей неотмеченных точек включённых категорий (`search`).

pub mod candidates;
pub mod categories;
pub mod coords;
pub mod layers;
pub mod minimap;
pub mod prepare;
pub mod raster;
pub mod search;
pub mod tiles;

pub use candidates::Candidate;
pub use categories::Category;
pub use coords::Frame;
pub use layers::LayerStore;
pub use raster::Raster;
pub use search::{Fix, Nearby, Prepared, SearchParams, Searcher};
pub use tiles::TileStore;
