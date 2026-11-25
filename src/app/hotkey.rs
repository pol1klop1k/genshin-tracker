//! Горячие клавиши: разбор строк вида `Ctrl+Shift+F8` в модификаторы и
//! виртуальный код для `RegisterHotKey` и обратно — имя для конфига и меню.

use std::fmt;

use anyhow::{bail, Result};

pub const MOD_ALT: u32 = 0x0001;
pub const MOD_CONTROL: u32 = 0x0002;
pub const MOD_SHIFT: u32 = 0x0004;
pub const MOD_WIN: u32 = 0x0008;

/// Именованные клавиши (кроме F1–F24, букв и цифр, которые разбираются отдельно).
const NAMED: &[(&str, u32)] = &[
    ("Pause", 0x13),
    ("Space", 0x20),
    ("PageUp", 0x21),
    ("PageDown", 0x22),
    ("End", 0x23),
    ("Home", 0x24),
    ("Insert", 0x2D),
    ("Delete", 0x2E),
    ("Num0", 0x60),
    ("Num1", 0x61),
    ("Num2", 0x62),
    ("Num3", 0x63),
    ("Num4", 0x64),
    ("Num5", 0x65),
    ("Num6", 0x66),
    ("Num7", 0x67),
    ("Num8", 0x68),
    ("Num9", 0x69),
    ("NumMultiply", 0x6A),
    ("NumAdd", 0x6B),
    ("NumSubtract", 0x6D),
    ("NumDecimal", 0x6E),
    ("NumDivide", 0x6F),
    ("ScrollLock", 0x91),
    ("Semicolon", 0xBA),
    ("Equals", 0xBB),
    ("Comma", 0xBC),
    ("Minus", 0xBD),
    ("Period", 0xBE),
    ("Slash", 0xBF),
    ("Backquote", 0xC0),
    ("LBracket", 0xDB),
    ("Backslash", 0xDC),
    ("RBracket", 0xDD),
    ("Quote", 0xDE),
];

/// Модификаторы сами по себе основной клавишей не бывают.
pub fn is_modifier_vk(vk: u32) -> bool {
    matches!(vk, 0x10 | 0x11 | 0x12 | 0x5B | 0x5C | 0xA0..=0xA5)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hotkey {
    pub modifiers: u32,
    pub vk: u32,
}

impl Hotkey {
    pub fn parse(s: &str) -> Result<Self> {
        let mut modifiers = 0;
        let mut vk = None;
        for part in s.split('+').map(str::trim) {
            match part.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => modifiers |= MOD_CONTROL,
                "alt" => modifiers |= MOD_ALT,
                "shift" => modifiers |= MOD_SHIFT,
                "win" => modifiers |= MOD_WIN,
                key => {
                    if vk.is_some() {
                        bail!("в «{s}» больше одной основной клавиши");
                    }
                    vk = Some(key_code(key).ok_or_else(|| anyhow::anyhow!("неизвестная клавиша «{part}» в «{s}»"))?);
                }
            }
        }
        match vk {
            Some(vk) => Ok(Self { modifiers, vk }),
            None => bail!("в «{s}» нет основной клавиши"),
        }
    }

    /// Без модификаторов клавиша перехватывается у игры целиком: буквы, цифры
    /// и пробел в Genshin заняты (движение, навыки, отряд, прыжок).
    pub fn steals_game_key(&self) -> bool {
        self.modifiers == 0 && (self.vk == 0x20 || (0x30..=0x39).contains(&self.vk) || (0x41..=0x5A).contains(&self.vk))
    }
}

impl fmt::Display for Hotkey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (bit, name) in [(MOD_CONTROL, "Ctrl"), (MOD_ALT, "Alt"), (MOD_SHIFT, "Shift"), (MOD_WIN, "Win")] {
            if self.modifiers & bit != 0 {
                write!(f, "{name}+")?;
            }
        }
        write!(f, "{}", key_name(self.vk))
    }
}

fn key_name(vk: u32) -> String {
    match vk {
        0x70..=0x87 => format!("F{}", vk - 0x70 + 1),
        0x30..=0x39 | 0x41..=0x5A => char::from_u32(vk).map(String::from).unwrap_or_default(),
        _ => NAMED.iter().find(|(_, v)| *v == vk).map_or_else(|| format!("VK{vk:02X}"), |(n, _)| n.to_string()),
    }
}

fn key_code(key: &str) -> Option<u32> {
    if let Some(n) = key.strip_prefix('f').and_then(|n| n.parse::<u32>().ok()) {
        // VK_F1 = 0x70 … VK_F24 = 0x87
        return (1..=24).contains(&n).then_some(0x70 + n - 1);
    }
    // Любая клавиша по коду: VK7B.
    if let Some(hex) = key.strip_prefix("vk") {
        return u32::from_str_radix(hex, 16).ok().filter(|v| (1..=0xFE).contains(v) && !is_modifier_vk(*v));
    }
    let mut chars = key.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) if c.is_ascii_alphanumeric() => Some(c.to_ascii_uppercase() as u32),
        _ => NAMED.iter().find(|(n, _)| n.eq_ignore_ascii_case(key)).map(|(_, v)| *v).or(match key {
            "ins" => Some(0x2D),
            "del" => Some(0x2E),
            _ => None,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_variants() {
        assert_eq!(Hotkey::parse("F8").unwrap(), Hotkey { modifiers: 0, vk: 0x77 });
        assert_eq!(Hotkey::parse("Shift+F8").unwrap(), Hotkey { modifiers: MOD_SHIFT, vk: 0x77 });
        assert_eq!(Hotkey::parse("ctrl + alt + k").unwrap(), Hotkey { modifiers: MOD_CONTROL | MOD_ALT, vk: b'K' as u32 });
        assert_eq!(Hotkey::parse("F24").unwrap().vk, 0x87);
        assert_eq!(Hotkey::parse("Pause").unwrap().vk, 0x13);
        assert_eq!(Hotkey::parse("Num5").unwrap().vk, 0x65);
        assert_eq!(Hotkey::parse("Alt+Backquote").unwrap(), Hotkey { modifiers: MOD_ALT, vk: 0xC0 });
        assert_eq!(Hotkey::parse("VKA6").unwrap().vk, 0xA6);
    }

    #[test]
    fn rejects_bad() {
        assert!(Hotkey::parse("Shift").is_err());
        assert!(Hotkey::parse("F25").is_err());
        assert!(Hotkey::parse("F8+F9").is_err());
        assert!(Hotkey::parse("Ctrl+Nothing").is_err());
        assert!(Hotkey::parse("VK10").is_err(), "Shift не может быть основной клавишей");
    }

    #[test]
    fn display_roundtrip() {
        for s in ["F8", "Shift+F8", "Ctrl+Alt+K", "Num0", "Ctrl+Backquote", "Alt+Minus", "VKA6", "Win+Delete"] {
            let k = Hotkey::parse(s).unwrap();
            assert_eq!(k.to_string(), s);
            assert_eq!(Hotkey::parse(&k.to_string()).unwrap(), k);
        }
    }

    #[test]
    fn warns_about_game_keys() {
        assert!(Hotkey::parse("E").unwrap().steals_game_key());
        assert!(Hotkey::parse("Space").unwrap().steals_game_key());
        assert!(!Hotkey::parse("Ctrl+E").unwrap().steals_game_key());
        assert!(!Hotkey::parse("F8").unwrap().steals_game_key());
    }
}
