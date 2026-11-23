//! Определение позиции игрока на карте HoYoLAB по изображению миникарты.

pub mod coords;
pub mod global;
pub mod index;
pub mod minimap;
pub mod tiles;

pub use coords::Frame;
pub use global::{Fix, Locator};
pub use index::FeatureIndex;
pub use tiles::TileStore;
