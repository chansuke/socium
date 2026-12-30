//! Key names as the model writes them, as Chrome's input events.
use serde_json::{Value, json};

const ALT: u32 = 1;
const CTRL: u32 = 2;
const META: u32 = 4;
const SHIFT: u32 = 8;

/// One press: a key and the modifiers held with it.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Press {
    /// DOM `key`, such as `Enter` or `a`.
    key: String,
    /// DOM `code`, such as `KeyA`; empty when the key has none of its own.
    code: String,
    /// The Windows virtual key code, which Chrome's shortcuts go by.
    code_number: u32,
    /// What the key types, if anything.
    text: Option<String>,
    modifiers: u32,
}

/// `text` as presses in order: chords joined with `+`, separated by spaces.
pub(super) fn parse(text: &str) -> Result<Vec<Press>, String> {
    let presses = text
        .split_whitespace()
        .map(parse_chord)
        .collect::<Result<Vec<_>, _>>()?;
    if presses.is_empty() {
        return Err("key needs the name of a key".into());
    }
    Ok(presses)
}

/// The modifiers in `text`, such as `ctrl+shift`, to hold during a click.
pub(super) fn modifiers(text: &str) -> Result<u32, String> {
    text.split('+')
        .map(|name| modifier(name.trim()).ok_or_else(|| format!("`{name}` is not a modifier key")))
        .try_fold(0, |all, one| Ok(all | one?))
}

fn modifier(name: &str) -> Option<u32> {
    match name.to_ascii_lowercase().as_str() {
        "alt" | "option" => Some(ALT),
        "ctrl" | "control" => Some(CTRL),
        "meta" | "cmd" | "command" | "super" | "win" => Some(META),
        "shift" => Some(SHIFT),
        _ => None,
    }
}

fn parse_chord(chord: &str) -> Result<Press, String> {
    // The key itself may be `+`, alone or at the end of a chord.
    let (held, name) = match chord.strip_suffix('+') {
        Some("") => ("", "+"),
        Some(rest) if rest.ends_with('+') => (rest.trim_end_matches('+'), "+"),
        Some(_) => return Err(format!("`{chord}` has no key at its end")),
        None => chord.rsplit_once('+').unwrap_or(("", chord)),
    };
    let modifiers = if held.is_empty() {
        0
    } else {
        self::modifiers(held)?
    };
    let (key, code, code_number, text) = named(name)
        .or_else(|| character(name, modifiers & SHIFT != 0))
        .ok_or_else(|| format!("There is no key called `{name}`"))?;
    Ok(Press {
        key,
        code,
        code_number,
        // With Ctrl, Alt or Meta a key is a shortcut and types nothing.
        text: text.filter(|_| modifiers & !SHIFT == 0),
        modifiers,
    })
}

type Key = (String, String, u32, Option<String>);

fn named(name: &str) -> Option<Key> {
    let lower = name.to_ascii_lowercase();
    if let Some(number) = lower
        .strip_prefix('f')
        .and_then(|number| number.parse::<u32>().ok())
        .filter(|number| (1..=12).contains(number))
    {
        let key = format!("F{number}");
        return Some((key.clone(), key, 111 + number, None));
    }
    let (key, code_number, text) = match lower.as_str() {
        "enter" | "return" => ("Enter", 13, Some("\r")),
        "tab" => ("Tab", 9, None),
        "escape" | "esc" => ("Escape", 27, None),
        "backspace" => ("Backspace", 8, None),
        "delete" | "del" => ("Delete", 46, None),
        "insert" => ("Insert", 45, None),
        "home" => ("Home", 36, None),
        "end" => ("End", 35, None),
        "pageup" | "page_up" => ("PageUp", 33, None),
        "pagedown" | "page_down" => ("PageDown", 34, None),
        "up" | "arrowup" => ("ArrowUp", 38, None),
        "down" | "arrowdown" => ("ArrowDown", 40, None),
        "left" | "arrowleft" => ("ArrowLeft", 37, None),
        "right" | "arrowright" => ("ArrowRight", 39, None),
        "space" => return Some((" ".into(), "Space".into(), 32, Some(" ".into()))),
        "shift" => ("Shift", 16, None),
        "ctrl" | "control" => ("Control", 17, None),
        "alt" => ("Alt", 18, None),
        "meta" | "cmd" | "super" => ("Meta", 91, None),
        _ => return None,
    };
    let code = match key {
        "Shift" | "Control" | "Alt" | "Meta" => format!("{key}Left"),
        _ => key.to_string(),
    };
    Some((key.into(), code, code_number, text.map(Into::into)))
}

fn character(name: &str, shifted: bool) -> Option<Key> {
    let mut characters = name.chars();
    let (character, None) = (characters.next()?, characters.next()) else {
        return None;
    };
    let typed = if shifted {
        character.to_ascii_uppercase()
    } else {
        character
    };
    let (code, code_number) = match character.to_ascii_uppercase() {
        letter @ 'A'..='Z' => (format!("Key{letter}"), u32::from(letter)),
        digit @ '0'..='9' => (format!("Digit{digit}"), u32::from(digit)),
        _ => (String::new(), 0),
    };
    Some((typed.into(), code, code_number, Some(typed.into())))
}

impl Press {
    /// The parameters of `Input.dispatchKeyEvent` for going down and up.
    pub(super) fn events(&self) -> [Value; 2] {
        let event = |kind: &str| {
            json!({
                "type": kind,
                "key": self.key,
                "code": self.code,
                "windowsVirtualKeyCode": self.code_number,
                "modifiers": self.modifiers,
            })
        };
        let mut down = event(if self.text.is_some() {
            "keyDown"
        } else {
            "rawKeyDown"
        });
        if let Some(text) = &self.text {
            down["text"] = text.as_str().into();
        }
        // Chrome leaves editing shortcuts to the platform's text input,
        // which these events do not pass through.
        if self.modifiers == CTRL
            && let Some(command) = match self.key.to_ascii_lowercase().as_str() {
                "a" => Some("selectAll"),
                "c" => Some("copy"),
                "x" => Some("cut"),
                "v" => Some("paste"),
                "z" => Some("undo"),
                "y" => Some("redo"),
                _ => None,
            }
        {
            down["commands"] = json!([command]);
        }
        [down, event("keyUp")]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn down(text: &str) -> Value {
        parse(text).unwrap()[0].events()[0].clone()
    }

    #[test]
    fn keys_and_chords_are_read_as_written() {
        assert_eq!(down("Return")["key"], "Enter");
        assert_eq!(down("Return")["text"], "\r");
        assert_eq!(down("a")["text"], "a");
        assert_eq!(down("shift+a")["text"], "A");
        assert_eq!(down("F5")["windowsVirtualKeyCode"], 116);
        assert_eq!(parse("Backspace Backspace").unwrap().len(), 2);

        let select_all = down("ctrl+a");
        assert_eq!(select_all["modifiers"], CTRL);
        assert_eq!(select_all["commands"][0], "selectAll");
        assert!(select_all.get("text").is_none());
    }

    #[test]
    fn plus_is_a_key_too() {
        assert_eq!(down("+")["text"], "+");
        assert_eq!(down("ctrl++")["key"], "+");
        assert_eq!(down("ctrl++")["modifiers"], CTRL);
    }

    #[test]
    fn unknown_keys_are_refused() {
        for text in ["", "  ", "ctrl+", "hyper+a", "Entr"] {
            assert!(parse(text).is_err(), "{text:?}");
        }
        assert_eq!(modifiers("ctrl+shift"), Ok(CTRL | SHIFT));
        assert!(modifiers("a").is_err());
    }
}
