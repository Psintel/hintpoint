//! Layout-aware keyboard input via xkbcommon (spec §3).
//!
//! Keys are interpreted by what the current mode needs, never by a single global table:
//!
//! - Special keys (Esc, Backspace, Enter, arrows) come from physical positions.
//! - Click keys (`g`, `h`, `b` by default) are matched by **physical key position**, so every
//!   keyboard layout gets them at the same place (spec §3).
//! - Label characters come from the active layout as printed on the keycaps. When the active
//!   layout has no Latin letters (for example Russian), they fall back to the first Latin layout
//!   in the keymap, so tile labels such as `ab` can still be typed without switching layouts.
//!
//! In tile mode a key that is both a click key and a label character selects the label; the
//! modes decide which lookup wins.

use std::collections::HashMap;
use std::os::fd::OwnedFd;

use xkbcommon::xkb::{self, Context, Keycode, Keymap};

/// Linux evdev scancodes (`linux/input-event-codes.h`). `wl_keyboard.key` delivers these as is.
pub mod evdev {
    pub const KEY_ESC: u32 = 1;
    pub const KEY_1: u32 = 2;
    pub const KEY_9: u32 = 10;
    pub const KEY_0: u32 = 11;
    pub const KEY_Q: u32 = 16;
    pub const KEY_W: u32 = 17;
    pub const KEY_E: u32 = 18;
    pub const KEY_R: u32 = 19;
    pub const KEY_T: u32 = 20;
    pub const KEY_Y: u32 = 21;
    pub const KEY_U: u32 = 22;
    pub const KEY_I: u32 = 23;
    pub const KEY_O: u32 = 24;
    pub const KEY_P: u32 = 25;
    pub const KEY_LEFTBRACE: u32 = 26;
    pub const KEY_A: u32 = 30;
    pub const KEY_S: u32 = 31;
    pub const KEY_D: u32 = 32;
    pub const KEY_F: u32 = 33;
    pub const KEY_G: u32 = 34;
    pub const KEY_H: u32 = 35;
    pub const KEY_J: u32 = 36;
    pub const KEY_K: u32 = 37;
    pub const KEY_L: u32 = 38;
    pub const KEY_SEMICOLON: u32 = 39;
    pub const KEY_Z: u32 = 44;
    pub const KEY_X: u32 = 45;
    pub const KEY_C: u32 = 46;
    pub const KEY_V: u32 = 47;
    pub const KEY_B: u32 = 48;
    pub const KEY_N: u32 = 49;
    pub const KEY_M: u32 = 50;
    pub const KEY_BACKSPACE: u32 = 14;
    pub const KEY_ENTER: u32 = 28;
    pub const KEY_SPACE: u32 = 57;
    pub const KEY_KPENTER: u32 = 96;
    pub const KEY_UP: u32 = 103;
    pub const KEY_LEFT: u32 = 105;
    pub const KEY_RIGHT: u32 = 106;
    pub const KEY_DOWN: u32 = 108;
}

/// QWERTY reference: the character at each letter's physical position.
const QWERTY_ALPHA_EVDEV: [u32; 26] = [
    30, 48, 46, 32, 18, 33, 34, 35, 23, 36, 37, 38, 50, 49, 24, 25, 16, 19, 31, 20, 22, 47, 17, 45,
    21, 44,
];

/// The evdev scancode of the key that carries `ch` on a QWERTY layout (ASCII letters, digits and
/// a few punctuation marks). `None` for keys without a fixed position.
pub fn qwerty_char_to_evdev(ch: char) -> Option<u32> {
    let ch = ch.to_ascii_lowercase();
    if let Some(i) = "abcdefghijklmnopqrstuvwxyz".find(ch) {
        return Some(QWERTY_ALPHA_EVDEV[i]);
    }
    match ch {
        '1'..='9' => Some(evdev::KEY_1 + ch as u32 - '1' as u32),
        '0' => Some(evdev::KEY_0),
        ';' => Some(evdev::KEY_SEMICOLON),
        '[' => Some(evdev::KEY_LEFTBRACE),
        _ => None,
    }
}

/// The mouse button bound to a click key: left, right and middle for `g`, `h`, `b` by default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClickAction {
    Left,
    Right,
    Middle,
}

/// Resolve a `general.confirm_keys` entry to an evdev code: key names for the usual
/// candidates, or a single character at its QWERTY position.
pub fn confirm_key_code(entry: &str) -> Result<u32, String> {
    let name = match entry {
        "enter" => Some(evdev::KEY_ENTER),
        "kpenter" => Some(evdev::KEY_KPENTER),
        "space" => Some(evdev::KEY_SPACE),
        "tab" => Some(15),
        // A single character maps to its QWERTY position.
        other => {
            let mut chars = other.chars();
            let (first, rest) = (chars.next(), chars.next());
            match (first, rest) {
                (Some(ch), None) => qwerty_char_to_evdev(ch),
                _ => None,
            }
        }
    };
    name.ok_or_else(|| {
        format!(
            "'{entry}' is not a confirm key (expected enter, kpenter, space, tab or a single character)"
        )
    })
}

/// The four quadrants of a bisect cut, in reading order. The first four home-row keys
/// (`asdf` by default) pick them: a = top left, s = top right, d = bottom left, f = bottom
/// right.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quadrant {
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

impl ClickAction {
    /// Linux evdev button code.
    pub fn evdev(self) -> u32 {
        match self {
            Self::Left => 0x110,
            Self::Right => 0x111,
            Self::Middle => 0x112,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArrowDir {
    Up,
    Down,
    Left,
    Right,
}

/// Keys whose meaning never depends on the mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpecialKey {
    Cancel,
    Backspace,
    /// Enter, the keypad Enter, or Space.
    Confirm,
    Arrow(ArrowDir),
}

/// Interpret a key by physical position, independently of the keyboard layout. The confirm
/// keys are per-configuration; ask the mapper for the full role of a key.
pub fn special_key(evdev_code: u32) -> Option<SpecialKey> {
    use evdev as e;
    Some(match evdev_code {
        e::KEY_ESC => SpecialKey::Cancel,
        e::KEY_BACKSPACE => SpecialKey::Backspace,
        e::KEY_UP => SpecialKey::Arrow(ArrowDir::Up),
        e::KEY_DOWN => SpecialKey::Arrow(ArrowDir::Down),
        e::KEY_LEFT => SpecialKey::Arrow(ArrowDir::Left),
        e::KEY_RIGHT => SpecialKey::Arrow(ArrowDir::Right),
        _ => return None,
    })
}

impl KeyboardMapper {
    /// The role of a key: the fixed specials first, then the configured confirm keys.
    pub fn special(&self, evdev_code: u32) -> Option<SpecialKey> {
        if let Some(special) = special_key(evdev_code) {
            return Some(special);
        }
        self.confirm_keys
            .contains(&evdev_code)
            .then_some(SpecialKey::Confirm)
    }
}

/// Translates evdev scancodes into characters and actions using the compositor's keymap.
pub struct KeyboardMapper {
    // Declared before `_context`: fields drop in declaration order, and the keymap must not
    // outlive the context it was compiled from.
    keymap: Keymap,
    _context: Context,
    /// Evdev codes of the left, right and middle click keys.
    click_keys: [u32; 3],
    /// Evdev codes of the eight bisect keys: four per side.
    side_keys: [u32; 8],
    /// Evdev codes that confirm a selection, from `general.confirm_keys`.
    confirm_keys: std::collections::HashSet<u32>,
    active_layout: u32,
    /// Unshifted character per evdev code on the active layout.
    active_chars: HashMap<u32, char>,
    /// The same for the first Latin layout in the keymap, if the active one is not Latin.
    latin_chars: HashMap<u32, char>,
    active_is_latin: bool,
}

/// A layout counts as Latin when this many ASCII letters sit on level 0.
const LATIN_MIN_LETTERS: usize = 20;
/// Highest evdev code to inspect.
const MAX_EVDEV: u32 = 248;

impl KeyboardMapper {
    /// Build the mapper from the keymap file descriptor sent with `wl_keyboard.keymap`.
    pub fn from_fd(
        fd: OwnedFd,
        size: usize,
        home_row_keys: &str,
        confirm_keys: &[u32],
    ) -> std::io::Result<Option<Self>> {
        let context = Context::new(xkb::CONTEXT_NO_FLAGS);
        // SAFETY: the compositor guarantees that `fd` is a readable keymap file of `size` bytes.
        let keymap = unsafe {
            Keymap::new_from_fd(
                &context,
                fd,
                size,
                xkb::KEYMAP_FORMAT_TEXT_V1,
                xkb::KEYMAP_COMPILE_NO_FLAGS,
            )
        }?;
        Ok(keymap.map(|keymap| Self::build(keymap, context, home_row_keys, confirm_keys)))
    }

    /// A plain US keymap, used until the compositor delivers its own. `None` if the system has
    /// no XKB data files.
    pub fn fallback(home_row_keys: &str, confirm_keys: &[u32]) -> Option<Self> {
        let context = Context::new(xkb::CONTEXT_NO_FLAGS);
        let keymap = Keymap::new_from_names(
            &context,
            "evdev",
            "pc105",
            "us",
            "",
            None,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )?;
        Some(Self::build(keymap, context, home_row_keys, confirm_keys))
    }

    fn build(keymap: Keymap, context: Context, home_row_keys: &str, confirm_keys: &[u32]) -> Self {
        // The last three of the 11 home-row keys are left, right and middle click.
        let keys: Vec<char> = home_row_keys.chars().collect();
        let key_at = |i: usize, default: char| {
            keys.get(i)
                .and_then(|c| qwerty_char_to_evdev(*c))
                .unwrap_or_else(|| qwerty_char_to_evdev(default).expect("default click key"))
        };
        let click_keys = [key_at(8, 'g'), key_at(9, 'h'), key_at(10, 'b')];
        let side_keys = [
            key_at(0, 'a'),
            key_at(1, 's'),
            key_at(2, 'd'),
            key_at(3, 'f'),
            key_at(4, 'j'),
            key_at(5, 'k'),
            key_at(6, 'l'),
            key_at(7, ';'),
        ];

        let mut mapper = Self {
            keymap,
            _context: context,
            click_keys,
            side_keys,
            confirm_keys: confirm_keys.iter().copied().collect(),
            active_layout: 0,
            active_chars: HashMap::new(),
            latin_chars: HashMap::new(),
            active_is_latin: false,
        };
        mapper.set_active_layout(0);
        mapper
    }

    /// Switch the layout used for label characters (from `wl_keyboard.modifiers.group`).
    pub fn set_active_layout(&mut self, group: u32) {
        let layouts = self.keymap.num_layouts().max(1);
        self.active_layout = group.min(layouts - 1);
        self.active_chars = layout_chars(&self.keymap, self.active_layout);
        self.active_is_latin = latin_letters(&self.active_chars) >= LATIN_MIN_LETTERS;
        self.latin_chars = if self.active_is_latin {
            HashMap::new()
        } else {
            (0..layouts)
                .map(|l| layout_chars(&self.keymap, l))
                .find(|chars| latin_letters(chars) >= LATIN_MIN_LETTERS)
                .unwrap_or_default()
        };
    }

    /// The click action bound to this key, by physical position.
    pub fn click_key(&self, evdev_code: u32) -> Option<ClickAction> {
        match self.click_keys.iter().position(|&k| k == evdev_code) {
            Some(0) => Some(ClickAction::Left),
            Some(1) => Some(ClickAction::Right),
            Some(2) => Some(ClickAction::Middle),
            _ => None,
        }
    }

    /// Which quadrant the key picks in bisect mode, by physical position: the first four of
    /// the eleven home-row keys (`asdf` by default), in reading order. The next four (`jkl;`)
    /// are not quadrant keys.
    pub fn bisect_quadrant(&self, evdev_code: u32) -> Option<Quadrant> {
        match self
            .side_keys
            .iter()
            .position(|&k| k == evdev_code)
            .map(|p| p as u32)?
        {
            0 => Some(Quadrant::TopLeft),
            1 => Some(Quadrant::TopRight),
            2 => Some(Quadrant::BottomLeft),
            3 => Some(Quadrant::BottomRight),
            _ => None,
        }
    }

    /// The unshifted label character of this key on the active layout, or on the keymap's Latin
    /// layout when the active one has no Latin letters.
    pub fn label_char(&self, evdev_code: u32) -> Option<char> {
        if self.active_is_latin {
            self.active_chars.get(&evdev_code).copied()
        } else {
            self.latin_chars
                .get(&evdev_code)
                .or_else(|| self.active_chars.get(&evdev_code))
                .copied()
        }
    }
}

/// Unshifted characters of every key on one layout.
fn layout_chars(keymap: &Keymap, layout: u32) -> HashMap<u32, char> {
    (1..=MAX_EVDEV)
        .filter_map(|evdev| {
            let syms = keymap.key_get_syms_by_level(Keycode::new(evdev + 8), layout, 0);
            let ch = keysym_to_char(*syms.first()?)?;
            Some((evdev, ch))
        })
        .collect()
}

fn latin_letters(chars: &HashMap<u32, char>) -> usize {
    chars.values().filter(|c| c.is_ascii_lowercase()).count()
}

/// The character of a keysym if it can serve as a label: ASCII printable or a Unicode keysym,
/// lowercased.
fn keysym_to_char(sym: xkb::Keysym) -> Option<char> {
    let raw = sym.raw();
    let ch = if (0x0020..=0x007e).contains(&raw) {
        char::from_u32(raw)?
    } else if raw & 0xff00_0000 == 0x0100_0000 {
        char::from_u32(raw & 0x00ff_ffff)?
    } else {
        return None;
    };
    Some(ch.to_lowercase().next().unwrap_or(ch))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mapper(confirm: &[u32]) -> KeyboardMapper {
        KeyboardMapper::fallback("asdfjkl;ghb", confirm).expect("the system provides an XKB keymap")
    }

    fn default_mapper() -> KeyboardMapper {
        mapper(&[evdev::KEY_ENTER, evdev::KEY_SPACE, evdev::KEY_KPENTER])
    }

    #[test]
    fn special_keys_come_from_physical_positions() {
        let kb = default_mapper();
        assert_eq!(kb.special(evdev::KEY_ESC), Some(SpecialKey::Cancel));
        assert_eq!(
            kb.special(evdev::KEY_BACKSPACE),
            Some(SpecialKey::Backspace)
        );
        assert_eq!(kb.special(evdev::KEY_ENTER), Some(SpecialKey::Confirm));
        assert_eq!(kb.special(evdev::KEY_KPENTER), Some(SpecialKey::Confirm));
        assert_eq!(kb.special(evdev::KEY_SPACE), Some(SpecialKey::Confirm));
        assert_eq!(
            kb.special(evdev::KEY_LEFT),
            Some(SpecialKey::Arrow(ArrowDir::Left))
        );
        assert_eq!(kb.special(evdev::KEY_A), None);
        // The free function only knows the fixed roles; Enter is a confirm key by config.
        assert_eq!(special_key(evdev::KEY_ENTER), None);
    }

    #[test]
    fn confirm_keys_are_configurable() {
        // A letter takes over confirming: it wins over the label lookup.
        let kb = mapper(&[qwerty_char_to_evdev('a').unwrap()]);
        assert_eq!(
            kb.special(qwerty_char_to_evdev('a').unwrap()),
            Some(SpecialKey::Confirm)
        );
        // Named keys and characters both resolve.
        assert_eq!(confirm_key_code("enter"), Ok(evdev::KEY_ENTER));
        assert_eq!(confirm_key_code("space"), Ok(evdev::KEY_SPACE));
        assert_eq!(confirm_key_code("tab"), Ok(15));
        assert_eq!(confirm_key_code("a"), Ok(30));
        assert!(confirm_key_code("nope").is_err());
        assert!(confirm_key_code("").is_err());
    }

    #[test]
    fn click_keys_follow_the_last_three_home_row_keys() {
        let kb = default_mapper();
        assert_eq!(kb.click_key(evdev::KEY_G), Some(ClickAction::Left));
        assert_eq!(kb.click_key(evdev::KEY_H), Some(ClickAction::Right));
        assert_eq!(kb.click_key(evdev::KEY_B), Some(ClickAction::Middle));
        assert_eq!(kb.click_key(evdev::KEY_A), None);

        let kb = KeyboardMapper::fallback("asdfjkl;tre", &[]).unwrap();
        assert_eq!(kb.click_key(evdev::KEY_T), Some(ClickAction::Left));
        assert_eq!(kb.click_key(evdev::KEY_G), None, "no longer a click key");
    }

    #[test]
    fn label_chars_follow_the_active_layout() {
        let kb = default_mapper();
        assert_eq!(kb.label_char(evdev::KEY_A), Some('a'));
        assert_eq!(
            kb.label_char(evdev::KEY_G),
            Some('g'),
            "g is a label character too"
        );
        assert_eq!(kb.label_char(evdev::KEY_ESC), None);
    }

    #[test]
    fn non_latin_layout_falls_back_to_the_latin_layout() {
        let mut kb = default_mapper();
        // Emulate a Cyrillic active layout: no Latin letters on level 0.
        kb.active_chars.clear();
        kb.active_chars.insert(evdev::KEY_A, 'ф');
        kb.active_is_latin = false;
        kb.latin_chars = layout_chars(&kb.keymap, 0);
        assert_eq!(kb.label_char(evdev::KEY_A), Some('a'));
        // The click keys keep their physical positions regardless of the layout.
        assert_eq!(kb.click_key(evdev::KEY_G), Some(ClickAction::Left));
    }

    #[test]
    fn qwerty_positions_for_config_keys() {
        assert_eq!(qwerty_char_to_evdev('g'), Some(34));
        assert_eq!(qwerty_char_to_evdev('G'), Some(34), "case-insensitive");
        assert_eq!(qwerty_char_to_evdev('5'), Some(6));
        assert_eq!(qwerty_char_to_evdev('я'), None);
        // The reference table agrees with the named scancodes of the alphabet.
        let codes = [
            evdev::KEY_A,
            evdev::KEY_B,
            evdev::KEY_C,
            evdev::KEY_D,
            evdev::KEY_E,
            evdev::KEY_F,
            evdev::KEY_G,
            evdev::KEY_H,
            evdev::KEY_I,
            evdev::KEY_J,
            evdev::KEY_K,
            evdev::KEY_L,
            evdev::KEY_M,
            evdev::KEY_N,
            evdev::KEY_O,
            evdev::KEY_P,
            evdev::KEY_Q,
            evdev::KEY_R,
            evdev::KEY_S,
            evdev::KEY_T,
            evdev::KEY_U,
            evdev::KEY_V,
            evdev::KEY_W,
            evdev::KEY_X,
            evdev::KEY_Y,
            evdev::KEY_Z,
        ];
        for (ch, code) in "abcdefghijklmnopqrstuvwxyz".chars().zip(codes) {
            assert_eq!(qwerty_char_to_evdev(ch), Some(code), "{ch}");
        }
    }
}
