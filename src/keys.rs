//! Key encoding (xterm style) and key bindings.

use std::collections::HashMap;

use smithay_client_toolkit::seat::keyboard::{Keysym, Modifiers};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Action {
    Copy,
    Paste,
    ScrollLineUp,
    ScrollLineDown,
    ScrollPageUp,
    ScrollPageDown,
    ScrollHome,
    ScrollEnd,
    IncreaseFontSize,
    DecreaseFontSize,
    ResetFontSize,
}

impl Action {
    fn parse(s: &str) -> Option<Option<Action>> {
        Some(Some(match s {
            "none" => return Some(None),
            "copy" => Action::Copy,
            "paste" => Action::Paste,
            "scroll-line-up" => Action::ScrollLineUp,
            "scroll-line-down" => Action::ScrollLineDown,
            "scroll-page-up" => Action::ScrollPageUp,
            "scroll-page-down" => Action::ScrollPageDown,
            "scroll-home" => Action::ScrollHome,
            "scroll-end" => Action::ScrollEnd,
            "increase-font-size" => Action::IncreaseFontSize,
            "decrease-font-size" => Action::DecreaseFontSize,
            "reset-font-size" => Action::ResetFontSize,
            _ => return None,
        }))
    }
}

const DEFAULTS: &[(&str, &str)] = &[
    ("ctrl+shift+c", "copy"),
    ("ctrl+shift+v", "paste"),
    ("shift+insert", "paste"),
    ("ctrl+shift+up", "scroll-line-up"),
    ("ctrl+shift+down", "scroll-line-down"),
    ("shift+page_up", "scroll-page-up"),
    ("shift+page_down", "scroll-page-down"),
    ("ctrl+shift+page_up", "scroll-page-up"),
    ("ctrl+shift+page_down", "scroll-page-down"),
    ("ctrl+shift+home", "scroll-home"),
    ("ctrl+shift+end", "scroll-end"),
    ("ctrl+shift+equal", "increase-font-size"),
    ("ctrl+shift+plus", "increase-font-size"),
    ("ctrl+shift+minus", "decrease-font-size"),
    ("ctrl+shift+backspace", "reset-font-size"),
];

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct Combo {
    ctrl: bool,
    shift: bool,
    alt: bool,
    logo: bool,
    key: u32,
}

pub struct Bindings(HashMap<Combo, Action>);

/// Folds a keysym to the one bindings are written with (lowercase).
fn fold(k: Keysym) -> u32 {
    match k.key_char() {
        Some(c) if c.is_uppercase() => Keysym::from_char(c.to_lowercase().next().unwrap_or(c)).raw(),
        _ => k.raw(),
    }
}

fn parse_combo(s: &str) -> Option<Combo> {
    let mut c = Combo { ctrl: false, shift: false, alt: false, logo: false, key: 0 };
    let mut parts: Vec<&str> = s.split('+').collect();
    // "ctrl+shift++" binds the plus key.
    if s.ends_with("++") {
        parts.truncate(parts.len() - 2);
        parts.push("plus");
    }
    let key = parts.pop()?;
    for m in parts {
        match m.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => c.ctrl = true,
            "shift" => c.shift = true,
            "alt" | "opt" => c.alt = true,
            "super" | "logo" | "cmd" => c.logo = true,
            _ => return None,
        }
    }
    let sym = xkbcommon_name(key)?;
    c.key = fold(sym);
    Some(c)
}

fn xkbcommon_name(name: &str) -> Option<Keysym> {
    let mut chars = name.chars();
    if let (Some(ch), None) = (chars.next(), chars.clone().next()) {
        return Some(Keysym::from_char(ch.to_lowercase().next().unwrap_or(ch)));
    }
    let lower = name.to_ascii_lowercase();
    let k = match lower.as_str() {
        "up" => Keysym::Up,
        "down" => Keysym::Down,
        "left" => Keysym::Left,
        "right" => Keysym::Right,
        "page_up" | "pageup" | "prior" => Keysym::Page_Up,
        "page_down" | "pagedown" | "next" => Keysym::Page_Down,
        "home" => Keysym::Home,
        "end" => Keysym::End,
        "insert" => Keysym::Insert,
        "delete" => Keysym::Delete,
        "backspace" => Keysym::BackSpace,
        "enter" | "return" => Keysym::Return,
        "tab" => Keysym::Tab,
        "escape" | "esc" => Keysym::Escape,
        "space" => Keysym::space,
        "equal" => Keysym::equal,
        "plus" => Keysym::plus,
        "minus" => Keysym::minus,
        "underscore" => Keysym::underscore,
        "comma" => Keysym::comma,
        "period" => Keysym::period,
        "slash" => Keysym::slash,
        "backslash" => Keysym::backslash,
        "bracketleft" => Keysym::bracketleft,
        "bracketright" => Keysym::bracketright,
        f if f.starts_with('f') && f[1..].parse::<u32>().is_ok_and(|n| (1..=35).contains(&n)) => {
            Keysym::new(Keysym::F1.raw() + f[1..].parse::<u32>().ok()? - 1)
        }
        _ => return None,
    };
    Some(k)
}

impl Bindings {
    /// Defaults with the config's `[keys]` on top. Returns unparsable entries.
    pub fn new(user: &HashMap<String, String>) -> (Bindings, Vec<String>) {
        let mut map = HashMap::new();
        let mut errors = Vec::new();
        for (k, v) in DEFAULTS {
            if let (Some(c), Some(Some(a))) = (parse_combo(k), Action::parse(v)) {
                map.insert(c, a);
            }
        }
        for (k, v) in user {
            match (parse_combo(k), Action::parse(v)) {
                (Some(c), Some(Some(a))) => {
                    map.insert(c, a);
                }
                (Some(c), Some(None)) => {
                    map.remove(&c);
                }
                (None, _) => errors.push(format!("keys: unknown key {k:?}")),
                (_, None) => errors.push(format!("keys: unknown action {v:?} for {k:?}")),
            }
        }
        (Bindings(map), errors)
    }

    pub fn lookup(&self, sym: Keysym, m: &Modifiers) -> Option<Action> {
        let c = Combo { ctrl: m.ctrl, shift: m.shift, alt: m.alt, logo: m.logo, key: fold(sym) };
        self.0.get(&c).copied()
    }
}

fn mod_param(m: &Modifiers) -> u8 {
    1 + m.shift as u8 + 2 * m.alt as u8 + 4 * m.ctrl as u8 + 8 * m.logo as u8
}

/// The bytes for a key press in the legacy (xterm) encoding.
pub fn encode(sym: Keysym, text: Option<&str>, m: &Modifiers, app_cursor: bool) -> Option<Vec<u8>> {
    let mp = mod_param(m);
    let csi_letter = |c: char| -> Vec<u8> {
        if mp > 1 {
            format!("\x1b[1;{mp}{c}").into_bytes()
        } else if app_cursor {
            format!("\x1bO{c}").into_bytes()
        } else {
            format!("\x1b[{c}").into_bytes()
        }
    };
    let tilde = |n: u8| -> Vec<u8> {
        if mp > 1 { format!("\x1b[{n};{mp}~").into_bytes() } else { format!("\x1b[{n}~").into_bytes() }
    };
    let ss3_f = |c: char| -> Vec<u8> {
        if mp > 1 { format!("\x1b[1;{mp}{c}").into_bytes() } else { format!("\x1bO{c}").into_bytes() }
    };
    let alt = |b: &[u8]| -> Vec<u8> {
        if m.alt {
            let mut v = vec![0x1b];
            v.extend_from_slice(b);
            v
        } else {
            b.to_vec()
        }
    };
    Some(match sym {
        Keysym::Up | Keysym::KP_Up => csi_letter('A'),
        Keysym::Down | Keysym::KP_Down => csi_letter('B'),
        Keysym::Right | Keysym::KP_Right => csi_letter('C'),
        Keysym::Left | Keysym::KP_Left => csi_letter('D'),
        Keysym::Home | Keysym::KP_Home => csi_letter('H'),
        Keysym::End | Keysym::KP_End => csi_letter('F'),
        Keysym::Insert | Keysym::KP_Insert => tilde(2),
        Keysym::Delete | Keysym::KP_Delete => tilde(3),
        Keysym::Page_Up | Keysym::KP_Page_Up => tilde(5),
        Keysym::Page_Down | Keysym::KP_Page_Down => tilde(6),
        Keysym::F1 => ss3_f('P'),
        Keysym::F2 => ss3_f('Q'),
        Keysym::F3 => ss3_f('R'),
        Keysym::F4 => ss3_f('S'),
        Keysym::F5 => tilde(15),
        Keysym::F6 => tilde(17),
        Keysym::F7 => tilde(18),
        Keysym::F8 => tilde(19),
        Keysym::F9 => tilde(20),
        Keysym::F10 => tilde(21),
        Keysym::F11 => tilde(23),
        Keysym::F12 => tilde(24),
        Keysym::BackSpace => alt(if m.ctrl { b"\x08" } else { b"\x7f" }),
        Keysym::Return | Keysym::KP_Enter => alt(b"\r"),
        Keysym::ISO_Left_Tab => b"\x1b[Z".to_vec(),
        Keysym::Tab if m.shift => b"\x1b[Z".to_vec(),
        Keysym::Tab => alt(b"\t"),
        Keysym::Escape => alt(b"\x1b"),
        Keysym::space if m.ctrl => alt(b"\0"),
        _ => {
            let text = text.filter(|t| !t.is_empty())?;
            alt(text.as_bytes())
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mods(ctrl: bool, shift: bool, alt: bool) -> Modifiers {
        Modifiers { ctrl, shift, alt, ..Modifiers::default() }
    }

    #[test]
    fn arrows() {
        assert_eq!(encode(Keysym::Up, None, &mods(false, false, false), false).unwrap(), b"\x1b[A");
        assert_eq!(encode(Keysym::Up, None, &mods(false, false, false), true).unwrap(), b"\x1bOA");
        assert_eq!(encode(Keysym::Left, None, &mods(true, false, false), true).unwrap(), b"\x1b[1;5D");
        assert_eq!(encode(Keysym::Delete, None, &mods(false, true, false), false).unwrap(), b"\x1b[3;2~");
    }

    #[test]
    fn text_and_alt() {
        assert_eq!(encode(Keysym::a, Some("a"), &mods(false, false, true), false).unwrap(), b"\x1ba");
        assert_eq!(encode(Keysym::c, Some("\x03"), &mods(true, false, false), false).unwrap(), b"\x03");
        assert_eq!(encode(Keysym::BackSpace, None, &mods(false, false, false), false).unwrap(), b"\x7f");
    }

    #[test]
    fn bindings() {
        let mut user = HashMap::new();
        user.insert("ctrl+up".to_string(), "scroll-page-up".to_string());
        user.insert("ctrl+shift+v".to_string(), "none".to_string());
        let (b, errors) = Bindings::new(&user);
        assert!(errors.is_empty());
        assert_eq!(b.lookup(Keysym::C, &mods(true, true, false)), Some(Action::Copy));
        assert_eq!(b.lookup(Keysym::Up, &mods(true, false, false)), Some(Action::ScrollPageUp));
        assert_eq!(b.lookup(Keysym::V, &mods(true, true, false)), None);
    }
}
