//! Системы координат.
//!
//! * `pos` — координаты точек API (`x_pos`, `y_pos`).
//! * `map px` — пиксели полной карты на zoom 0: `map_px = pos + origin`.
//! * `zoom px` — пиксели карты на уровне зума `z` (z <= 0): `zoom_px = map_px * 2^z`.

use crate::hoyolab::MapGeometry;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Frame {
    pub origin: [f64; 2],
}

impl Frame {
    pub fn from_geometry(g: &MapGeometry) -> Self {
        Self { origin: [g.origin[0] as f64, g.origin[1] as f64] }
    }

    pub fn pos_to_map_px(&self, pos: [f64; 2]) -> [f64; 2] {
        [pos[0] + self.origin[0], pos[1] + self.origin[1]]
    }

    pub fn map_px_to_pos(&self, px: [f64; 2]) -> [f64; 2] {
        [px[0] - self.origin[0], px[1] - self.origin[1]]
    }
}

/// Множитель zoom-уровня: 2^z.
pub fn zoom_factor(zoom: i32) -> f64 {
    2f64.powi(zoom)
}

pub fn map_px_to_zoom_px(px: [f64; 2], zoom: i32) -> [f64; 2] {
    let k = zoom_factor(zoom);
    [px[0] * k, px[1] * k]
}

pub fn zoom_px_to_map_px(px: [f64; 2], zoom: i32) -> [f64; 2] {
    let k = zoom_factor(zoom);
    [px[0] / k, px[1] / k]
}

pub fn distance(a: [f64; 2], b: [f64; 2]) -> f64 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2)).sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pos_roundtrip() {
        let f = Frame { origin: [24207.0, 16411.0] };
        let pos = [-4710.125, -7863.0];
        let px = f.pos_to_map_px(pos);
        assert_eq!(px, [19496.875, 8548.0]);
        assert_eq!(f.map_px_to_pos(px), pos);
    }

    #[test]
    fn zoom_roundtrip() {
        let px = [19496.0, 8548.0];
        let z = map_px_to_zoom_px(px, -2);
        assert_eq!(z, [4874.0, 2137.0]);
        assert_eq!(zoom_px_to_map_px(z, -2), px);
        assert_eq!(map_px_to_zoom_px(px, 0), px);
    }

    #[test]
    fn distance_basic() {
        assert_eq!(distance([0.0, 0.0], [3.0, 4.0]), 5.0);
    }
}
