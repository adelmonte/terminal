//! Key encoding (legacy xterm style and the kitty keyboard protocol) and
//! key bindings.

use std::collections::HashMap;

use smithay_client_toolkit::seat::keyboard::{Keysym, Modifiers};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Dir {
    Left,
    Right,
    Up,
    Down,
}

/// Where a new window goes in its tab.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Location {
    /// After the active window.
    After,
    /// Splits the active window along its longer side.
    Split,
    /// Side by side with the active window.
    Vsplit,
    /// Above and below the active window.
    Hsplit,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LaunchKind {
    Window,
    Tab,
    OsWindow,
    /// Over the active window until it exits.
    Overlay,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Launch {
    pub kind: LaunchKind,
    pub location: Location,
    /// Start in the active window's directory, or run its ssh command again.
    pub cwd: bool,
    /// The program; empty runs the shell.
    pub command: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Resize {
    Narrower,
    Wider,
    Taller,
    Shorter,
    Reset,
}

#[derive(Clone, PartialEq, Eq, Debug)]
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
    Launch(Launch),
    CloseWindow,
    NextWindow,
    PreviousWindow,
    NthWindow(u8),
    NeighboringWindow(Dir),
    MoveWindow(Dir),
    MoveWindowForward,
    MoveWindowBackward,
    MoveWindowToTop,
    /// Cells to grow or shrink by.
    ResizeWindow(Resize, u8),
    NextLayout,
    CloseTab,
    NextTab,
    PreviousTab,
    MoveTabForward,
    MoveTabBackward,
    GotoTab(u8),
    SetTabTitle,
    StartResizingWindow,
}

fn launch(kind: LaunchKind, cwd: bool) -> Action {
    Action::Launch(Launch { kind, location: Location::After, cwd, command: Vec::new() })
}

impl Action {
    /// Parses "name arg...", with kitty's action names.
    fn parse(s: &str) -> Option<Option<Action>> {
        let mut words = s.split_whitespace();
        let name = words.next().unwrap_or("").replace('_', "-");
        let args: Vec<&str> = words.collect();
        let dir = |a: Option<&&str>| match a.copied()? {
            "left" => Some(Dir::Left),
            "right" => Some(Dir::Right),
            "up" | "top" => Some(Dir::Up),
            "down" | "bottom" => Some(Dir::Down),
            _ => None,
        };
        let number = |a: Option<&&str>| a.and_then(|n| n.parse::<u8>().ok()).filter(|&n| n > 0);
        let no_args = args.is_empty();
        let action = match name.as_str() {
            "none" if no_args => return Some(None),
            "copy" | "copy-to-clipboard" => Action::Copy,
            "paste" | "paste-from-clipboard" => Action::Paste,
            "scroll-line-up" => Action::ScrollLineUp,
            "scroll-line-down" => Action::ScrollLineDown,
            "scroll-page-up" => Action::ScrollPageUp,
            "scroll-page-down" => Action::ScrollPageDown,
            "scroll-home" => Action::ScrollHome,
            "scroll-end" => Action::ScrollEnd,
            "increase-font-size" => Action::IncreaseFontSize,
            "decrease-font-size" => Action::DecreaseFontSize,
            "reset-font-size" => Action::ResetFontSize,
            "new-window" => launch(LaunchKind::Window, false),
            "new-window-with-cwd" => launch(LaunchKind::Window, true),
            "new-tab" => launch(LaunchKind::Tab, false),
            "new-tab-with-cwd" => launch(LaunchKind::Tab, true),
            "new-os-window" => launch(LaunchKind::OsWindow, false),
            "new-os-window-with-cwd" => launch(LaunchKind::OsWindow, true),
            "launch" => {
                let mut l = Launch { kind: LaunchKind::Window, location: Location::After, cwd: false, command: Vec::new() };
                for (i, a) in args.iter().enumerate() {
                    if !a.starts_with("--") {
                        l.command = args[i..].iter().map(|s| s.to_string()).collect();
                        break;
                    }
                    let (k, v) = a.split_once('=')?;
                    match (k, v) {
                        ("--type", "window") => l.kind = LaunchKind::Window,
                        ("--type", "tab") => l.kind = LaunchKind::Tab,
                        ("--type", "os-window") => l.kind = LaunchKind::OsWindow,
                        ("--type", "overlay") => l.kind = LaunchKind::Overlay,
                        ("--location", "after" | "default" | "neighbor") => l.location = Location::After,
                        ("--location", "split") => l.location = Location::Split,
                        ("--location", "vsplit") => l.location = Location::Vsplit,
                        ("--location", "hsplit") => l.location = Location::Hsplit,
                        ("--cwd", "current") => l.cwd = true,
                        _ => return None,
                    }
                }
                return Some(Some(Action::Launch(l)));
            }
            "close-window" => Action::CloseWindow,
            "next-window" => Action::NextWindow,
            "previous-window" => Action::PreviousWindow,
            "nth-window" => return Some(Some(Action::NthWindow(number(args.first())?))).filter(|_| args.len() == 1),
            "first-window" => Action::NthWindow(1),
            "second-window" => Action::NthWindow(2),
            "third-window" => Action::NthWindow(3),
            "fourth-window" => Action::NthWindow(4),
            "fifth-window" => Action::NthWindow(5),
            "sixth-window" => Action::NthWindow(6),
            "seventh-window" => Action::NthWindow(7),
            "eighth-window" => Action::NthWindow(8),
            "ninth-window" => Action::NthWindow(9),
            "tenth-window" => Action::NthWindow(10),
            "neighboring-window" if args.len() == 1 => return Some(Some(Action::NeighboringWindow(dir(args.first())?))),
            "move-window" if args.len() == 1 => return Some(Some(Action::MoveWindow(dir(args.first())?))),
            "move-window-forward" => Action::MoveWindowForward,
            "move-window-backward" => Action::MoveWindowBackward,
            "move-window-to-top" => Action::MoveWindowToTop,
            "resize-window" if (1..=2).contains(&args.len()) => {
                let r = match args[0] {
                    "narrower" => Resize::Narrower,
                    "wider" => Resize::Wider,
                    "taller" => Resize::Taller,
                    "shorter" => Resize::Shorter,
                    "reset" => Resize::Reset,
                    _ => return None,
                };
                let n = if args.len() == 2 { number(args.get(1))? } else { 1 };
                return Some(Some(Action::ResizeWindow(r, n)));
            }
            "next-layout" => Action::NextLayout,
            "close-tab" => Action::CloseTab,
            "next-tab" => Action::NextTab,
            "previous-tab" => Action::PreviousTab,
            "move-tab-forward" => Action::MoveTabForward,
            "move-tab-backward" => Action::MoveTabBackward,
            "set-tab-title" => Action::SetTabTitle,
            "start-resizing-window" => Action::StartResizingWindow,
            "goto-tab" if args.len() == 1 => return Some(Some(Action::GotoTab(number(args.first())?))),
            _ => return None,
        };
        no_args.then_some(Some(action))
    }
}

/// kitty's default shortcuts.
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
    ("ctrl+shift+enter", "new-window"),
    ("ctrl+shift+n", "new-os-window"),
    ("ctrl+shift+w", "close-window"),
    ("ctrl+shift+bracketright", "next-window"),
    ("ctrl+shift+bracketleft", "previous-window"),
    ("ctrl+shift+f", "move-window-forward"),
    ("ctrl+shift+b", "move-window-backward"),
    ("ctrl+shift+grave", "move-window-to-top"),
    ("ctrl+shift+1", "nth-window 1"),
    ("ctrl+shift+2", "nth-window 2"),
    ("ctrl+shift+3", "nth-window 3"),
    ("ctrl+shift+4", "nth-window 4"),
    ("ctrl+shift+5", "nth-window 5"),
    ("ctrl+shift+6", "nth-window 6"),
    ("ctrl+shift+7", "nth-window 7"),
    ("ctrl+shift+8", "nth-window 8"),
    ("ctrl+shift+9", "nth-window 9"),
    ("ctrl+shift+0", "nth-window 10"),
    ("ctrl+shift+l", "next-layout"),
    ("ctrl+shift+t", "new-tab"),
    ("ctrl+shift+q", "close-tab"),
    ("ctrl+shift+right", "next-tab"),
    ("ctrl+tab", "next-tab"),
    ("ctrl+shift+left", "previous-tab"),
    ("ctrl+shift+tab", "previous-tab"),
    ("ctrl+shift+period", "move-tab-forward"),
    ("ctrl+shift+comma", "move-tab-backward"),
    ("ctrl+shift+alt+t", "set-tab-title"),
    ("ctrl+shift+r", "start-resizing-window"),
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
        "grave" => Keysym::grave,
        "semicolon" => Keysym::semicolon,
        "apostrophe" => Keysym::apostrophe,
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

    /// The action for a key, tried as its symbol and then as its unshifted
    /// symbol (ctrl+shift+bracketright also matches ctrl+shift+braceright).
    pub fn lookup(&self, syms: &[Keysym], m: &Modifiers) -> Option<Action> {
        syms.iter().find_map(|&sym| {
            let c = Combo { ctrl: m.ctrl, shift: m.shift, alt: m.alt, logo: m.logo, key: fold(sym) };
            self.0.get(&c).cloned()
        })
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

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum KeyKind {
    Press,
    Repeat,
    Release,
}

/// A key event for the kitty keyboard protocol.
pub struct KeyInput<'a> {
    /// The keysym with modifiers applied, as the compositor's keymap gives it.
    pub sym: Keysym,
    /// The key's unshifted keysym in the active layout.
    pub base: Option<Keysym>,
    /// The key's keysym in the US layout (the "base layout key").
    pub us: Option<Keysym>,
    pub text: Option<&'a str>,
    pub mods: Modifiers,
    pub kind: KeyKind,
}

const SHIFT: u32 = 1;
const ALT: u32 = 2;
const CTRL: u32 = 4;
const SUPER: u32 = 8;
const CAPS: u32 = 64;
const NUM: u32 = 128;

/// The kitty protocol number of a functional key and its final byte.
fn functional(sym: Keysym) -> Option<(u32, char)> {
    let u = |n| Some((n, 'u'));
    match sym {
        Keysym::Escape => u(27),
        Keysym::Return => u(13),
        Keysym::Tab | Keysym::ISO_Left_Tab => u(9),
        Keysym::BackSpace => u(127),
        Keysym::Insert => Some((2, '~')),
        Keysym::Delete => Some((3, '~')),
        Keysym::Left => Some((1, 'D')),
        Keysym::Right => Some((1, 'C')),
        Keysym::Up => Some((1, 'A')),
        Keysym::Down => Some((1, 'B')),
        Keysym::Page_Up => Some((5, '~')),
        Keysym::Page_Down => Some((6, '~')),
        Keysym::Home => Some((1, 'H')),
        Keysym::End => Some((1, 'F')),
        Keysym::Caps_Lock => u(57358),
        Keysym::Scroll_Lock => u(57359),
        Keysym::Num_Lock => u(57360),
        Keysym::Print => u(57361),
        Keysym::Pause => u(57362),
        Keysym::Menu => u(57363),
        Keysym::F1 => Some((1, 'P')),
        Keysym::F2 => Some((1, 'Q')),
        Keysym::F3 => Some((13, '~')),
        Keysym::F4 => Some((1, 'S')),
        Keysym::F5 => Some((15, '~')),
        Keysym::F6 => Some((17, '~')),
        Keysym::F7 => Some((18, '~')),
        Keysym::F8 => Some((19, '~')),
        Keysym::F9 => Some((20, '~')),
        Keysym::F10 => Some((21, '~')),
        Keysym::F11 => Some((23, '~')),
        Keysym::F12 => Some((24, '~')),
        s if (Keysym::F13.raw()..=Keysym::F35.raw()).contains(&s.raw()) => u(57376 + s.raw() - Keysym::F13.raw()),
        s if (Keysym::KP_0.raw()..=Keysym::KP_9.raw()).contains(&s.raw()) => u(57399 + s.raw() - Keysym::KP_0.raw()),
        Keysym::KP_Decimal => u(57409),
        Keysym::KP_Divide => u(57410),
        Keysym::KP_Multiply => u(57411),
        Keysym::KP_Subtract => u(57412),
        Keysym::KP_Add => u(57413),
        Keysym::KP_Enter => u(57414),
        Keysym::KP_Equal => u(57415),
        Keysym::KP_Separator => u(57416),
        Keysym::KP_Left => u(57417),
        Keysym::KP_Right => u(57418),
        Keysym::KP_Up => u(57419),
        Keysym::KP_Down => u(57420),
        Keysym::KP_Prior => u(57421),
        Keysym::KP_Next => u(57422),
        Keysym::KP_Home => u(57423),
        Keysym::KP_End => u(57424),
        Keysym::KP_Insert => u(57425),
        Keysym::KP_Delete => u(57426),
        Keysym::KP_Begin => u(57427),
        Keysym::XF86_AudioPlay => u(57428),
        Keysym::XF86_AudioPause => u(57429),
        Keysym::XF86_AudioStop => u(57432),
        Keysym::XF86_AudioForward => u(57433),
        Keysym::XF86_AudioRewind => u(57434),
        Keysym::XF86_AudioNext => u(57435),
        Keysym::XF86_AudioPrev => u(57436),
        Keysym::XF86_AudioRecord => u(57437),
        Keysym::XF86_AudioLowerVolume => u(57438),
        Keysym::XF86_AudioRaiseVolume => u(57439),
        Keysym::XF86_AudioMute => u(57440),
        Keysym::Shift_L => u(57441),
        Keysym::Control_L => u(57442),
        Keysym::Alt_L => u(57443),
        Keysym::Super_L => u(57444),
        Keysym::Hyper_L => u(57445),
        Keysym::Meta_L => u(57446),
        Keysym::Shift_R => u(57447),
        Keysym::Control_R => u(57448),
        Keysym::Alt_R => u(57449),
        Keysym::Super_R => u(57450),
        Keysym::Hyper_R => u(57451),
        Keysym::Meta_R => u(57452),
        Keysym::ISO_Level3_Shift => u(57453),
        Keysym::ISO_Level5_Shift => u(57454),
        _ => None,
    }
}

/// The modifier bit a modifier key itself sets.
fn modifier_bit(sym: Keysym) -> Option<u32> {
    Some(match sym {
        Keysym::Shift_L | Keysym::Shift_R => SHIFT,
        Keysym::Control_L | Keysym::Control_R => CTRL,
        Keysym::Alt_L | Keysym::Alt_R | Keysym::Meta_L | Keysym::Meta_R => ALT,
        Keysym::Super_L | Keysym::Super_R => SUPER,
        Keysym::Caps_Lock => CAPS,
        Keysym::Num_Lock => NUM,
        Keysym::Hyper_L | Keysym::Hyper_R | Keysym::ISO_Level3_Shift | Keysym::ISO_Level5_Shift => 0,
        _ => return None,
    })
}

fn is_keypad(sym: Keysym) -> bool {
    (Keysym::KP_Space.raw()..=Keysym::KP_Equal.raw()).contains(&sym.raw())
}

fn code_of(sym: Keysym) -> Option<u32> {
    let c = sym.key_char().filter(|c| !c.is_control())?;
    Some(c.to_lowercase().next().unwrap_or(c) as u32)
}

/// The bytes for a key event under the kitty keyboard protocol with
/// `flags` (non-zero) in effect.
pub fn encode_kitty(k: &KeyInput, flags: u8, app_cursor: bool) -> Option<Vec<u8>> {
    let all = flags & 8 != 0;
    let release = k.kind == KeyKind::Release;
    if release && flags & 2 == 0 {
        return None;
    }
    let mut m = 0;
    let mo = &k.mods;
    for (on, bit) in [(mo.shift, SHIFT), (mo.alt, ALT), (mo.ctrl, CTRL), (mo.logo, SUPER), (mo.caps_lock, CAPS), (mo.num_lock, NUM)] {
        if on {
            m |= bit;
        }
    }
    // A modifier key's own bit as it is after the event.
    if let Some(bit) = modifier_bit(k.sym) {
        if !all {
            return None;
        }
        if release { m &= !bit } else { m |= bit }
    }
    let plain = m & !(SHIFT | CAPS | NUM) == 0;
    let text = k.text.filter(|t| !t.is_empty() && !t.chars().any(char::is_control));
    let func = functional(k.sym);
    if !all {
        // Text keys send their text; only a release needs an escape code.
        if text.is_some() && !release && plain && (func.is_none() || is_keypad(k.sym)) {
            return text.map(|t| t.as_bytes().to_vec());
        }
        if m & !(CAPS | NUM) == 0 {
            match k.sym {
                Keysym::Return => return (!release).then(|| b"\r".to_vec()),
                Keysym::Tab => return (!release).then(|| b"\t".to_vec()),
                Keysym::BackSpace => return (!release).then(|| b"\x7f".to_vec()),
                _ => {}
            }
        }
    }
    // Lock modifiers are not reported for text keys unless all keys are.
    if !all && func.is_none() && code_of(k.sym).is_some() {
        m &= !(CAPS | NUM);
    }
    let event = match k.kind {
        _ if flags & 2 == 0 => 1,
        KeyKind::Press => 1,
        KeyKind::Repeat => 2,
        KeyKind::Release => 3,
    };
    let modp = m + 1;
    let mods_field = |force: bool| -> String {
        match (modp, event) {
            // An empty field when only the text field follows.
            (1, 1) => if force { ";".into() } else { String::new() },
            (_, 1) => format!(";{modp}"),
            _ => format!(";{modp}:{event}"),
        }
    };
    let (num, last) = match func {
        Some(f) => f,
        None => {
            let code = k.base.and_then(code_of).or_else(|| code_of(k.sym));
            match code {
                Some(c) => (c, 'u'),
                // Text with no key behind it (composed characters).
                None => return text.filter(|_| !release).map(|t| t.as_bytes().to_vec()),
            }
        }
    };
    let out = match last {
        'u' => {
            let mut key = num.to_string();
            if flags & 4 != 0 && func.is_none() {
                let shifted = code_of(k.sym).and(k.sym.key_char()).map(|c| c as u32).filter(|&c| m & SHIFT != 0 && c != num);
                let us = k.us.and_then(code_of).filter(|&c| c != num);
                match (shifted, us) {
                    (Some(s), Some(b)) => key.push_str(&format!(":{s}:{b}")),
                    (Some(s), None) => key.push_str(&format!(":{s}")),
                    (None, Some(b)) => key.push_str(&format!("::{b}")),
                    (None, None) => {}
                }
            }
            let text_field = match text {
                Some(t) if all && flags & 16 != 0 && !release => {
                    Some(t.chars().map(|c| (c as u32).to_string()).collect::<Vec<_>>().join(":"))
                }
                _ => None,
            };
            match text_field {
                Some(t) => format!("\x1b[{key}{};{t}u", mods_field(true)),
                None => format!("\x1b[{key}{}u", mods_field(false)),
            }
        }
        '~' => format!("\x1b[{num}{}~", mods_field(false)),
        letter => {
            if modp == 1 && event == 1 {
                let ss3 = matches!(letter, 'P' | 'Q' | 'S') || app_cursor;
                if ss3 && !all { format!("\x1bO{letter}") } else { format!("\x1b[{letter}") }
            } else {
                format!("\x1b[1{}{letter}", mods_field(true))
            }
        }
    };
    Some(out.into_bytes())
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

    fn kitty(sym: Keysym, text: Option<&str>, m: Modifiers, kind: KeyKind, flags: u8) -> Option<String> {
        let base = sym.key_char().map(|c| Keysym::from_char(c.to_lowercase().next().unwrap()));
        let k = KeyInput { sym, base, us: base, text, mods: m, kind };
        encode_kitty(&k, flags, false).map(|b| String::from_utf8(b).unwrap())
    }

    #[test]
    fn kitty_disambiguate() {
        let none = mods(false, false, false);
        let p = KeyKind::Press;
        assert_eq!(kitty(Keysym::a, Some("a"), none, p, 1).as_deref(), Some("a"));
        assert_eq!(kitty(Keysym::A, Some("A"), mods(false, true, false), p, 1).as_deref(), Some("A"));
        assert_eq!(kitty(Keysym::c, Some("\x03"), mods(true, false, false), p, 1).as_deref(), Some("\x1b[99;5u"));
        assert_eq!(kitty(Keysym::a, Some("a"), mods(false, false, true), p, 1).as_deref(), Some("\x1b[97;3u"));
        assert_eq!(kitty(Keysym::Escape, Some("\x1b"), none, p, 1).as_deref(), Some("\x1b[27u"));
        assert_eq!(kitty(Keysym::Return, Some("\r"), none, p, 1).as_deref(), Some("\r"));
        assert_eq!(kitty(Keysym::Return, Some("\r"), mods(false, true, false), p, 1).as_deref(), Some("\x1b[13;2u"));
        assert_eq!(kitty(Keysym::Up, None, none, p, 1).as_deref(), Some("\x1b[A"));
        assert_eq!(kitty(Keysym::Up, None, mods(true, false, false), p, 1).as_deref(), Some("\x1b[1;5A"));
        assert_eq!(kitty(Keysym::F5, None, none, p, 1).as_deref(), Some("\x1b[15~"));
        assert_eq!(kitty(Keysym::Shift_L, None, none, p, 1), None);
        assert_eq!(kitty(Keysym::a, Some("a"), none, KeyKind::Release, 1), None);
        assert_eq!(kitty(Keysym::a, None, none, KeyKind::Release, 3).as_deref(), Some("\x1b[97;1:3u"));
        assert_eq!(kitty(Keysym::a, Some("a"), none, KeyKind::Repeat, 3).as_deref(), Some("a"));
        assert_eq!(kitty(Keysym::Return, None, none, KeyKind::Release, 3), None);
    }

    #[test]
    fn kitty_events_and_all_keys() {
        let none = mods(false, false, false);
        assert_eq!(kitty(Keysym::a, Some("a"), none, KeyKind::Press, 8).as_deref(), Some("\x1b[97u"));
        assert_eq!(kitty(Keysym::a, None, none, KeyKind::Release, 10).as_deref(), Some("\x1b[97;1:3u"));
        assert_eq!(kitty(Keysym::a, Some("a"), none, KeyKind::Repeat, 11).as_deref(), Some("\x1b[97;1:2u"));
        assert_eq!(kitty(Keysym::Return, Some("\r"), none, KeyKind::Press, 8).as_deref(), Some("\x1b[13u"));
        assert_eq!(kitty(Keysym::Shift_L, None, none, KeyKind::Press, 8).as_deref(), Some("\x1b[57441;2u"));
        assert_eq!(
            kitty(Keysym::A, Some("A"), mods(false, true, false), KeyKind::Press, 8 | 4 | 16).as_deref(),
            Some("\x1b[97:65;2;65u")
        );
        assert_eq!(kitty(Keysym::Left, None, none, KeyKind::Release, 3).as_deref(), Some("\x1b[1;1:3D"));
    }

    #[test]
    fn bindings() {
        let mut user = HashMap::new();
        user.insert("ctrl+up".to_string(), "scroll-page-up".to_string());
        user.insert("ctrl+shift+v".to_string(), "none".to_string());
        user.insert("ctrl+shift+alt+backslash".to_string(), "launch --location=vsplit".to_string());
        user.insert("ctrl+shift+left".to_string(), "neighboring_window left".to_string());
        user.insert("ctrl+home".to_string(), "resize_window reset".to_string());
        let (b, errors) = Bindings::new(&user);
        assert!(errors.is_empty(), "{errors:?}");
        let cs = mods(true, true, false);
        assert_eq!(b.lookup(&[Keysym::C], &cs), Some(Action::Copy));
        assert_eq!(b.lookup(&[Keysym::Up], &mods(true, false, false)), Some(Action::ScrollPageUp));
        assert_eq!(b.lookup(&[Keysym::V], &cs), None);
        assert_eq!(b.lookup(&[Keysym::braceright, Keysym::bracketright], &cs), Some(Action::NextWindow));
        assert_eq!(b.lookup(&[Keysym::exclam, Keysym::_1], &cs), Some(Action::NthWindow(1)));
        assert_eq!(b.lookup(&[Keysym::Left], &cs), Some(Action::NeighboringWindow(Dir::Left)));
        assert_eq!(b.lookup(&[Keysym::Home], &mods(true, false, false)), Some(Action::ResizeWindow(Resize::Reset, 1)));
        let mut csa = cs;
        csa.alt = true;
        assert_eq!(
            b.lookup(&[Keysym::bar, Keysym::backslash], &csa),
            Some(Action::Launch(Launch { kind: LaunchKind::Window, location: Location::Vsplit, cwd: false, command: Vec::new() }))
        );
        let mut bad = HashMap::new();
        bad.insert("ctrl+x".to_string(), "launch --location=nowhere".to_string());
        bad.insert("ctrl+y".to_string(), "copy extra".to_string());
        let (b2, _) = Bindings::new(&HashMap::from([("f1".to_string(), "launch --type=overlay --cwd=current bat -p x".to_string())]));
        assert_eq!(
            b2.lookup(&[Keysym::F1], &mods(false, false, false)),
            Some(Action::Launch(Launch { kind: LaunchKind::Overlay, location: Location::After, cwd: true, command: vec!["bat".into(), "-p".into(), "x".into()] }))
        );
        assert_eq!(Bindings::new(&bad).1.len(), 2);
    }
}
