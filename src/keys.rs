//! Keyboard helpers with no Windows calls: virtual-key codes, key groups,
//! dead-key composition and the keystroke plan used to type text.

use unicode_normalization::UnicodeNormalization;

pub const VK_BACK: u16 = 0x08;
pub const VK_TAB: u16 = 0x09;
pub const VK_RETURN: u16 = 0x0D;
pub const VK_SHIFT: u16 = 0x10;
pub const VK_CONTROL: u16 = 0x11;
pub const VK_MENU: u16 = 0x12; // Alt
pub const VK_PAUSE: u16 = 0x13;
pub const VK_CAPITAL: u16 = 0x14;
pub const VK_ESCAPE: u16 = 0x1B;
pub const VK_SNAPSHOT: u16 = 0x2C;
pub const VK_T: u16 = 0x54;
pub const VK_V: u16 = 0x56;
pub const VK_LWIN: u16 = 0x5B;
pub const VK_RWIN: u16 = 0x5C;
pub const VK_NUMLOCK: u16 = 0x90;
pub const VK_SCROLL: u16 = 0x91;
pub const VK_LSHIFT: u16 = 0xA0;
pub const VK_RSHIFT: u16 = 0xA1;
pub const VK_LCONTROL: u16 = 0xA2;
pub const VK_RCONTROL: u16 = 0xA3;
pub const VK_LMENU: u16 = 0xA4;
pub const VK_RMENU: u16 = 0xA5;
/// Unassigned key, sent after swallowing a key while Alt is held so the target
/// app doesn't read the Alt release as a lone Alt tap and open its menu.
pub const VK_MASK: u16 = 0xE8;

/// Modifier and lock keys: they never type anything themselves.
pub fn is_modifier(vk: u16) -> bool {
    matches!(
        vk,
        VK_SHIFT
            | VK_CONTROL
            | VK_MENU
            | VK_LSHIFT
            | VK_RSHIFT
            | VK_LCONTROL
            | VK_RCONTROL
            | VK_LMENU
            | VK_RMENU
            | VK_LWIN
            | VK_RWIN
            | VK_CAPITAL
            | VK_NUMLOCK
            | VK_SCROLL
    )
}

/// Keys that never move the caret in the target app (modifiers, Pause,
/// Print Screen, volume and media keys).
pub fn is_neutral(vk: u16) -> bool {
    is_modifier(vk) || vk == VK_PAUSE || vk == VK_SNAPSHOT || (0xAD..=0xB7).contains(&vk)
}

/// One step of typing: press a virtual key, or type one UTF-16 code unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Vk(u16),
    Unit(u16),
}

/// Steps to press `backspaces` Backspaces, then type `text`. Newline and tab
/// are real Enter and Tab presses; everything else is typed as Unicode.
pub fn plan_keystrokes(backspaces: usize, text: &str) -> Vec<Step> {
    let mut steps = vec![Step::Vk(VK_BACK); backspaces];
    for ch in text.chars() {
        match ch {
            '\n' => steps.push(Step::Vk(VK_RETURN)),
            '\t' => steps.push(Step::Vk(VK_TAB)),
            _ => {
                let mut buf = [0u16; 2];
                for unit in ch.encode_utf16(&mut buf) {
                    steps.push(Step::Unit(*unit));
                }
            }
        }
    }
    steps
}

/// Spacing accent (what a dead key reports) -> combining accent.
fn combining(dead: char) -> Option<char> {
    Some(match dead {
        '`' => '\u{300}',
        '´' | '\'' => '\u{301}',
        '^' | 'ˆ' => '\u{302}',
        '~' | '˜' => '\u{303}',
        '¯' => '\u{304}',
        '˘' => '\u{306}',
        '˙' => '\u{307}',
        '¨' | '"' => '\u{308}',
        '˚' | '°' => '\u{30A}',
        '˝' => '\u{30B}',
        'ˇ' => '\u{30C}',
        '¸' => '\u{327}',
        '˛' => '\u{328}',
        _ => return None,
    })
}

/// What a dead key followed by `ch` produces: the accented letter if one
/// exists, the accent alone for a space, otherwise both characters.
pub fn compose(dead: &str, ch: char) -> String {
    if ch == ' ' {
        return dead.to_string();
    }
    let mut chars = dead.chars();
    if let (Some(d), None) = (chars.next(), chars.next()) {
        if let Some(mark) = combining(d) {
            let composed: String = [ch, mark].iter().collect::<String>().nfc().collect();
            if composed.chars().count() == 1 {
                return composed;
            }
        }
    }
    format!("{dead}{ch}")
}

/// Joins a dead key (´ ` ^ ~ ¨ …) with the next character, the way Windows
/// does it for keyboard layouts that have dead keys.
#[derive(Debug, Default)]
pub struct DeadKeyComposer {
    pending: Option<String>,
}

impl DeadKeyComposer {
    pub fn new() -> Self {
        Self::default()
    }

    /// A dead key was pressed. Two in a row type both accents.
    pub fn dead(&mut self, accent: &str) -> String {
        match self.pending.take() {
            Some(previous) => previous + accent,
            None => {
                self.pending = Some(accent.to_string());
                String::new()
            }
        }
    }

    /// Text from a normal key, joined with a waiting dead key if there is one.
    pub fn feed(&mut self, text: &str) -> String {
        let Some(first) = text.chars().next() else {
            return String::new();
        };
        match self.pending.take() {
            None => text.to_string(),
            Some(dead) => compose(&dead, first) + &text[first.len_utf8()..],
        }
    }

    pub fn reset(&mut self) {
        self.pending = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_backspaces_text_newline_and_emoji() {
        assert_eq!(
            plan_keystrokes(2, "a😀\n\t"),
            vec![
                Step::Vk(VK_BACK),
                Step::Vk(VK_BACK),
                Step::Unit(0x61),
                Step::Unit(0xD83D), // surrogate pair
                Step::Unit(0xDE00),
                Step::Vk(VK_RETURN),
                Step::Vk(VK_TAB),
            ]
        );
    }

    #[test]
    fn plan_empty() {
        assert!(plan_keystrokes(0, "").is_empty());
    }

    #[test]
    fn compose_accents() {
        assert_eq!(compose("´", 'e'), "é");
        assert_eq!(compose("^", 'o'), "ô");
        assert_eq!(compose("¨", 'u'), "ü");
        assert_eq!(compose("~", 'n'), "ñ");
        assert_eq!(compose("´", ' '), "´");
        assert_eq!(compose("´", 'x'), "´x");
    }

    #[test]
    fn composer_flow() {
        let mut c = DeadKeyComposer::new();
        assert_eq!(c.dead("`"), "");
        assert_eq!(c.feed("a"), "à");
        assert_eq!(c.feed("b"), "b");
        assert_eq!(c.dead("^"), "");
        assert_eq!(c.dead("^"), "^^");
        c.dead("~");
        c.reset();
        assert_eq!(c.feed("n"), "n");
    }

    #[test]
    fn key_groups() {
        assert!(is_modifier(VK_LSHIFT) && is_neutral(VK_LSHIFT));
        assert!(is_neutral(0xAF) && !is_modifier(0xAF)); // volume up
        assert!(!is_neutral(0x25)); // left arrow moves the caret
    }
}
