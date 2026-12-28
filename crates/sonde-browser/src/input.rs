//! Keyboard and mouse events in CDP terms.

use serde_json::{Value, json};
use sonde_proto::{InputEvent, MouseButton, SondeError, SondeResult};

pub(crate) const ALT: u8 = 1;
pub(crate) const CTRL: u8 = 2;
pub(crate) const META: u8 = 4;
pub(crate) const SHIFT: u8 = 8;

type Command = (&'static str, Value);

fn button(b: MouseButton) -> (&'static str, u8) {
    match b {
        MouseButton::None => ("none", 0),
        MouseButton::Left => ("left", 1),
        MouseButton::Right => ("right", 2),
        MouseButton::Middle => ("middle", 4),
    }
}

pub(crate) fn mouse(kind: &str, x: f64, y: f64, b: MouseButton, clicks: u8) -> Command {
    let (name, mask) = button(b);
    (
        "Input.dispatchMouseEvent",
        json!({
            "type": kind, "x": x, "y": y, "button": name,
            "buttons": if kind == "mouseReleased" { 0 } else { mask },
            "clickCount": clicks,
        }),
    )
}

pub(crate) fn wheel(x: f64, y: f64, delta_x: f64, delta_y: f64) -> Command {
    (
        "Input.dispatchMouseEvent",
        json!({"type": "mouseWheel", "x": x, "y": y, "deltaX": delta_x, "deltaY": delta_y}),
    )
}

/// Windows virtual key codes, which pages read as `keyCode`.
fn virtual_key(key: &str, code: &str) -> u32 {
    let named = match key {
        "Backspace" => 8,
        "Tab" => 9,
        "Enter" => 13,
        "Shift" => 16,
        "Control" => 17,
        "Alt" => 18,
        "Pause" => 19,
        "CapsLock" => 20,
        "Escape" => 27,
        " " => 32,
        "PageUp" => 33,
        "PageDown" => 34,
        "End" => 35,
        "Home" => 36,
        "ArrowLeft" => 37,
        "ArrowUp" => 38,
        "ArrowRight" => 39,
        "ArrowDown" => 40,
        "Insert" => 45,
        "Delete" => 46,
        "Meta" => 91,
        "ContextMenu" => 93,
        _ => 0,
    };
    if named != 0 {
        return named;
    }
    if let Some(n) = key.strip_prefix('F').and_then(|n| n.parse::<u32>().ok())
        && (1..=24).contains(&n)
    {
        return 111 + n;
    }
    // Letters and digits: the physical key, else the character itself.
    let from_code = code
        .strip_prefix("Key")
        .or_else(|| code.strip_prefix("Digit"))
        .unwrap_or(key);
    match from_code.as_bytes() {
        [c] if c.is_ascii_alphanumeric() => u32::from(c.to_ascii_uppercase()),
        _ => 0,
    }
}

/// The text a key press types, if any.
fn typed_text(key: &str, modifiers: u8) -> Option<&str> {
    if key == "Enter" {
        return Some("\r");
    }
    let mut chars = key.chars();
    let c = chars.next().filter(|_| chars.next().is_none())?;
    let shortcut = modifiers & (ALT | CTRL | META);
    // AltGr arrives as Ctrl+Alt, a Mac's Option as Alt. Both type symbols such as "@".
    let composed = (shortcut == ALT || shortcut == ALT | CTRL) && !c.is_ascii_alphanumeric();
    (shortcut == 0 || composed).then_some(key)
}

pub(crate) fn key(down: bool, key: &str, code: &str, modifiers: u8) -> Command {
    let text = typed_text(key, modifiers).filter(|_| down);
    // With the modifier still set, Chromium would treat a composed symbol as a shortcut.
    let modifiers = if text.is_some() {
        modifiers & SHIFT
    } else {
        modifiers
    };
    let mut params = json!({
        "type": match (down, text) {
            (true, Some(_)) => "keyDown",
            (true, None) => "rawKeyDown",
            (false, _) => "keyUp",
        },
        "key": key,
        "code": code,
        "modifiers": modifiers,
        "windowsVirtualKeyCode": virtual_key(key, code),
    });
    if let Some(t) = text {
        params["text"] = t.into();
    }
    ("Input.dispatchKeyEvent", params)
}

pub(crate) fn insert_text(text: &str) -> Command {
    ("Input.insertText", json!({ "text": text }))
}

/// Translate a human's input. Errors never repeat it.
pub(crate) fn command(event: &InputEvent) -> SondeResult<Command> {
    let finite = |values: &[f64]| {
        if values.iter().all(|v| v.is_finite()) {
            Ok(())
        } else {
            Err(SondeError::invalid("coordinates must be finite numbers"))
        }
    };
    Ok(match event {
        InputEvent::MouseMove { x, y, buttons_down } => {
            finite(&[*x, *y])?;
            mouse("mouseMoved", *x, *y, *buttons_down, 0)
        }
        InputEvent::MouseDown {
            x,
            y,
            button,
            click_count,
        } => {
            finite(&[*x, *y])?;
            mouse("mousePressed", *x, *y, *button, (*click_count).max(1))
        }
        InputEvent::MouseUp {
            x,
            y,
            button,
            click_count,
        } => {
            finite(&[*x, *y])?;
            mouse("mouseReleased", *x, *y, *button, (*click_count).max(1))
        }
        InputEvent::Scroll {
            x,
            y,
            delta_x,
            delta_y,
        } => {
            finite(&[*x, *y, *delta_x, *delta_y])?;
            wheel(*x, *y, *delta_x, *delta_y)
        }
        InputEvent::KeyDown {
            key: k,
            code,
            modifiers,
        } => key(true, k.expose(), code.expose(), modifiers & 15),
        InputEvent::KeyUp {
            key: k,
            code,
            modifiers,
        } => key(false, k.expose(), code.expose(), modifiers & 15),
        InputEvent::Text { text } => insert_text(text.expose()),
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Chord {
    pub key: String,
    pub code: String,
    pub modifiers: u8,
}

const NAMED: [&str; 18] = [
    "Backspace",
    "Tab",
    "Enter",
    "Escape",
    "PageUp",
    "PageDown",
    "End",
    "Home",
    "ArrowLeft",
    "ArrowUp",
    "ArrowRight",
    "ArrowDown",
    "Insert",
    "Delete",
    "Shift",
    "Control",
    "Alt",
    "Meta",
];

/// Parse `Enter`, `a`, `Control+Shift+K` or `Control++`.
pub(crate) fn parse_chord(input: &str) -> SondeResult<Chord> {
    let bad = || {
        SondeError::invalid("unknown key")
            .with_fix("Use a character, a name such as Enter or ArrowDown, or Control+A.")
    };
    let (prefix, last) = match input.strip_suffix('+') {
        Some("") => ("", "+"),
        Some(rest) => (rest.strip_suffix('+').ok_or_else(bad)?, "+"),
        None => input.rsplit_once('+').unwrap_or(("", input)),
    };
    let mut modifiers = 0;
    for m in prefix.split('+').filter(|_| !prefix.is_empty()) {
        modifiers |= match m.to_ascii_lowercase().as_str() {
            "alt" | "option" => ALT,
            "control" | "ctrl" | "controlormeta" => CTRL,
            "meta" | "cmd" | "command" => META,
            "shift" => SHIFT,
            _ => return Err(bad()),
        };
    }
    let mut chars = last.chars();
    let (key, code) = match (chars.next(), chars.next()) {
        (Some(c), None) => {
            let key = if modifiers & SHIFT != 0 {
                c.to_uppercase().to_string()
            } else {
                c.to_string()
            };
            let code = match c {
                'a'..='z' | 'A'..='Z' => format!("Key{}", c.to_ascii_uppercase()),
                '0'..='9' => format!("Digit{c}"),
                ' ' => "Space".to_owned(),
                _ => String::new(),
            };
            (key, code)
        }
        (Some(_), Some(_)) => {
            let lower = last.to_ascii_lowercase();
            let alias = match lower.as_str() {
                "space" => return Ok(space(modifiers)),
                "esc" => "escape",
                "return" => "enter",
                "del" => "delete",
                "ctrl" => "control",
                "up" => "arrowup",
                "down" => "arrowdown",
                "left" => "arrowleft",
                "right" => "arrowright",
                other => other,
            };
            let function = alias
                .strip_prefix('f')
                .and_then(|n| n.parse::<u8>().ok())
                .filter(|n| (1..=24).contains(n))
                .map(|n| format!("F{n}"));
            let key = function
                .or_else(|| {
                    let known = NAMED.iter().find(|n| n.eq_ignore_ascii_case(alias));
                    known.map(|n| (*n).to_owned())
                })
                .ok_or_else(bad)?;
            let code = match key.as_str() {
                "Shift" | "Control" | "Alt" | "Meta" => format!("{key}Left"),
                _ => key.clone(),
            };
            (key, code)
        }
        _ => return Err(bad()),
    };
    Ok(Chord {
        key,
        code,
        modifiers,
    })
}

fn space(modifiers: u8) -> Chord {
    Chord {
        key: " ".into(),
        code: "Space".into(),
        modifiers,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn press(chord: &str) -> Value {
        let c = parse_chord(chord).unwrap();
        key(true, &c.key, &c.code, c.modifiers).1
    }

    #[test]
    fn chords() {
        let enter = press("Enter");
        assert_eq!(enter["text"], "\r");
        assert_eq!(enter["windowsVirtualKeyCode"], 13);
        let select_all = press("Control+a");
        assert_eq!(select_all["type"], "rawKeyDown");
        assert_eq!(select_all["modifiers"], 2);
        assert_eq!(select_all["windowsVirtualKeyCode"], 65);
        assert!(select_all.get("text").is_none());
        assert_eq!(press("Shift+k")["text"], "K");
        assert_eq!(press("+")["text"], "+");
        assert_eq!(press("Control++")["key"], "+");
        assert_eq!(press("esc")["key"], "Escape");
        assert_eq!(press("F5")["windowsVirtualKeyCode"], 116);
        assert_eq!(press("Space")["text"], " ");
        for bad in ["", "Contrl+a", "Nope", "a+", "F99", "Control+"] {
            assert!(parse_chord(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn composed_symbols_are_typed() {
        // AltGr+Q on a German keyboard.
        let (_, p) = key(true, "@", "KeyQ", CTRL | ALT);
        assert_eq!((&p["text"], &p["modifiers"]), (&json!("@"), &json!(0)));
        // A real shortcut stays one.
        let (_, p) = key(true, "q", "KeyQ", CTRL | ALT);
        assert!(p.get("text").is_none());
        assert_eq!(p["modifiers"], 3);
    }

    #[test]
    fn mouse_events() {
        let down = InputEvent::MouseDown {
            x: 1.0,
            y: 2.0,
            button: MouseButton::Right,
            click_count: 0,
        };
        let (method, p) = command(&down).unwrap();
        assert_eq!(method, "Input.dispatchMouseEvent");
        assert_eq!(
            p,
            json!({"type": "mousePressed", "x": 1.0, "y": 2.0, "button": "right",
                   "buttons": 2, "clickCount": 1})
        );
        let nan = InputEvent::MouseMove {
            x: f64::NAN,
            y: 0.0,
            buttons_down: MouseButton::None,
        };
        assert!(command(&nan).is_err());
    }

    proptest! {
        #[test]
        fn parsing_never_panics(s in ".{0,24}") {
            let _ = parse_chord(&s);
        }

        #[test]
        fn a_chord_keeps_its_modifiers_and_key(mask in 0u8..16, c in "[a-z0-9]") {
            let mut s = String::new();
            for (bit, name) in [(ALT, "Alt+"), (CTRL, "Control+"), (META, "Meta+"), (SHIFT, "Shift+")] {
                if mask & bit != 0 {
                    s.push_str(name);
                }
            }
            s.push_str(&c);
            let chord = parse_chord(&s).unwrap();
            prop_assert_eq!(chord.modifiers, mask);
            prop_assert_eq!(chord.key.to_lowercase(), c);
        }

        #[test]
        fn text_is_typed_exactly_when_no_shortcut_is_held(c in "[a-zA-Z0-9]", mods in 0u8..16) {
            let (_, p) = key(true, &c, "", mods);
            prop_assert_eq!(p.get("text").is_some(), mods & (ALT | CTRL | META) == 0);
        }
    }
}
