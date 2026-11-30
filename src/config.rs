//! `~/.config/terminal/config.toml`, plus `-o key=value` overrides.

use std::collections::HashMap;
use std::path::PathBuf;

use serde::{Deserialize, Deserializer};

use crate::layout::Kind;
use crate::term::{parse_color, Palette, Rgb};

#[derive(Deserialize, Debug, Clone)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct Config {
    /// The program to run; default `$SHELL`.
    pub shell: Option<String>,
    pub scrollback_lines: usize,
    pub font: Font,
    pub window: Window,
    pub cursor: Cursor,
    pub mouse: Mouse,
    pub colors: Colors,
    pub links: Links,
    /// How clicked links open, by URL scheme and file type; the first match
    /// wins, and `links.open-command` handles the rest.
    pub open_actions: Vec<OpenAction>,
    pub bell: Bell,
    pub scrollbar: Scrollbar,
    pub tab_bar: TabBar,
    /// Layouts `next-layout` cycles through; the first is where new tabs start.
    pub enabled_layouts: Vec<Kind>,
    /// Key combination ("ctrl+shift+c") to action ("copy"); "none" unbinds a default.
    pub keys: HashMap<String, String>,
}

impl Default for Config {
    fn default() -> Config {
        Config {
            shell: None,
            scrollback_lines: 10_000,
            font: Font::default(),
            window: Window::default(),
            cursor: Cursor::default(),
            mouse: Mouse::default(),
            colors: Colors::default(),
            links: Links::default(),
            open_actions: Vec::new(),
            bell: Bell::default(),
            scrollbar: Scrollbar::default(),
            tab_bar: TabBar::default(),
            enabled_layouts: vec![Kind::Splits, Kind::Vertical, Kind::Horizontal, Kind::Grid, Kind::Stack],
            keys: HashMap::new(),
        }
    }
}

#[derive(Deserialize, Debug, Clone)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct Font {
    pub family: String,
    pub style: String,
    pub bold_style: String,
    pub italic_style: String,
    pub bold_italic_style: String,
    /// Points.
    pub size: f32,
    /// Added to the cell height, in device pixels.
    pub adjust_line_height: i32,
    /// Added to the cell width, in device pixels.
    pub adjust_column_width: i32,
}

impl Default for Font {
    fn default() -> Font {
        Font {
            family: "monospace".into(),
            style: "Regular".into(),
            bold_style: "Bold".into(),
            italic_style: "Italic".into(),
            bold_italic_style: "Bold Italic".into(),
            size: 11.0,
            adjust_line_height: 0,
            adjust_column_width: 0,
        }
    }
}

#[derive(Deserialize, Debug, Clone)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct Window {
    /// Space between the text and the border of each window, in logical
    /// pixels.
    pub padding: f32,
    /// Space outside the border of each window, in logical pixels.
    pub margin: f32,
    /// Border around each window while a tab shows more than one, in
    /// logical pixels (at least one device pixel unless 0).
    pub border_width: f32,
    /// Background opacity, 0 to 1.
    pub opacity: f32,
    /// Logical size until the compositor picks one.
    pub width: u32,
    pub height: u32,
    /// A PNG tiled under the text, at one image pixel per device pixel. It
    /// keeps its own alpha; `opacity` applies to the color behind it.
    pub background_image: Option<String>,
}

impl Default for Window {
    fn default() -> Window {
        Window { padding: 2.0, margin: 0.0, border_width: 1.0, opacity: 1.0, width: 640, height: 400, background_image: None }
    }
}

/// Expands a leading `~/`.
pub fn expand_home(p: &str) -> PathBuf {
    match (p.strip_prefix("~/"), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) => PathBuf::from(home).join(rest),
        _ => PathBuf::from(p),
    }
}

#[derive(Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum CursorShape {
    #[default]
    Block,
    Beam,
    Underline,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct Cursor {
    pub shape: CursorShape,
    /// Seconds per blink phase; 0 disables blinking.
    pub blink_interval: f32,
    /// Stop blinking after this many seconds without input.
    pub stop_blinking_after: f32,
    /// Fade in and out instead of switching on and off.
    pub blink_ease: bool,
    /// Milliseconds the cursor must stay still before a jump leaves a
    /// trail; 0 disables the trail.
    pub trail: u32,
    /// Seconds the trail's leading and trailing edges take to catch up.
    pub trail_decay: [f32; 2],
    /// Shortest jump, in cells, that leaves a trail.
    pub trail_start_threshold: f32,
}

impl Default for Cursor {
    fn default() -> Cursor {
        Cursor {
            shape: CursorShape::Block,
            blink_interval: 0.5,
            stop_blinking_after: 15.0,
            blink_ease: false,
            trail: 0,
            trail_decay: [0.1, 0.4],
            trail_start_threshold: 2.0,
        }
    }
}

#[derive(Deserialize, Debug, Clone)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct Mouse {
    /// Copy selected text to the clipboard as soon as it is selected.
    pub copy_on_select: bool,
    /// Lines per wheel detent.
    pub wheel_scroll_multiplier: f32,
    /// Scales touchpad scrolling.
    pub touch_scroll_multiplier: f32,
    /// Shift+click selects text even while a program takes the mouse;
    /// false sends shift clicks to the program.
    pub shift_overrides_grab: bool,
    /// The window under the pointer takes the keyboard focus.
    pub focus_follows_mouse: bool,
}

impl Default for Mouse {
    fn default() -> Mouse {
        Mouse { copy_on_select: false, wheel_scroll_multiplier: 5.0, touch_scroll_multiplier: 1.0, shift_overrides_grab: true, focus_follows_mouse: false }
    }
}

#[derive(Deserialize, Debug, Clone)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct Links {
    /// Find URLs in the text, not just OSC 8 hyperlinks.
    pub detect_urls: bool,
    /// Opens a clicked link; the URL is appended.
    pub open_command: Vec<String>,
}

impl Default for Links {
    fn default() -> Links {
        Links { detect_urls: true, open_command: vec!["xdg-open".into()] }
    }
}

#[derive(Deserialize, Debug, Clone, Default)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct OpenAction {
    /// URL schemes ("file", "https"); empty matches any.
    pub protocol: Vec<String>,
    /// MIME types of local files, "type/*" globs allowed; empty matches any.
    pub mime: Vec<String>,
    /// The program; `${URL}`, `${FILE_PATH}` and `${FILE}` (the file name)
    /// are replaced in each argument.
    pub command: Vec<String>,
    /// Run it in a new terminal window instead of in the background.
    pub window: bool,
    /// Run it over the window the link was clicked in until it exits
    /// (kitty's overlay).
    pub overlay: bool,
}

impl OpenAction {
    pub fn matches(&self, scheme: &str, mime: Option<&str>) -> bool {
        let scheme_ok = self.protocol.is_empty() || self.protocol.iter().any(|p| p.eq_ignore_ascii_case(scheme));
        let mime_ok = self.mime.is_empty()
            || mime.is_some_and(|m| {
                self.mime.iter().any(|pat| match pat.strip_suffix("/*") {
                    Some(prefix) => m.split('/').next() == Some(prefix),
                    None => pat == m,
                })
            });
        scheme_ok && mime_ok && !self.command.is_empty()
    }
}

#[derive(Deserialize, Debug, Clone, Default)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct Bell {
    /// Run on BEL, at most every 100 ms (e.g. a sound player).
    pub command: Vec<String>,
}

#[derive(Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ScrollbarMode {
    /// Only while scrolled back.
    #[default]
    Scrolled,
    Always,
    Never,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct Scrollbar {
    pub mode: ScrollbarMode,
    /// Width in logical pixels.
    pub width: f32,
    /// Shortest handle, in lines.
    pub min_handle_height: f32,
    /// Handle opacity, 0 to 1; the handle has the foreground color.
    pub opacity: f32,
}

impl Default for Scrollbar {
    fn default() -> Scrollbar {
        Scrollbar { mode: ScrollbarMode::Scrolled, width: 4.0, min_handle_height: 2.0, opacity: 0.5 }
    }
}

#[derive(Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum Edge {
    #[default]
    Top,
    Bottom,
}

#[derive(Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum PowerlineStyle {
    #[default]
    Angled,
    Slanted,
}

/// kitty's powerline tab bar.
#[derive(Deserialize, Debug, Clone)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct TabBar {
    pub edge: Edge,
    pub powerline_style: PowerlineStyle,
    /// Fewest tabs that show the bar.
    pub min_tabs: usize,
    /// Before the title of a tab whose windows rang the bell.
    pub bell_symbol: String,
    /// Before the title of a tab with new output.
    pub activity_symbol: String,
}

impl Default for TabBar {
    fn default() -> TabBar {
        TabBar { edge: Edge::Top, powerline_style: PowerlineStyle::Angled, min_tabs: 2, bell_symbol: "🔔 ".into(), activity_symbol: String::new() }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Hex(pub Rgb);

impl<'de> Deserialize<'de> for Hex {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Hex, D::Error> {
        let s = String::deserialize(d)?;
        parse_color(&s).map(Hex).ok_or_else(|| serde::de::Error::custom(format!("not a color: {s:?} (use \"#rrggbb\")")))
    }
}

#[derive(Deserialize, Debug, Clone, Default)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct Colors {
    pub foreground: Option<Hex>,
    pub background: Option<Hex>,
    pub selection_foreground: Option<Hex>,
    pub selection_background: Option<Hex>,
    pub cursor: Option<Hex>,
    pub cursor_text: Option<Hex>,
    /// Underline of a hovered link; default the foreground.
    pub url: Option<Hex>,
    pub active_border: Option<Hex>,
    pub inactive_border: Option<Hex>,
    /// Border of a window that rang the bell while not focused.
    pub bell_border: Option<Hex>,
    pub active_tab_foreground: Option<Hex>,
    pub active_tab_background: Option<Hex>,
    pub inactive_tab_foreground: Option<Hex>,
    pub inactive_tab_background: Option<Hex>,
    /// Default the background.
    pub tab_bar_background: Option<Hex>,
    /// Palette entries by index ("0" to "255").
    pub palette: HashMap<String, Hex>,
}

impl Colors {
    pub fn palette(&self) -> Palette {
        let mut p = Palette::default();
        if let Some(Hex(c)) = self.foreground {
            p.fg = c;
        }
        if let Some(Hex(c)) = self.background {
            p.bg = c;
        }
        p.cursor = self.cursor.map(|h| h.0);
        for (k, Hex(c)) in &self.palette {
            if let Ok(i) = k.parse::<u8>() {
                p.colors[i as usize] = *c;
            }
        }
        p
    }
}

pub fn path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("terminal").join("config.toml")
}

/// Loads the config file and applies `overrides` ("font.size=12"). On an
/// error returns the defaults (with the overrides) and the message.
pub fn load(file: Option<&std::path::Path>, overrides: &[String]) -> (Config, Option<String>) {
    let path = file.map(PathBuf::from).unwrap_or_else(path);
    let mut table = match std::fs::read_to_string(&path) {
        Ok(s) => match s.parse::<toml::Table>() {
            Ok(t) => t,
            Err(e) => return (with_overrides(toml::Table::new(), overrides).0, Some(format!("{}: {e}", path.display()))),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && file.is_none() => toml::Table::new(),
        Err(e) => return (with_overrides(toml::Table::new(), overrides).0, Some(format!("{}: {e}", path.display()))),
    };
    let mut errors = Vec::new();
    for o in overrides {
        if let Err(e) = apply_override(&mut table, o) {
            errors.push(e);
        }
    }
    match Config::deserialize(table) {
        Ok(c) => (c, (!errors.is_empty()).then(|| errors.join("\n"))),
        Err(e) => {
            errors.insert(0, format!("{}: {e}", path.display()));
            (with_overrides(toml::Table::new(), overrides).0, Some(errors.join("\n")))
        }
    }
}

fn with_overrides(mut table: toml::Table, overrides: &[String]) -> (Config, Vec<String>) {
    let errors: Vec<String> = overrides.iter().filter_map(|o| apply_override(&mut table, o).err()).collect();
    (Config::deserialize(table).unwrap_or_default(), errors)
}

fn apply_override(table: &mut toml::Table, o: &str) -> Result<(), String> {
    let Some((key, value)) = o.split_once('=') else {
        return Err(format!("-o {o}: expected key=value"));
    };
    let key = key.trim();
    let value = value.trim();
    // Bare words are strings; anything else is parsed as TOML.
    let value = match format!("v = {value}").parse::<toml::Table>() {
        Ok(mut t) => t.remove("v").unwrap_or(toml::Value::String(value.into())),
        Err(_) => toml::Value::String(value.into()),
    };
    let mut parts: Vec<&str> = key.split('.').collect();
    let Some(last) = parts.pop() else { return Err(format!("-o {o}: empty key")) };
    let mut t = table;
    for p in parts {
        let entry = t.entry(p.to_string()).or_insert_with(|| toml::Value::Table(toml::Table::new()));
        t = match entry {
            toml::Value::Table(t) => t,
            _ => return Err(format!("-o {o}: {p} is not a table")),
        };
    }
    t.insert(last.to_string(), value);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overrides() {
        let mut t = "[font]\nsize = 10.0".parse::<toml::Table>().unwrap();
        apply_override(&mut t, "font.size=12.5").unwrap();
        apply_override(&mut t, "font.family=JetBrains Mono").unwrap();
        apply_override(&mut t, "window.padding=0").unwrap();
        apply_override(&mut t, "keys.ctrl+tab=none").unwrap();
        let c = Config::deserialize(t).unwrap();
        assert_eq!(c.font.size, 12.5);
        assert_eq!(c.font.family, "JetBrains Mono");
        assert_eq!(c.window.padding, 0.0);
        assert_eq!(c.keys["ctrl+tab"], "none");
    }

    #[test]
    fn open_action_matching() {
        let a = OpenAction { protocol: vec!["file".into()], mime: vec!["image/*".into(), "text/plain".into()], command: vec!["x".into()], window: false, overlay: false };
        assert!(a.matches("file", Some("image/png")));
        assert!(a.matches("FILE", Some("text/plain")));
        assert!(!a.matches("file", Some("text/html")));
        assert!(!a.matches("https", Some("image/png")));
        let any = OpenAction { command: vec!["x".into()], ..OpenAction::default() };
        assert!(any.matches("https", None));
    }

    #[test]
    fn example_config_parses() {
        let s = include_str!("../config.example.toml");
        let c: Config = toml::from_str(s).unwrap();
        assert_eq!(c.colors.palette.len(), 16);
    }
}
