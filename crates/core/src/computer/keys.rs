//! Names of keys, as models write them, and the X keysyms they stand for.
use super::DesktopError;

pub(super) const SHIFT: u32 = 0xffe1;
pub(super) const CONTROL: u32 = 0xffe3;
pub(super) const ALT: u32 = 0xffe9;
pub(super) const SUPER: u32 = 0xffeb;
pub(super) const RETURN: u32 = 0xff0d;
pub(super) const TAB: u32 = 0xff09;
pub(super) const ESCAPE: u32 = 0xff1b;

/// Keys pressed together, such as `ctrl+shift+t`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chord {
    /// Keysyms of the modifiers, in the order they are pressed.
    pub(super) modifiers: Vec<u32>,
    /// `None` for modifiers alone.
    pub(super) key: Option<u32>,
}

impl Chord {
    /// Whether programs take it as a wish to paste.
    pub(crate) fn pastes(&self) -> bool {
        const INSERT: u32 = 0xff63;
        match self.key {
            Some(key) if key == u32::from('v') || key == u32::from('V') => {
                self.modifiers.contains(&CONTROL)
            }
            Some(INSERT) => self.modifiers.contains(&SHIFT),
            _ => false,
        }
    }

    /// Reads `+`-separated names: modifiers first, then at most one other
    /// key. Names are those of `xdotool` and of common keyboards, in any
    /// case; one character stands for itself.
    pub fn parse(text: &str) -> Result<Self, DesktopError> {
        let invalid = |why: &str| DesktopError::Invalid(format!("Unknown key `{text}`: {why}"));
        let trimmed = text.trim();
        // The plus key itself is written `+`, or `ctrl++`.
        let (names, plus) = match trimmed.strip_suffix('+') {
            Some("") => (Vec::new(), true),
            Some(rest) => match rest.strip_suffix('+') {
                Some(rest) => (rest.split('+').collect(), true),
                None => return Err(invalid("a key is missing after `+`")),
            },
            None => (trimmed.split('+').collect(), false),
        };
        let mut chord = Self {
            modifiers: Vec::new(),
            key: plus.then_some(u32::from('+')),
        };
        let count = names.len();
        for (at, name) in names.into_iter().map(str::trim).enumerate() {
            if let Some(modifier) = modifier(name) {
                if !chord.modifiers.contains(&modifier) {
                    chord.modifiers.push(modifier);
                }
            } else if at + 1 == count && !plus {
                chord.key = Some(
                    named(name)
                        .or_else(|| single(name))
                        .ok_or_else(|| invalid(&format!("there is no key `{name}`")))?,
                );
            } else {
                return Err(invalid(&format!("`{name}` is not a modifier")));
            }
        }
        Ok(chord)
    }
}

fn modifier(name: &str) -> Option<u32> {
    Some(match name.to_ascii_lowercase().as_str() {
        "shift" | "shift_l" | "shift_r" => SHIFT,
        "ctrl" | "control" | "control_l" | "control_r" => CONTROL,
        "alt" | "option" | "alt_l" | "alt_r" => ALT,
        "super" | "meta" | "cmd" | "command" | "win" | "windows" | "super_l" | "super_r" => SUPER,
        _ => return None,
    })
}

fn single(name: &str) -> Option<u32> {
    let mut characters = name.chars();
    let character = characters.next()?;
    if characters.next().is_some() {
        return None;
    }
    keysym(character)
}

/// The keysym that types `character`; `None` for a control character other
/// than a line break or a tab.
pub(super) fn keysym(character: char) -> Option<u32> {
    match character {
        '\n' => Some(RETURN),
        '\t' => Some(TAB),
        character if character.is_control() => None,
        // Latin-1 keysyms are the characters; the rest carry a marker.
        ' '..='\u{ff}' => Some(u32::from(character)),
        character => Some(unicode_keysym(character)),
    }
}

/// The keysym that names `character` by its code point, also where it has a
/// shorter one.
pub(super) fn unicode_keysym(character: char) -> u32 {
    0x0100_0000 | u32::from(character)
}

fn named(name: &str) -> Option<u32> {
    let name = name.to_ascii_lowercase().replace(['_', '-', ' '], "");
    if let Some(number) = name
        .strip_prefix('f')
        .and_then(|number| number.parse::<u32>().ok())
        && (1..=24).contains(&number)
    {
        return Some(0xffbd + number);
    }
    Some(match name.as_str() {
        "return" | "enter" => RETURN,
        "kpenter" => 0xff8d,
        "tab" => TAB,
        "escape" | "esc" => ESCAPE,
        "space" => 0x20,
        "backspace" => 0xff08,
        "delete" | "del" => 0xffff,
        "insert" | "ins" => 0xff63,
        "home" => 0xff50,
        "end" => 0xff57,
        "pageup" | "pgup" | "prior" => 0xff55,
        "pagedown" | "pgdn" | "next" => 0xff56,
        "left" | "arrowleft" => 0xff51,
        "up" | "arrowup" => 0xff52,
        "right" | "arrowright" => 0xff53,
        "down" | "arrowdown" => 0xff54,
        "print" | "printscreen" => 0xff61,
        "pause" => 0xff13,
        "menu" => 0xff67,
        "capslock" => 0xffe5,
        "numlock" => 0xff7f,
        "scrolllock" => 0xff14,
        "plus" => 0x2b,
        "minus" => 0x2d,
        "equal" => 0x3d,
        "comma" => 0x2c,
        "period" => 0x2e,
        "slash" => 0x2f,
        "backslash" => 0x5c,
        "semicolon" => 0x3b,
        "apostrophe" => 0x27,
        "grave" => 0x60,
        "bracketleft" => 0x5b,
        "bracketright" => 0x5d,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chord(modifiers: &[u32], key: Option<u32>) -> Chord {
        Chord {
            modifiers: modifiers.to_vec(),
            key,
        }
    }

    #[test]
    fn chords_are_read_as_models_write_them() {
        for (text, expected) in [
            ("ctrl+s", chord(&[CONTROL], Some(0x73))),
            ("Ctrl+Shift+T", chord(&[CONTROL, SHIFT], Some(0x54))),
            ("Return", chord(&[], Some(RETURN))),
            ("Page_Down", chord(&[], Some(0xff56))),
            ("F1", chord(&[], Some(0xffbe))),
            ("alt+F4", chord(&[ALT], Some(0xffc1))),
            ("f", chord(&[], Some(0x66))),
            ("+", chord(&[], Some(0x2b))),
            ("ctrl++", chord(&[CONTROL], Some(0x2b))),
            ("あ", chord(&[], Some(0x0100_3042))),
            ("shift", chord(&[SHIFT], None)),
            ("ctrl+control+c", chord(&[CONTROL], Some(0x63))),
        ] {
            assert_eq!(Chord::parse(text).unwrap(), expected, "{text}");
        }
        for text in ["", "ctrl+", "s+ctrl", "a+b", "nokey", "F25", "\u{7}"] {
            assert!(
                matches!(Chord::parse(text), Err(DesktopError::Invalid(_))),
                "{text}"
            );
        }
    }
}
