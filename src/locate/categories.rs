//! Какие категории точек отмечаются по хоткею и на каком расстоянии от метки
//! может стоять игрок.

use std::collections::HashMap;

use crate::hoyolab::Label;

/// «Ценные предметы»: окулусы, скрижали, агаты и т.п. — подбираются вплотную.
pub const GROUP_VALUABLES: u32 = 4;
/// «Сокровища»: сундуки — открываются вплотную.
pub const GROUP_CHESTS: u32 = 13;
/// «Сокровища с загадкой»: испытания, монументы, факелы, региональные загадки.
pub const GROUP_PUZZLES: u32 = 186;
/// «Тотемное испытание» из группы «Опыт».
pub const LABEL_TOTEM_TRIAL: u32 = 647;
/// «Задания мира» — по умолчанию не отмечаются.
pub const LABEL_WORLD_QUESTS: u32 = 52;

/// Радиус для предметов, которые подбираются или открываются вплотную.
pub const REACH_CLOSE: f64 = 15.0;
/// Радиус для испытаний и загадок: финиш или механизм бывает в стороне от метки.
pub const REACH_PUZZLE: f64 = 50.0;

#[derive(Debug, Clone, PartialEq)]
pub struct Category {
    pub label_id: u32,
    pub name: String,
    /// Максимальное расстояние от игрока до метки (единицы координат точек).
    pub reach: f64,
}

/// Набор по умолчанию: сундуки, ценные предметы, сокровища с загадкой и
/// тотемные испытания. Задания мира не включаются.
pub fn default_categories(tree: &[Label]) -> Vec<Category> {
    let mut out = Vec::new();
    for group in tree {
        let reach = match group.id {
            GROUP_VALUABLES | GROUP_CHESTS => REACH_CLOSE,
            GROUP_PUZZLES => REACH_PUZZLE,
            _ => {
                out.extend(
                    group
                        .children
                        .iter()
                        .filter(|l| l.id == LABEL_TOTEM_TRIAL)
                        .map(|l| Category { label_id: l.id, name: l.name.clone(), reach: REACH_PUZZLE }),
                );
                continue;
            }
        };
        out.extend(
            group
                .children
                .iter()
                .filter(|l| l.id != LABEL_WORLD_QUESTS)
                .map(|l| Category { label_id: l.id, name: l.name.clone(), reach }),
        );
    }
    out
}

pub fn by_label(categories: &[Category]) -> HashMap<u32, &Category> {
    categories.iter().map(|c| (c.label_id, c)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hoyolab::api::parse_label_tree;

    #[test]
    fn defaults_from_tree() {
        let body = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/api/label_tree.json")).unwrap();
        let cats = default_categories(&parse_label_tree(&body).unwrap());
        let chest = cats.iter().find(|c| c.label_id == 17).expect("обычный сундук");
        assert_eq!(chest.reach, REACH_CLOSE);
        let oculus = cats.iter().find(|c| c.label_id == 5).expect("анемокул");
        assert_eq!(oculus.reach, REACH_CLOSE);
    }

    #[test]
    fn world_quests_excluded_puzzles_included() {
        let label = |id, name: &str| Label { id, name: name.into(), icon: String::new(), parent_id: 0, point_count: 1, children: vec![] };
        let tree = vec![
            Label { children: vec![label(LABEL_WORLD_QUESTS, "Задания мира"), label(LABEL_TOTEM_TRIAL, "Тотемное испытание")], ..label(51, "Опыт") },
            Label { children: vec![label(64, "Испытание на время")], ..label(GROUP_PUZZLES, "Сокровища с загадкой") },
        ];
        let cats = default_categories(&tree);
        assert!(cats.iter().all(|c| c.label_id != LABEL_WORLD_QUESTS));
        assert_eq!(cats.iter().find(|c| c.label_id == 64).unwrap().reach, REACH_PUZZLE);
        assert_eq!(cats.iter().find(|c| c.label_id == LABEL_TOTEM_TRIAL).unwrap().reach, REACH_PUZZLE);
    }
}
