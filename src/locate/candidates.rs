//! Точки-кандидаты: неотмеченные точки включённых категорий, рядом с одной из
//! которых стоит игрок в момент нажатия хоткея.

use std::collections::HashMap;

use super::categories::{by_label, Category};
use super::layers::SURFACE;
use crate::hoyolab::api::PointGroup;
use crate::hoyolab::Point;

#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub point_id: u64,
    pub label_id: u32,
    pub pos: [f64; 2],
    /// Максимальное расстояние игрока от метки.
    pub reach: f64,
    /// `SURFACE` или id этажа, на картинке которого лежит точка.
    pub floor: u32,
}

/// Отбирает точки включённых категорий. Точки этажей (по `point_ids` этажей)
/// ищутся и по картинке своего этажа, и по поверхности: HoYoLAB относит к этажу
/// и точки, у которых игра показывает на миникарте поверхность.
pub fn select(points: &[Point], categories: &[Category], groups: &[PointGroup]) -> Vec<Candidate> {
    let cats = by_label(categories);
    let floor_of: HashMap<u64, u32> = groups
        .iter()
        .flat_map(|g| g.floors.iter())
        .filter(|f| f.id != SURFACE && f.overlay.is_some())
        .flat_map(|f| f.point_ids.iter().map(move |&p| (p, f.id)))
        .collect();
    let mut out = Vec::new();
    for p in points {
        let Some(cat) = cats.get(&p.label_id) else { continue };
        let base = Candidate { point_id: p.id, label_id: p.label_id, pos: [p.x_pos, p.y_pos], reach: cat.reach, floor: SURFACE };
        if let Some(&floor) = floor_of.get(&p.id) {
            out.push(Candidate { floor, ..base.clone() });
        }
        out.push(base);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hoyolab::api::{Floor, Overlay};

    fn point(id: u64, label_id: u32) -> Point {
        Point { id, label_id, x_pos: 1.0, y_pos: 2.0, area_id: 0, z_level: 0 }
    }

    #[test]
    fn selects_enabled_and_assigns_floor() {
        let cats = vec![Category { label_id: 17, name: "Обычный сундук".into(), reach: 15.0 }];
        let overlay = Overlay { url: "u".into(), l_x: 0.0, l_y: 0.0, r_x: 10.0, r_y: 10.0, width: 10, height: 10 };
        let groups = vec![PointGroup {
            id: 1,
            g_floor_name: String::new(),
            floors: vec![Floor { id: 349, floor_name: "Этаж".into(), overlay: Some(overlay), point_ids: vec![2] }],
        }];
        let got = select(&[point(1, 17), point(2, 17), point(3, 52)], &cats, &groups);
        let pairs: Vec<(u64, u32)> = got.iter().map(|c| (c.point_id, c.floor)).collect();
        // Точка этажа ищется и по этажу, и по поверхности.
        assert_eq!(pairs, vec![(1, SURFACE), (2, 349), (2, SURFACE)]);
        assert!(got.iter().all(|c| c.reach == 15.0));
    }
}
