//! Разбор строк вида `Ctrl+Shift+F8` в модификаторы и виртуальный код клавиши
//! для `RegisterHotKey`.

use anyhow::{bail, Result};

pub const MOD_ALT: u32 = 0x0001;
pub const MOD_CONTROL: u32 = 0x0002;
pub const MOD_SHIFT: u32 = 0x0004;
pub const MOD_WIN: u32 = 0x0008;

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
}

fn key_code(key: &str) -> Option<u32> {
    if let Some(n) = key.strip_prefix('f').and_then(|n| n.parse::<u32>().ok()) {
        // VK_F1 = 0x70 … VK_F24 = 0x87
        return (1..=24).contains(&n).then_some(0x70 + n - 1);
    }
    let mut chars = key.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) if c.is_ascii_alphanumeric() => Some(c.to_ascii_uppercase() as u32),
        _ => match key {
            "pause" => Some(0x13),
            "insert" | "ins" => Some(0x2D),
            "home" => Some(0x24),
            "end" => Some(0x23),
            "pageup" => Some(0x21),
            "pagedown" => Some(0x22),
            _ => None,
        },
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
    }

    #[test]
    fn rejects_bad() {
        assert!(Hotkey::parse("Shift").is_err());
        assert!(Hotkey::parse("F25").is_err());
        assert!(Hotkey::parse("F8+F9").is_err());
        assert!(Hotkey::parse("Ctrl+Space").is_err());
    }
}
