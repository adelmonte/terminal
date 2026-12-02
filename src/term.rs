//! Terminal state: the screens, cursor and modes, driven by `vte`.

use std::collections::HashMap;

use unicode_width::UnicodeWidthChar;
use vte::{Params, Perform};

use crate::graphics::{self, Graphics};
use crate::grid::{flags, Attrs, Cell, Color, Grid, Multi, Row};

/// Longest APC string (a graphics command chunk) accepted.
const APC_MAX: usize = 64 << 20;
/// Depth of each screen's keyboard protocol flag stack.
const KBD_STACK: usize = 16;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum MouseMode {
    #[default]
    None,
    /// 9: presses only.
    X10,
    /// 1000: presses and releases.
    Normal,
    /// 1002: plus motion while a button is held.
    Button,
    /// 1003: all motion.
    Any,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum CursorShape {
    #[default]
    Block,
    Underline,
    Beam,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
enum Charset {
    #[default]
    Ascii,
    /// DEC special graphics (line drawing).
    Dec,
}

#[derive(Clone, Copy, Debug, Default)]
struct Cursor {
    x: usize,
    y: usize,
    attrs: Attrs,
    /// The last column was written; the next printable wraps first.
    pending_wrap: bool,
    origin: bool,
    charsets: [Charset; 4],
    gl: usize,
}

#[derive(Clone, Debug)]
pub struct Modes {
    pub app_cursor: bool,
    pub app_keypad: bool,
    pub autowrap: bool,
    pub insert: bool,
    pub newline: bool,
    pub cursor_visible: bool,
    pub cursor_blink: bool,
    pub bracketed_paste: bool,
    pub focus_events: bool,
    pub mouse: MouseMode,
    pub mouse_sgr: bool,
    pub sync: bool,
    /// 2048: report size changes in-band.
    pub in_band_resize: bool,
    /// 2031: report color scheme changes.
    pub color_scheme: bool,
}

impl Default for Modes {
    fn default() -> Modes {
        Modes {
            app_cursor: false,
            app_keypad: false,
            autowrap: true,
            insert: false,
            newline: false,
            cursor_visible: true,
            cursor_blink: true,
            bracketed_paste: false,
            focus_events: false,
            mouse: MouseMode::None,
            mouse_sgr: false,
            sync: false,
            in_band_resize: false,
            color_scheme: false,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Rgb(pub u8, pub u8, pub u8);

/// The configured colors; programs may override them with OSC 4/10/11/12.
#[derive(Clone, Debug)]
pub struct Palette {
    pub colors: [Rgb; 256],
    pub fg: Rgb,
    pub bg: Rgb,
    pub cursor: Option<Rgb>,
}

impl Default for Palette {
    fn default() -> Palette {
        const BASE: [Rgb; 16] = [
            Rgb(0x00, 0x00, 0x00), Rgb(0xcc, 0x04, 0x03), Rgb(0x19, 0xcb, 0x00), Rgb(0xce, 0xcb, 0x00),
            Rgb(0x0d, 0x73, 0xcc), Rgb(0xcb, 0x1e, 0xd1), Rgb(0x0d, 0xcd, 0xcd), Rgb(0xdd, 0xdd, 0xdd),
            Rgb(0x76, 0x76, 0x76), Rgb(0xf2, 0x20, 0x1f), Rgb(0x23, 0xfd, 0x00), Rgb(0xff, 0xfd, 0x00),
            Rgb(0x1a, 0x8f, 0xff), Rgb(0xfd, 0x28, 0xff), Rgb(0x14, 0xff, 0xff), Rgb(0xff, 0xff, 0xff),
        ];
        let mut colors = [Rgb(0, 0, 0); 256];
        colors[..16].copy_from_slice(&BASE);
        let level = |v: usize| if v == 0 { 0 } else { (55 + v * 40) as u8 };
        for i in 0..216 {
            colors[16 + i] = Rgb(level(i / 36), level(i / 6 % 6), level(i % 6));
        }
        for i in 0..24 {
            let v = (8 + i * 10) as u8;
            colors[232 + i] = Rgb(v, v, v);
        }
        Palette { colors, fg: Rgb(0xdd, 0xdd, 0xdd), bg: Rgb(0, 0, 0), cursor: None }
    }
}

/// Things the window has to act on.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    Title(String),
    Bell,
    /// OSC 52: put this text on the clipboard.
    Clipboard(String),
    /// OSC 72 (drag and drop): metadata and payload.
    Dnd(String, String),
    /// OSC 9, 99 or 777: a desktop notification.
    Notify { title: String, body: String },
}

/// A point in the scrollback-backed buffer: `line` counts from the first
/// row ever kept (see `Grid::dropped`).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct Point {
    pub line: u64,
    pub col: usize,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SelectMode {
    Char,
    Word,
    Line,
}

#[derive(Clone, Copy, Debug)]
pub struct Selection {
    pub anchor: Point,
    pub head: Point,
    pub mode: SelectMode,
}

pub struct Term {
    main: Grid,
    alt: Grid,
    pub alt_active: bool,
    pub cols: usize,
    pub rows: usize,
    cursor: Cursor,
    saved: Cursor,
    saved_alt: Cursor,
    top: usize,
    bottom: usize,
    tabs: Vec<bool>,
    pub modes: Modes,
    pub cursor_shape: CursorShape,
    /// The shape `CSI 0 SP q` and a reset return to.
    pub default_shape: CursorShape,
    pub palette: Palette,
    base_palette: Palette,
    pub title: String,
    pub cwd: Option<String>,
    /// Rows scrolled back into the history (0 = following the output).
    pub scroll: usize,
    pub selection: Option<Selection>,
    /// Bytes to send back to the program (replies to queries).
    pub replies: Vec<u8>,
    pub events: Vec<Event>,
    /// An OSC 99 notification still arriving in chunks: id, title, body.
    notification: Option<(String, String, String)>,
    /// Cell size in pixels, for `CSI 14/16 t` replies.
    pub cell_px: (u32, u32),
    last_char: Option<char>,
    pub dirty: bool,
    pub graphics: Graphics,
    /// An APC string being collected, and bytes held back from the last
    /// feed (an ESC that may start one).
    apc: Option<Vec<u8>>,
    carry: Vec<u8>,
    /// Kitty keyboard protocol flag stacks, main and alternate screen.
    kbd: [Vec<u8>; 2],
    /// OSC 8 hyperlink targets; cells refer to them by index plus one.
    pub links: Vec<String>,
    link_ids: HashMap<(String, String), u32>,
}

impl Term {
    pub fn new(cols: usize, rows: usize, history: usize, palette: Palette) -> Term {
        let cols = cols.max(1);
        let rows = rows.max(1);
        Term {
            main: Grid::new(cols, rows, history),
            alt: Grid::new(cols, rows, 0),
            alt_active: false,
            cols,
            rows,
            cursor: Cursor::default(),
            saved: Cursor::default(),
            saved_alt: Cursor::default(),
            top: 0,
            bottom: rows - 1,
            tabs: (0..cols).map(|i| i % 8 == 0).collect(),
            modes: Modes::default(),
            cursor_shape: CursorShape::default(),
            default_shape: CursorShape::default(),
            base_palette: palette.clone(),
            palette,
            title: String::new(),
            cwd: None,
            scroll: 0,
            selection: None,
            replies: Vec::new(),
            events: Vec::new(),
            notification: None,
            cell_px: (8, 16),
            last_char: None,
            dirty: true,
            graphics: Graphics::default(),
            apc: None,
            carry: Vec::new(),
            kbd: [Vec::new(), Vec::new()],
            links: Vec::new(),
            link_ids: HashMap::new(),
        }
    }

    /// The active kitty keyboard protocol flags.
    pub fn kbd_flags(&self) -> u8 {
        self.kbd[self.alt_active as usize].last().copied().unwrap_or(0)
    }

    /// Stable line of screen row 0 of the active screen.
    fn screen_top(&self) -> u64 {
        let g = self.grid();
        g.dropped + g.history() as u64
    }

    pub fn grid(&self) -> &Grid {
        if self.alt_active { &self.alt } else { &self.main }
    }

    fn grid_mut(&mut self) -> &mut Grid {
        if self.alt_active { &mut self.alt } else { &mut self.main }
    }

    pub fn cursor(&self) -> (usize, usize) {
        (self.cursor.x.min(self.cols - 1), self.cursor.y)
    }

    /// The row shown at screen row `y`, honoring the scrollback position.
    pub fn display_row(&self, y: usize) -> &Row {
        let g = self.grid();
        let i = g.history() - self.scroll.min(g.history()) + y;
        g.line(i).unwrap_or_else(|| g.row(y))
    }

    /// The stable line number of screen row `y` as displayed.
    pub fn display_line(&self, y: usize) -> u64 {
        let g = self.grid();
        g.dropped + (g.history() - self.scroll.min(g.history()) + y) as u64
    }

    pub fn scroll_view(&mut self, delta: isize) {
        let max = self.grid().history() as isize;
        let new = (self.scroll as isize + delta).clamp(0, max) as usize;
        if new != self.scroll {
            self.scroll = new;
            self.dirty = true;
        }
    }

    pub fn scroll_to_bottom(&mut self) {
        if self.scroll != 0 {
            self.scroll = 0;
            self.dirty = true;
        }
    }

    pub fn resize(&mut self, cols: usize, rows: usize) {
        let cols = cols.max(1);
        let rows = rows.max(1);
        if cols == self.cols && rows == self.rows {
            return;
        }
        let pos = (self.cursor.x.min(self.cols - 1), self.cursor.y);
        let main_line = |g: &Grid, y: usize| g.dropped as i64 + (g.history() + y) as i64;
        if self.alt_active {
            self.alt.resize_plain(cols, rows);
            let saved = (self.saved.x, self.saved.y);
            let before = main_line(&self.main, saved.1);
            let (x, y) = self.main.resize_reflow(cols, rows, saved);
            self.graphics.shift(false, main_line(&self.main, y) - before);
            self.saved.x = x;
            self.saved.y = y;
            self.cursor.x = pos.0.min(cols - 1);
            self.cursor.y = pos.1.min(rows - 1);
        } else {
            let before = main_line(&self.main, pos.1);
            let (x, y) = self.main.resize_reflow(cols, rows, pos);
            self.graphics.shift(false, main_line(&self.main, y) - before);
            self.alt.resize_plain(cols, rows);
            self.cursor.x = x;
            self.cursor.y = y;
        }
        self.cursor.pending_wrap = false;
        self.cols = cols;
        self.rows = rows;
        self.top = 0;
        self.bottom = rows - 1;
        self.tabs = (0..cols).map(|i| i % 8 == 0).collect();
        self.scroll = 0;
        self.selection = None;
        self.dirty = true;
        if self.modes.in_band_resize {
            self.report_size();
        }
    }

    fn report_size(&mut self) {
        let (cw, ch) = self.cell_px;
        let s = format!("\x1b[48;{};{};{};{}t", self.rows, self.cols, self.rows as u32 * ch, self.cols as u32 * cw);
        self.reply(&s);
    }

    /// Scrolls rows `top..=bottom` up by `n`, into the history when that
    /// is the whole screen and `keep` is set. Images move along.
    fn scroll_up(&mut self, top: usize, bottom: usize, n: usize, keep: bool) {
        let bg = self.cursor.attrs.bg;
        let alt = self.alt_active;
        let into_history = top == 0 && bottom + 1 == self.rows && keep && self.grid().max_history > 0;
        let base = self.screen_top();
        self.grid_mut().scroll_up(top, bottom, n, bg, keep);
        if into_history {
            let first = self.grid().dropped;
            self.graphics.trim(alt, first);
        } else {
            self.graphics.scroll(alt, base + top as u64, base + bottom as u64, n as i64);
        }
    }

    fn scroll_down(&mut self, top: usize, bottom: usize, n: usize) {
        let bg = self.cursor.attrs.bg;
        let alt = self.alt_active;
        let base = self.screen_top();
        self.grid_mut().scroll_down(top, bottom, n, bg);
        self.graphics.scroll(alt, base + top as u64, base + bottom as u64, -(n as i64));
    }

    fn saved_mut(&mut self) -> &mut Cursor {
        if self.alt_active { &mut self.saved_alt } else { &mut self.saved }
    }

    fn blank(&self) -> Cell {
        Cell::blank(self.cursor.attrs.bg)
    }

    fn linefeed(&mut self) {
        self.cursor.pending_wrap = false;
        if self.cursor.y == self.bottom {
            let (top, bottom) = (self.top, self.bottom);
            let alt = self.alt_active;
            let before = self.grid().history();
            self.scroll_up(top, bottom, 1, !alt);
            // Keep a scrolled-back view still while output arrives.
            if self.scroll > 0 && self.grid().history() > before {
                self.scroll = (self.scroll + 1).min(self.grid().history());
            }
        } else if self.cursor.y + 1 < self.rows {
            self.cursor.y += 1;
        }
    }

    fn reverse_index(&mut self) {
        self.cursor.pending_wrap = false;
        if self.cursor.y == self.top {
            let (top, bottom) = (self.top, self.bottom);
            self.scroll_down(top, bottom, 1);
        } else if self.cursor.y > 0 {
            self.cursor.y -= 1;
        }
    }

    /// Clears the other half of a wide character that `x` is part of, or
    /// the rest of a multicell block.
    fn break_wide(&mut self, y: usize, x: usize) {
        let cols = self.cols;
        let blank = self.blank();
        if let Some(m) = self.grid_mut().row_mut(y).cells[x].multi.as_deref().copied() {
            self.break_multi(y, x, m);
            return;
        }
        let row = self.grid_mut().row_mut(y);
        let f = row.cells[x].attrs.flags;
        if f & flags::SPACER != 0 && x > 0 {
            row.cells[x - 1] = blank.clone();
            row.cells[x] = blank;
        } else if f & flags::WIDE != 0 && x + 1 < cols {
            row.cells[x + 1] = blank.clone();
            row.cells[x] = blank;
        }
    }

    /// Blanks every cell of the multicell block that (x, y) belongs to.
    fn break_multi(&mut self, y: usize, x: usize, m: Multi) {
        let (ox, oy) = (x.saturating_sub(m.dx as usize), y as isize - m.dy as isize);
        let blank = self.blank();
        let (cols, rows) = (self.cols, self.rows);
        for dy in 0..m.scale as isize {
            let yy = oy + dy;
            if yy < 0 || yy >= rows as isize {
                continue;
            }
            let row = self.grid_mut().row_mut(yy as usize);
            for xx in ox..(ox + m.cols as usize).min(cols) {
                if row.cells[xx].multi.is_some() {
                    row.cells[xx] = blank.clone();
                }
            }
        }
    }

    fn print_char(&mut self, c: char) {
        let c = if self.cursor.charsets[self.cursor.gl] == Charset::Dec { dec_graphics(c) } else { c };
        let width = c.width().unwrap_or(0);
        if width == 0 {
            self.combine(c);
            return;
        }
        if self.cursor.pending_wrap && self.modes.autowrap {
            let y = self.cursor.y;
            self.grid_mut().row_mut(y).wrapped = true;
            self.cursor.x = 0;
            self.linefeed();
        }
        if width == 2 && self.cursor.x + 1 >= self.cols {
            if self.modes.autowrap && self.cols > 1 {
                let (x, y) = (self.cursor.x, self.cursor.y);
                let blank = self.blank();
                let row = self.grid_mut().row_mut(y);
                row.cells[x] = blank;
                row.wrapped = true;
                self.cursor.x = 0;
                self.linefeed();
            } else {
                return;
            }
        }
        let (x, y) = (self.cursor.x, self.cursor.y);
        let cols = self.cols;
        if self.modes.insert {
            let blank = self.blank();
            let row = self.grid_mut().row_mut(y);
            for _ in 0..width {
                row.cells.insert(x, blank.clone());
            }
            row.cells.truncate(cols);
        }
        self.break_wide(y, x);
        if width == 2 {
            self.break_wide(y, x + 1);
        }
        let mut attrs = self.cursor.attrs;
        attrs.flags &= !(flags::WIDE | flags::SPACER);
        let row = self.grid_mut().row_mut(y);
        if width == 2 {
            row.cells[x] = Cell { c, attrs: Attrs { flags: attrs.flags | flags::WIDE, ..attrs }, ..Cell::default() };
            row.cells[x + 1] = Cell { c: ' ', attrs: Attrs { flags: attrs.flags | flags::SPACER, ..attrs }, ..Cell::default() };
        } else {
            row.cells[x] = Cell { c, attrs, ..Cell::default() };
        }
        self.last_char = Some(c);
        if x + width >= cols {
            self.cursor.x = cols - 1;
            self.cursor.pending_wrap = true;
        } else {
            self.cursor.x = x + width;
        }
    }

    /// Attaches a zero-width character to the previously written cell.
    fn combine(&mut self, c: char) {
        let (mut x, y) = (self.cursor.x, self.cursor.y);
        if !self.cursor.pending_wrap {
            if x == 0 {
                return;
            }
            x -= 1;
        }
        let row = self.grid_mut().row_mut(y);
        if row.cells[x].attrs.flags & flags::SPACER != 0 && x > 0 {
            x -= 1;
        }
        let cell = &mut row.cells[x];
        cell.extra.get_or_insert_with(Default::default).push(c);
    }

    fn goto(&mut self, x: usize, y: usize) {
        let (min_y, max_y) = if self.cursor.origin { (self.top, self.bottom) } else { (0, self.rows - 1) };
        self.cursor.x = x.min(self.cols - 1);
        self.cursor.y = (y + if self.cursor.origin { self.top } else { 0 }).clamp(min_y, max_y);
        self.cursor.pending_wrap = false;
    }

    fn erase_cells(&mut self, y: usize, from: usize, to: usize) {
        let blank = self.blank();
        let to = to.min(self.cols);
        if from >= to {
            return;
        }
        self.break_wide(y, from);
        if to < self.cols {
            self.break_wide(y, to - 1);
        }
        for x in from..to {
            if let Some(m) = self.grid_mut().row_mut(y).cells[x].multi.as_deref().copied() {
                self.break_multi(y, x, m);
            }
        }
        let row = self.grid_mut().row_mut(y);
        for cell in &mut row.cells[from..to] {
            *cell = blank.clone();
        }
    }

    fn clear_row(&mut self, y: usize) {
        let cols = self.cols;
        self.erase_cells(y, 0, cols);
        self.grid_mut().row_mut(y).wrapped = false;
    }

    fn erase_display(&mut self, mode: u16) {
        let (x, y) = (self.cursor.x, self.cursor.y);
        match mode {
            0 => {
                self.erase_cells(y, x, self.cols);
                self.grid_mut().row_mut(y).wrapped = false;
                for yy in y + 1..self.rows {
                    self.clear_row(yy);
                }
            }
            1 => {
                for yy in 0..y {
                    self.clear_row(yy);
                }
                self.erase_cells(y, 0, x + 1);
            }
            2 | 22 => {
                // Like kitty, 22 scrolls what was on screen into the history
                // first; 2 just erases it.
                if mode == 22 && !self.alt_active {
                    let used = (0..self.rows).rev().find(|&r| !self.main.row(r).cells.iter().all(Cell::is_blank));
                    if let Some(last) = used {
                        let rows = self.rows;
                        self.scroll_up(0, rows - 1, last + 1, true);
                    }
                } else {
                    let (alt, top) = (self.alt_active, self.screen_top());
                    self.graphics.clear(alt, top);
                }
                for yy in 0..self.rows {
                    self.clear_row(yy);
                }
            }
            3 => {
                self.grid_mut().clear_history();
                let (alt, first) = (self.alt_active, self.grid().dropped);
                self.graphics.trim(alt, first);
                self.scroll = 0;
                self.selection = None;
            }
            _ => {}
        }
    }

    fn set_alt(&mut self, on: bool, save_cursor: bool, clear: bool) {
        if on == self.alt_active {
            return;
        }
        if on {
            if save_cursor {
                self.saved = self.cursor;
            }
            self.alt_active = true;
            if clear {
                let bg = self.cursor.attrs.bg;
                self.alt.clear_screen(bg);
            }
        } else {
            self.alt_active = false;
            if save_cursor {
                self.cursor = self.saved;
            }
        }
        self.graphics.clear(true, 0);
        self.scroll = 0;
        self.selection = None;
    }

    fn reset(&mut self) {
        let (cols, rows, hist) = (self.cols, self.rows, self.main.max_history);
        let palette = self.base_palette.clone();
        let cell_px = self.cell_px;
        let shape = self.default_shape;
        let replies = std::mem::take(&mut self.replies);
        let events = std::mem::take(&mut self.events);
        *self = Term::new(cols, rows, hist, palette);
        self.cell_px = cell_px;
        self.default_shape = shape;
        self.cursor_shape = shape;
        self.replies = replies;
        self.events = events;
    }

    fn set_mode(&mut self, private: bool, mode: u16, on: bool) {
        if !private {
            match mode {
                4 => self.modes.insert = on,
                20 => self.modes.newline = on,
                _ => {}
            }
            return;
        }
        match mode {
            1 => self.modes.app_cursor = on,
            6 => {
                self.cursor.origin = on;
                self.goto(0, 0);
            }
            7 => self.modes.autowrap = on,
            12 => self.modes.cursor_blink = on,
            25 => self.modes.cursor_visible = on,
            9 => self.modes.mouse = if on { MouseMode::X10 } else { MouseMode::None },
            1000 => self.modes.mouse = if on { MouseMode::Normal } else { MouseMode::None },
            1002 => self.modes.mouse = if on { MouseMode::Button } else { MouseMode::None },
            1003 => self.modes.mouse = if on { MouseMode::Any } else { MouseMode::None },
            1004 => self.modes.focus_events = on,
            1006 => self.modes.mouse_sgr = on,
            47 | 1047 => self.set_alt(on, false, on && mode == 1047),
            1048 => {
                if on {
                    *self.saved_mut() = self.cursor;
                } else {
                    self.cursor = *self.saved_mut();
                }
            }
            1049 => self.set_alt(on, true, true),
            2004 => self.modes.bracketed_paste = on,
            2026 => self.modes.sync = on,
            2031 => self.modes.color_scheme = on,
            2048 => {
                self.modes.in_band_resize = on;
                if on {
                    self.report_size();
                }
            }
            _ => {}
        }
    }

    fn mode_state(&self, private: bool, mode: u16) -> u8 {
        let b = |v: bool| if v { 1 } else { 2 };
        if !private {
            return match mode {
                4 => b(self.modes.insert),
                20 => b(self.modes.newline),
                _ => 0,
            };
        }
        match mode {
            1 => b(self.modes.app_cursor),
            6 => b(self.cursor.origin),
            7 => b(self.modes.autowrap),
            12 => b(self.modes.cursor_blink),
            25 => b(self.modes.cursor_visible),
            9 => b(self.modes.mouse == MouseMode::X10),
            1000 => b(self.modes.mouse == MouseMode::Normal),
            1002 => b(self.modes.mouse == MouseMode::Button),
            1003 => b(self.modes.mouse == MouseMode::Any),
            1004 => b(self.modes.focus_events),
            1006 => b(self.modes.mouse_sgr),
            47 | 1047 | 1049 => b(self.alt_active),
            2004 => b(self.modes.bracketed_paste),
            2026 => b(self.modes.sync),
            2031 => b(self.modes.color_scheme),
            2048 => b(self.modes.in_band_resize),
            _ => 0,
        }
    }

    fn sgr(&mut self, params: &Params) {
        let mut it = params.iter().peekable();
        // SGR leaves the hyperlink alone.
        let link = self.cursor.attrs.link;
        if params.is_empty() {
            self.cursor.attrs = Attrs { link, ..Attrs::default() };
            return;
        }
        let a = &mut self.cursor.attrs;
        while let Some(p) = it.next() {
            match p[0] {
                0 => *a = Attrs { link, ..Attrs::default() },
                1 => a.flags |= flags::BOLD,
                2 => a.flags |= flags::DIM,
                3 => a.flags |= flags::ITALIC,
                4 => a.set_underline(p.get(1).copied().unwrap_or(1)),
                5 | 6 => a.flags |= flags::BLINK,
                7 => a.flags |= flags::INVERSE,
                8 => a.flags |= flags::HIDDEN,
                9 => a.flags |= flags::STRIKE,
                21 => a.set_underline(2),
                22 => a.flags &= !(flags::BOLD | flags::DIM),
                23 => a.flags &= !flags::ITALIC,
                24 => a.set_underline(0),
                25 => a.flags &= !flags::BLINK,
                27 => a.flags &= !flags::INVERSE,
                28 => a.flags &= !flags::HIDDEN,
                29 => a.flags &= !flags::STRIKE,
                n @ 30..=37 => a.fg = Color::Indexed((n - 30) as u8),
                39 => a.fg = Color::Default,
                n @ 40..=47 => a.bg = Color::Indexed((n - 40) as u8),
                49 => a.bg = Color::Default,
                59 => a.ul = Color::Default,
                n @ 90..=97 => a.fg = Color::Indexed((n - 90 + 8) as u8),
                n @ 100..=107 => a.bg = Color::Indexed((n - 100 + 8) as u8),
                n @ (38 | 48 | 58) => {
                    let color = if p.len() > 1 {
                        extended_color(&p[1..])
                    } else {
                        // Semicolon form: the color takes the next params.
                        match it.next().map(|q| q[0]) {
                            Some(5) => it.next().map(|q| Color::Indexed(q[0] as u8)),
                            Some(2) => {
                                let r = it.next().map(|q| q[0]);
                                let g = it.next().map(|q| q[0]);
                                let b = it.next().map(|q| q[0]);
                                match (r, g, b) {
                                    (Some(r), Some(g), Some(b)) => Some(Color::Rgb(r as u8, g as u8, b as u8)),
                                    _ => None,
                                }
                            }
                            _ => None,
                        }
                    };
                    if let Some(color) = color {
                        match n {
                            38 => a.fg = color,
                            48 => a.bg = color,
                            _ => a.ul = color,
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn reply(&mut self, s: &str) {
        self.replies.extend_from_slice(s.as_bytes());
    }

    /// kitty's OSC 99: `99;key=value:...;payload`, the title and body
    /// possibly in several chunks (d=0 until the last), base64 with e=1.
    fn notification_chunk(&mut self, params: &[&[u8]]) {
        let meta = params.get(1).map(|p| String::from_utf8_lossy(p).into_owned()).unwrap_or_default();
        let payload = params.get(2..).map(|p| p.join(&b';')).unwrap_or_default();
        let (mut id, mut done, mut part, mut b64) = (String::new(), true, "title".to_string(), false);
        for kv in meta.split(':') {
            match kv.split_once('=') {
                Some(("i", v)) => id = v.to_string(),
                Some(("d", v)) => done = v != "0",
                Some(("p", v)) => part = v.to_string(),
                Some(("e", v)) => b64 = v == "1",
                _ => {}
            }
        }
        let text = if b64 { base64_decode(&payload).unwrap_or_default() } else { payload };
        let text = String::from_utf8_lossy(&text).into_owned();
        let pending = match self.notification.take() {
            Some(n) if n.0 == id => n,
            _ => (id, String::new(), String::new()),
        };
        let (id, mut title, mut body) = pending;
        match part.as_str() {
            "title" => title.push_str(&text),
            "body" => body.push_str(&text),
            _ => return,
        }
        if !done {
            self.notification = Some((id, title, body));
        } else if !title.is_empty() || !body.is_empty() {
            if title.is_empty() {
                title = std::mem::take(&mut body);
            }
            self.events.push(Event::Notify { title, body });
        }
    }

    fn osc_color(&mut self, which: &str, value: &[u8], rgb: Rgb) -> Option<Rgb> {
        if value == b"?" {
            self.reply(&format!("\x1b]{which};{}\x1b\\", format_rgb(rgb)));
            None
        } else {
            parse_color(std::str::from_utf8(value).ok()?)
        }
    }

    pub fn resolve(&self, c: Color, fg: bool) -> Rgb {
        match c {
            Color::Default => if fg { self.palette.fg } else { self.palette.bg },
            Color::Indexed(i) => self.palette.colors[i as usize],
            Color::Rgb(r, g, b) => Rgb(r, g, b),
        }
    }

    // Selection

    pub fn is_selected(&self, p: Point) -> bool {
        let Some(sel) = self.selection else { return false };
        let (start, end) = self.selection_bounds(&sel);
        p >= start && p <= end
    }

    fn row_at(&self, line: u64) -> Option<&Row> {
        let g = self.grid();
        let i = line.checked_sub(g.dropped)?;
        g.line(i as usize)
    }

    fn selection_bounds(&self, sel: &Selection) -> (Point, Point) {
        let (mut a, mut b) = if sel.anchor <= sel.head { (sel.anchor, sel.head) } else { (sel.head, sel.anchor) };
        match sel.mode {
            SelectMode::Char => {}
            SelectMode::Line => {
                while a.line > 0 && self.row_at(a.line - 1).is_some_and(|r| r.wrapped) {
                    a.line -= 1;
                }
                while self.row_at(b.line).is_some_and(|r| r.wrapped) {
                    b.line += 1;
                }
                a.col = 0;
                b.col = self.cols - 1;
            }
            SelectMode::Word => {
                a = self.word_edge(a, false);
                b = self.word_edge(b, true);
            }
        }
        (a, b)
    }

    fn char_at(&self, p: Point) -> char {
        self.row_at(p.line).and_then(|r| r.cells.get(p.col)).map_or(' ', |c| c.c)
    }

    fn word_edge(&self, mut p: Point, forward: bool) -> Point {
        let is_word = |c: char| c.is_alphanumeric() || "-_./~:@%+#?&=".contains(c);
        if !is_word(self.char_at(p)) {
            return p;
        }
        loop {
            let next = if forward {
                if p.col + 1 < self.cols {
                    Point { line: p.line, col: p.col + 1 }
                } else if self.row_at(p.line).is_some_and(|r| r.wrapped) {
                    Point { line: p.line + 1, col: 0 }
                } else {
                    return p;
                }
            } else if p.col > 0 {
                Point { line: p.line, col: p.col - 1 }
            } else if p.line > 0 && self.row_at(p.line - 1).is_some_and(|r| r.wrapped) {
                Point { line: p.line - 1, col: self.cols - 1 }
            } else {
                return p;
            };
            if !is_word(self.char_at(next)) {
                return p;
            }
            p = next;
        }
    }

    /// The screen's text (`all`: with the scrollback), wrapped lines joined,
    /// as kitty's `get-text` gives it.
    pub fn text(&self, all: bool) -> String {
        let g = self.grid();
        let total = g.history() + g.rows;
        let start = if all { 0 } else { g.history() };
        let mut out = String::new();
        for i in start..total {
            let Some(row) = g.line(i) else { continue };
            let text = row.text(0, self.cols);
            if row.wrapped && i + 1 < total {
                out.push_str(&text);
            } else {
                out.push_str(text.trim_end());
                out.push('\n');
            }
        }
        let len = out.trim_end_matches('\n').len();
        out.truncate(len);
        out.push('\n');
        out
    }

    /// A hash of the selected cells, to see whether output changed them.
    fn selection_hash(&self) -> Option<u64> {
        use std::hash::{Hash, Hasher};
        let sel = self.selection?;
        let (a, b) = self.selection_bounds(&sel);
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (self.alt_active, a, b).hash(&mut h);
        for line in a.line..=b.line {
            let Some(row) = self.row_at(line) else {
                line.hash(&mut h);
                continue;
            };
            let from = if line == a.line { a.col } else { 0 };
            let to = if line == b.line { b.col + 1 } else { row.cells.len() };
            for cell in row.cells.get(from..to.min(row.cells.len())).unwrap_or(&[]) {
                cell.c.hash(&mut h);
            }
            row.wrapped.hash(&mut h);
        }
        Some(h.finish())
    }

    pub fn selection_text(&self) -> Option<String> {
        let sel = self.selection?;
        let (a, b) = self.selection_bounds(&sel);
        let mut out = String::new();
        for line in a.line..=b.line {
            let Some(row) = self.row_at(line) else { continue };
            let from = if line == a.line { a.col } else { 0 };
            let to = if line == b.line { b.col + 1 } else { self.cols };
            let text = row.text(from, to);
            if row.wrapped && line != b.line {
                out.push_str(&text);
            } else {
                out.push_str(text.trim_end());
                if line != b.line {
                    out.push('\n');
                }
            }
        }
        Some(out)
    }

    /// Feeds program output. APC strings (graphics commands), which vte
    /// drops, are taken out first.
    pub fn feed(&mut self, parser: &mut vte::Parser, bytes: &[u8]) {
        let before = self.selection_hash();
        self.feed_bytes(parser, bytes);
        if before.is_some() && self.selection_hash() != before {
            self.selection = None;
        }
        self.dirty = true;
    }

    fn feed_bytes(&mut self, parser: &mut vte::Parser, bytes: &[u8]) {
        let joined;
        let mut bytes = bytes;
        if !self.carry.is_empty() {
            let mut v = std::mem::take(&mut self.carry);
            v.extend_from_slice(bytes);
            joined = v;
            bytes = &joined;
        }
        while !bytes.is_empty() {
            if let Some(apc) = &mut self.apc {
                match bytes.iter().position(|&b| b == 0x1b) {
                    Some(i) if i + 1 == bytes.len() => {
                        apc.extend_from_slice(&bytes[..i]);
                        self.carry.push(0x1b);
                        break;
                    }
                    Some(i) if bytes[i + 1] == b'\\' => {
                        apc.extend_from_slice(&bytes[..i]);
                        let data = self.apc.take().unwrap_or_default();
                        self.apc_dispatch(&data);
                        bytes = &bytes[i + 2..];
                    }
                    Some(i) => {
                        // A stray ESC ends the string; the rest is not part of it.
                        self.apc = None;
                        bytes = &bytes[i..];
                    }
                    None => {
                        if apc.len() + bytes.len() > APC_MAX {
                            self.apc = None;
                        } else {
                            apc.extend_from_slice(bytes);
                        }
                        break;
                    }
                }
                continue;
            }
            let mut start = None;
            let mut held = false;
            for (i, _) in bytes.iter().enumerate().filter(|(_, b)| **b == 0x1b) {
                match bytes.get(i + 1) {
                    None => {
                        held = true;
                        start = Some(i);
                        break;
                    }
                    Some(b'_') => {
                        start = Some(i);
                        break;
                    }
                    Some(_) => {}
                }
            }
            match start {
                Some(i) if held => {
                    parser.advance(self, &bytes[..i]);
                    self.carry.push(0x1b);
                    break;
                }
                Some(i) => {
                    parser.advance(self, &bytes[..i]);
                    // Ends whatever string or sequence vte was in, as the ESC would have.
                    parser.advance(self, b"\x1b\\");
                    self.apc = Some(Vec::new());
                    bytes = &bytes[i + 2..];
                }
                None => {
                    parser.advance(self, bytes);
                    break;
                }
            }
        }
    }

    fn apc_dispatch(&mut self, data: &[u8]) {
        let Some(body) = data.strip_prefix(b"G") else { return };
        let ctx = graphics::Ctx {
            line: self.screen_top() + self.cursor.y as u64,
            col: self.cursor.x.min(self.cols - 1),
            top: self.screen_top(),
            rows: self.rows,
            cell: self.cell_px,
            alt: self.alt_active,
        };
        let out = self.graphics.command(body, &ctx);
        if let Some(r) = out.reply {
            self.reply(&r);
        }
        if let Some((cols, rows)) = out.advance {
            for _ in 1..rows {
                self.linefeed();
            }
            self.cursor.x = (self.cursor.x + cols as usize).min(self.cols - 1);
            self.cursor.pending_wrap = false;
        }
    }

    fn link_index(&mut self, id: &str, uri: String) -> u32 {
        let id = id.split(':').find_map(|kv| kv.strip_prefix("id=")).unwrap_or("").to_string();
        if let Some(&i) = self.link_ids.get(&(id.clone(), uri.clone())) {
            return i;
        }
        self.links.push(uri.clone());
        let i = self.links.len() as u32;
        self.link_ids.insert((id, uri), i);
        i
    }

    /// The link under `p`: an OSC 8 hyperlink, or a URL in the text.
    pub fn link_at(&self, p: Point) -> Option<(String, LinkSpan)> {
        let cell = self.row_at(p.line)?.cells.get(p.col)?;
        if cell.attrs.link != 0 {
            let uri = self.links.get(cell.attrs.link as usize - 1)?.clone();
            return Some((uri, LinkSpan::Id(cell.attrs.link)));
        }
        // The logical line around p, cell by cell.
        let mut first = p.line;
        while first > 0 && self.row_at(first - 1).is_some_and(|r| r.wrapped) {
            first -= 1;
        }
        let mut chars: Vec<(char, Point)> = Vec::new();
        let mut line = first;
        while let Some(row) = self.row_at(line) {
            for (col, c) in row.cells.iter().enumerate().take(self.cols) {
                if c.attrs.flags & flags::SPACER == 0 {
                    chars.push((c.c, Point { line, col }));
                }
            }
            if !row.wrapped || line - first > 64 {
                break;
            }
            line += 1;
        }
        let at = chars.iter().position(|&(_, q)| q.line == p.line && q.col >= p.col)?;
        let is_url_char = |c: char| !c.is_whitespace() && !"<>\"'`{}|\\^".contains(c) && c != '\0';
        if !is_url_char(chars[at].0) {
            return None;
        }
        let mut s = at;
        while s > 0 && is_url_char(chars[s - 1].0) {
            s -= 1;
        }
        let mut e = at + 1;
        while e < chars.len() && is_url_char(chars[e].0) {
            e += 1;
        }
        let token: String = chars[s..e].iter().map(|c| c.0).collect();
        let (start, len) = find_url(&token)?;
        let (from, to) = (s + token[..start].chars().count(), s + token[..start + len].chars().count());
        if at < from || at >= to {
            return None;
        }
        let url: String = chars[from..to].iter().map(|c| c.0).collect();
        Some((url, LinkSpan::Range(chars[from].1, chars[to - 1].1)))
    }

    /// OSC 66: text drawn larger, or in a block of a given width.
    fn text_sizing(&mut self, meta: &[u8], text: &str) {
        let mut m = Multi { scale: 1, cols: 0, num: 0, den: 0, valign: 0, halign: 0, dx: 0, dy: 0 };
        for kv in meta.split(|&b| b == b':') {
            let Some(eq) = kv.iter().position(|&b| b == b'=') else { continue };
            let Some(v) = std::str::from_utf8(&kv[eq + 1..]).ok().and_then(|v| v.parse::<u8>().ok()) else { continue };
            match &kv[..eq] {
                b"s" => m.scale = v.clamp(1, 7),
                b"w" => m.cols = v.min(7),
                b"n" => m.num = v.min(15),
                b"d" => m.den = v.min(15),
                b"v" => m.valign = v.min(2),
                b"h" => m.halign = v.min(2),
                _ => {}
            }
        }
        let text: String = text.chars().filter(|c| !c.is_control()).take(4096).collect();
        if text.is_empty() {
            return;
        }
        if m.cols > 0 {
            let w = m.cols;
            self.place_multi(&text, Multi { cols: w * m.scale, ..m });
            return;
        }
        if m.scale == 1 && m.font_scale() == 1.0 {
            for c in text.chars() {
                self.print_char(c);
            }
            return;
        }
        // Without a width each character gets a block of its own.
        let mut chars = text.chars().peekable();
        while let Some(c) = chars.next() {
            let w = c.width().unwrap_or(0);
            if w == 0 {
                continue;
            }
            let mut cluster = c.to_string();
            while let Some(&z) = chars.peek().filter(|z| z.width() == Some(0)) {
                cluster.push(z);
                chars.next();
            }
            self.place_multi(&cluster, Multi { cols: w as u8 * m.scale, ..m });
        }
    }

    fn place_multi(&mut self, text: &str, m: Multi) {
        let (cols, rows) = (m.cols as usize, m.scale as usize);
        if cols > self.cols || rows > self.rows {
            return;
        }
        if self.cursor.pending_wrap && self.modes.autowrap {
            let y = self.cursor.y;
            self.grid_mut().row_mut(y).wrapped = true;
            self.cursor.x = 0;
            self.linefeed();
        }
        if self.cursor.x + cols > self.cols {
            if !self.modes.autowrap {
                return;
            }
            let y = self.cursor.y;
            self.grid_mut().row_mut(y).wrapped = true;
            self.cursor.x = 0;
            self.linefeed();
        }
        if self.cursor.y + rows > self.rows {
            let n = self.cursor.y + rows - self.rows;
            let rows_total = self.rows;
            let alt = self.alt_active;
            self.scroll_up(0, rows_total - 1, n, !alt);
            self.cursor.y -= n;
        }
        let (x, y) = (self.cursor.x, self.cursor.y);
        for dy in 0..rows {
            for dx in 0..cols {
                self.break_wide(y + dy, x + dx);
            }
        }
        let mut attrs = self.cursor.attrs;
        attrs.flags &= !(flags::WIDE | flags::SPACER);
        let mut chars = text.chars();
        let first = chars.next().unwrap_or(' ');
        let rest: String = chars.collect();
        for dy in 0..rows {
            let row = self.grid_mut().row_mut(y + dy);
            for dx in 0..cols {
                let origin = dx == 0 && dy == 0;
                row.cells[x + dx] = Cell {
                    c: if origin { first } else { ' ' },
                    attrs,
                    extra: (origin && !rest.is_empty()).then(|| Box::new(rest.clone())),
                    multi: Some(Box::new(Multi { dx: dx as u8, dy: dy as u8, ..m })),
                };
            }
        }
        if x + cols >= self.cols {
            self.cursor.x = self.cols - 1;
            self.cursor.pending_wrap = true;
        } else {
            self.cursor.x = x + cols;
        }
    }
}

/// Which cells a hovered link covers.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LinkSpan {
    Id(u32),
    Range(Point, Point),
}

const URL_PREFIXES: &[&str] = &[
    "https://", "http://", "file://", "ftp://", "ftps://", "sftp://", "ssh://", "git://", "gemini://", "gopher://",
    "irc://", "ircs://", "mailto:", "news:",
];

/// Finds a URL in a run of non-blank text: its byte offset and length.
fn find_url(token: &str) -> Option<(usize, usize)> {
    let start = URL_PREFIXES.iter().filter_map(|p| token.find(p).map(|i| (i, p.len()))).min()?;
    let url = &token[start.0..];
    if url.len() <= start.1 {
        return None;
    }
    // Trailing punctuation is usually the sentence's, not the URL's.
    let mut end = url.len();
    while let Some(c) = url[..end].chars().last() {
        let unbalanced = |open: char, close: char| c == close && url[..end].matches(open).count() < url[..end].matches(close).count();
        if ".,;:!?'\"".contains(c) || unbalanced('(', ')') || unbalanced('[', ']') || unbalanced('{', '}') {
            end -= c.len_utf8();
        } else {
            break;
        }
    }
    (end > start.1).then_some((start.0, end))
}

fn arg(params: &Params, i: usize, default: u16) -> u16 {
    match params.iter().nth(i).map(|p| p[0]) {
        None | Some(0) => default,
        Some(v) => v,
    }
}

fn extended_color(p: &[u16]) -> Option<Color> {
    match p.first()? {
        5 => Some(Color::Indexed(*p.get(1)? as u8)),
        2 => {
            // 38:2:r:g:b or 38:2:<colorspace>:r:g:b
            let v = if p.len() >= 5 { &p[p.len() - 3..] } else { return None };
            Some(Color::Rgb(v[0] as u8, v[1] as u8, v[2] as u8))
        }
        _ => None,
    }
}

pub fn parse_color(s: &str) -> Option<Rgb> {
    if let Some(hex) = s.strip_prefix('#') {
        if hex.len() == 6 {
            let v = u32::from_str_radix(hex, 16).ok()?;
            return Some(Rgb((v >> 16) as u8, (v >> 8) as u8, v as u8));
        }
        return None;
    }
    let body = s.strip_prefix("rgb:")?;
    let mut parts = body.split('/').map(|p| {
        let v = u32::from_str_radix(p, 16).ok()?;
        let max = (1u32 << (4 * p.len().clamp(1, 4))) - 1;
        Some((v * 255 / max) as u8)
    });
    Some(Rgb(parts.next()??, parts.next()??, parts.next()??))
}

fn format_rgb(c: Rgb) -> String {
    format!("rgb:{:02x}{:02x}/{:02x}{:02x}/{:02x}{:02x}", c.0, c.0, c.1, c.1, c.2, c.2)
}

fn dec_graphics(c: char) -> char {
    match c {
        '`' => '◆', 'a' => '▒', 'b' => '␉', 'c' => '␌', 'd' => '␍', 'e' => '␊', 'f' => '°', 'g' => '±',
        'h' => '␤', 'i' => '␋', 'j' => '┘', 'k' => '┐', 'l' => '┌', 'm' => '└', 'n' => '┼', 'o' => '⎺',
        'p' => '⎻', 'q' => '─', 'r' => '⎼', 's' => '⎽', 't' => '├', 'u' => '┤', 'v' => '┴', 'w' => '┬',
        'x' => '│', 'y' => '≤', 'z' => '≥', '{' => 'π', '|' => '≠', '}' => '£', '~' => '·',
        _ => c,
    }
}

pub fn base64_encode(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |acc, (i, &b)| acc | (b as u32) << (16 - 8 * i));
        for i in 0..4 {
            s.push(if i <= chunk.len() { T[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    s
}

pub fn base64_decode(s: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0);
    for &b in s {
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' | b'\n' | b'\r' => continue,
            _ => return None,
        };
        acc = (acc << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

impl Perform for Term {
    fn print(&mut self, c: char) {
        self.print_char(c);
    }

    fn execute(&mut self, byte: u8) {
        match byte {
            0x07 => self.events.push(Event::Bell),
            0x08 => {
                if self.cursor.pending_wrap {
                    self.cursor.pending_wrap = false;
                } else if self.cursor.x > 0 {
                    self.cursor.x -= 1;
                }
            }
            0x09 => {
                let mut x = self.cursor.x + 1;
                while x < self.cols - 1 && !self.tabs[x] {
                    x += 1;
                }
                self.cursor.x = x.min(self.cols - 1);
            }
            0x0a..=0x0c => {
                self.linefeed();
                if self.modes.newline {
                    self.cursor.x = 0;
                }
            }
            0x0d => {
                self.cursor.x = 0;
                self.cursor.pending_wrap = false;
            }
            0x0e => self.cursor.gl = 1,
            0x0f => self.cursor.gl = 0,
            _ => {}
        }
    }

    fn csi_dispatch(&mut self, params: &Params, intermediates: &[u8], ignore: bool, action: char) {
        if ignore {
            return;
        }
        let private = intermediates.first() == Some(&b'?');
        let (x, y) = (self.cursor.x, self.cursor.y);
        match (intermediates, action) {
            ([], 'A') => {
                let min = if y >= self.top { self.top } else { 0 };
                self.cursor.y = y.saturating_sub(arg(params, 0, 1) as usize).max(min);
                self.cursor.pending_wrap = false;
            }
            ([], 'B' | 'e') => {
                let max = if y <= self.bottom { self.bottom } else { self.rows - 1 };
                self.cursor.y = (y + arg(params, 0, 1) as usize).min(max);
                self.cursor.pending_wrap = false;
            }
            ([], 'C' | 'a') => {
                self.cursor.x = (x + arg(params, 0, 1) as usize).min(self.cols - 1);
                self.cursor.pending_wrap = false;
            }
            ([], 'D') => {
                self.cursor.x = x.min(self.cols - 1).saturating_sub(arg(params, 0, 1) as usize);
                self.cursor.pending_wrap = false;
            }
            ([], 'E') => {
                let max = if y <= self.bottom { self.bottom } else { self.rows - 1 };
                self.cursor.y = (y + arg(params, 0, 1) as usize).min(max);
                self.cursor.x = 0;
                self.cursor.pending_wrap = false;
            }
            ([], 'F') => {
                let min = if y >= self.top { self.top } else { 0 };
                self.cursor.y = y.saturating_sub(arg(params, 0, 1) as usize).max(min);
                self.cursor.x = 0;
                self.cursor.pending_wrap = false;
            }
            ([], 'G' | '`') => {
                self.cursor.x = (arg(params, 0, 1) as usize - 1).min(self.cols - 1);
                self.cursor.pending_wrap = false;
            }
            ([], 'H' | 'f') => {
                let row = arg(params, 0, 1) as usize - 1;
                let col = arg(params, 1, 1) as usize - 1;
                self.goto(col, row);
            }
            ([], 'd') => {
                let row = arg(params, 0, 1) as usize - 1;
                self.goto(x, row);
            }
            ([], 'I') => {
                for _ in 0..arg(params, 0, 1) {
                    self.execute(0x09);
                }
            }
            ([], 'Z') => {
                for _ in 0..arg(params, 0, 1) {
                    let mut x = self.cursor.x;
                    while x > 0 {
                        x -= 1;
                        if self.tabs[x] {
                            break;
                        }
                    }
                    self.cursor.x = x;
                }
            }
            ([] | [b'?'], 'J') => self.erase_display(arg(params, 0, 0)),
            ([] | [b'?'], 'K') => {
                let x = x.min(self.cols - 1);
                match arg(params, 0, 0) {
                    0 => self.erase_cells(y, x, self.cols),
                    1 => self.erase_cells(y, 0, x + 1),
                    2 => self.erase_cells(y, 0, self.cols),
                    _ => {}
                }
                if arg(params, 0, 0) != 1 {
                    self.grid_mut().row_mut(y).wrapped = false;
                }
            }
            ([], 'L') if (self.top..=self.bottom).contains(&y) => {
                let bottom = self.bottom;
                self.scroll_down(y, bottom, arg(params, 0, 1) as usize);
                self.cursor.x = 0;
                self.cursor.pending_wrap = false;
            }
            ([], 'M') if (self.top..=self.bottom).contains(&y) => {
                let bottom = self.bottom;
                self.scroll_up(y, bottom, arg(params, 0, 1) as usize, false);
                self.cursor.x = 0;
                self.cursor.pending_wrap = false;
            }
            ([], '@') => {
                let x = x.min(self.cols - 1);
                let n = (arg(params, 0, 1) as usize).min(self.cols - x);
                let blank = self.blank();
                let cols = self.cols;
                self.break_wide(y, x);
                let row = self.grid_mut().row_mut(y);
                for _ in 0..n {
                    row.cells.insert(x, blank.clone());
                }
                row.cells.truncate(cols);
                self.cursor.pending_wrap = false;
            }
            ([], 'P') => {
                let x = x.min(self.cols - 1);
                let n = (arg(params, 0, 1) as usize).min(self.cols - x);
                let blank = self.blank();
                let cols = self.cols;
                self.break_wide(y, x);
                self.break_wide(y, (x + n).min(cols - 1));
                let row = self.grid_mut().row_mut(y);
                row.cells.drain(x..x + n);
                row.cells.resize(cols, blank);
                self.cursor.pending_wrap = false;
            }
            ([], 'X') => {
                let x = x.min(self.cols - 1);
                let n = arg(params, 0, 1) as usize;
                self.erase_cells(y, x, x + n);
                self.cursor.pending_wrap = false;
            }
            ([], 'S') => {
                let (top, bottom) = (self.top, self.bottom);
                let alt = self.alt_active;
                self.scroll_up(top, bottom, arg(params, 0, 1) as usize, !alt);
            }
            ([], 'T') => {
                let (top, bottom) = (self.top, self.bottom);
                self.scroll_down(top, bottom, arg(params, 0, 1) as usize);
            }
            ([], 'b') => {
                if let Some(c) = self.last_char {
                    for _ in 0..arg(params, 0, 1) {
                        self.print_char(c);
                    }
                }
            }
            ([], 'g') => match arg(params, 0, 0) {
                0 => {
                    if x < self.cols {
                        self.tabs[x] = false;
                    }
                }
                3 => self.tabs.fill(false),
                _ => {}
            },
            ([] | [b'?'], 'h' | 'l') => {
                for p in params.iter() {
                    self.set_mode(private, p[0], action == 'h');
                }
            }
            ([] | [b'?'], 'p') => {}
            ([b'$'] | [b'?', b'$'], 'p') => {
                let mode = arg(params, 0, 0);
                let state = self.mode_state(private, mode);
                let q = if private { "?" } else { "" };
                self.reply(&format!("\x1b[{q}{mode};{state}$y"));
            }
            ([], 'm') => self.sgr(params),
            ([], 'n') => match arg(params, 0, 0) {
                5 => self.reply("\x1b[0n"),
                6 => {
                    let row = if self.cursor.origin { y - self.top } else { y };
                    let s = format!("\x1b[{};{}R", row + 1, x.min(self.cols - 1) + 1);
                    self.reply(&s);
                }
                _ => {}
            },
            ([b'?'], 'n') if arg(params, 0, 0) == 996 => {
                let bg = self.palette.bg;
                let luma = 299 * bg.0 as u32 + 587 * bg.1 as u32 + 114 * bg.2 as u32;
                self.reply(if luma < 128_000 { "\x1b[?997;1n" } else { "\x1b[?997;2n" });
            }
            ([b'?'], 'u') => {
                let s = format!("\x1b[?{}u", self.kbd_flags());
                self.reply(&s);
            }
            ([b'>'], 'u') => {
                let stack = &mut self.kbd[self.alt_active as usize];
                if stack.len() >= KBD_STACK {
                    stack.remove(0);
                }
                stack.push(arg(params, 0, 0) as u8 & 31);
            }
            ([b'<'], 'u') => {
                let stack = &mut self.kbd[self.alt_active as usize];
                let n = (arg(params, 0, 1) as usize).min(stack.len());
                stack.truncate(stack.len() - n);
            }
            ([b'='], 'u') => {
                let flags = arg(params, 0, 0) as u8 & 31;
                let stack = &mut self.kbd[self.alt_active as usize];
                if stack.is_empty() {
                    stack.push(0);
                }
                let top = stack.last_mut().unwrap();
                match arg(params, 1, 1) {
                    1 => *top = flags,
                    2 => *top |= flags,
                    3 => *top &= !flags,
                    _ => {}
                }
            }
            ([], 'c') => self.reply("\x1b[?62;22c"),
            ([b'>'], 'c') => self.reply("\x1b[>1;100;0c"),
            ([b'>'], 'q') => self.reply(concat!("\x1bP>|terminal(", env!("CARGO_PKG_VERSION"), ")\x1b\\")),
            ([], 'r') => {
                let top = arg(params, 0, 1) as usize - 1;
                let bottom = (arg(params, 1, self.rows as u16) as usize).min(self.rows) - 1;
                if top < bottom {
                    self.top = top;
                    self.bottom = bottom;
                    self.goto(0, 0);
                }
            }
            ([], 's') => *self.saved_mut() = self.cursor,
            ([], 'u') => {
                self.cursor = *self.saved_mut();
                self.cursor.x = self.cursor.x.min(self.cols - 1);
                self.cursor.y = self.cursor.y.min(self.rows - 1);
            }
            ([], 't') => {
                let (cw, ch) = self.cell_px;
                match arg(params, 0, 0) {
                    14 => {
                        let s = format!("\x1b[4;{};{}t", ch as usize * self.rows, cw as usize * self.cols);
                        self.reply(&s);
                    }
                    16 => self.reply(&format!("\x1b[6;{ch};{cw}t")),
                    18 => {
                        let s = format!("\x1b[8;{};{}t", self.rows, self.cols);
                        self.reply(&s);
                    }
                    _ => {}
                }
            }
            ([b' '], 'q') => {
                let n = arg(params, 0, 1);
                self.cursor_shape = match n {
                    0 => self.default_shape,
                    3 | 4 => CursorShape::Underline,
                    5 | 6 => CursorShape::Beam,
                    _ => CursorShape::Block,
                };
                self.modes.cursor_blink = n % 2 == 1 || n == 0;
            }
            ([b'!'], 'p') => {
                self.modes = Modes::default();
                self.cursor.attrs = Attrs::default();
                self.cursor.origin = false;
                self.cursor.charsets = Default::default();
                self.cursor.gl = 0;
                self.top = 0;
                self.bottom = self.rows - 1;
            }
            _ => {}
        }
    }

    fn esc_dispatch(&mut self, intermediates: &[u8], _ignore: bool, byte: u8) {
        match (intermediates, byte) {
            ([], b'7') => *self.saved_mut() = self.cursor,
            ([], b'8') => {
                self.cursor = *self.saved_mut();
                self.cursor.x = self.cursor.x.min(self.cols - 1);
                self.cursor.y = self.cursor.y.min(self.rows - 1);
            }
            ([], b'D') => self.linefeed(),
            ([], b'E') => {
                self.linefeed();
                self.cursor.x = 0;
            }
            ([], b'H') => {
                if self.cursor.x < self.cols {
                    self.tabs[self.cursor.x] = true;
                }
            }
            ([], b'M') => self.reverse_index(),
            ([], b'c') => self.reset(),
            ([], b'=') => self.modes.app_keypad = true,
            ([], b'>') => self.modes.app_keypad = false,
            ([i @ (b'(' | b')' | b'*' | b'+')], c) => {
                let slot = (i - b'(') as usize;
                self.cursor.charsets[slot] = if c == b'0' { Charset::Dec } else { Charset::Ascii };
            }
            ([b'#'], b'8') => {
                for y in 0..self.rows {
                    let row = self.grid_mut().row_mut(y);
                    for cell in &mut row.cells {
                        *cell = Cell { c: 'E', ..Cell::default() };
                    }
                }
            }
            _ => {}
        }
    }

    fn osc_dispatch(&mut self, params: &[&[u8]], _bell_terminated: bool) {
        let Some(cmd) = params.first().and_then(|p| std::str::from_utf8(p).ok()) else { return };
        let rest = || params[1..].join(&b';');
        match cmd {
            "0" | "2" => {
                let title = String::from_utf8_lossy(&rest()).into_owned();
                if title != self.title {
                    self.title = title.clone();
                    self.events.push(Event::Title(title));
                }
            }
            "4" => {
                for pair in params[1..].chunks(2) {
                    let [idx, spec] = pair else { break };
                    let Some(i) = std::str::from_utf8(idx).ok().and_then(|s| s.parse::<u8>().ok()) else { continue };
                    let cur = self.palette.colors[i as usize];
                    if let Some(c) = self.osc_color(&format!("4;{i}"), spec, cur) {
                        self.palette.colors[i as usize] = c;
                    }
                }
            }
            "10" | "11" | "12" => {
                let Some(spec) = params.get(1) else { return };
                let cur = match cmd {
                    "10" => self.palette.fg,
                    "11" => self.palette.bg,
                    _ => self.palette.cursor.unwrap_or(self.palette.fg),
                };
                if let Some(c) = self.osc_color(cmd, spec, cur) {
                    match cmd {
                        "10" => self.palette.fg = c,
                        "11" => self.palette.bg = c,
                        _ => self.palette.cursor = Some(c),
                    }
                }
            }
            "104" => {
                if params.len() == 1 || params[1].is_empty() {
                    self.palette.colors = self.base_palette.colors;
                } else {
                    for p in &params[1..] {
                        if let Some(i) = std::str::from_utf8(p).ok().and_then(|s| s.parse::<u8>().ok()) {
                            self.palette.colors[i as usize] = self.base_palette.colors[i as usize];
                        }
                    }
                }
            }
            "110" => self.palette.fg = self.base_palette.fg,
            "111" => self.palette.bg = self.base_palette.bg,
            "112" => self.palette.cursor = self.base_palette.cursor,
            "7" => self.cwd = Some(String::from_utf8_lossy(&rest()).into_owned()),
            "8" => {
                let id_param = params.get(1).map(|p| String::from_utf8_lossy(p).into_owned()).unwrap_or_default();
                let uri = if params.len() > 2 { String::from_utf8_lossy(&params[2..].join(&b';')).into_owned() } else { String::new() };
                self.cursor.attrs.link = if uri.is_empty() { 0 } else { self.link_index(&id_param, uri) };
            }
            "72" => {
                let meta = params.get(1).map(|p| String::from_utf8_lossy(p).into_owned()).unwrap_or_default();
                let payload = if params.len() > 2 { String::from_utf8_lossy(&params[2..].join(&b';')).into_owned() } else { String::new() };
                self.events.push(Event::Dnd(meta, payload));
            }
            "66" => {
                let Some(meta) = params.get(1) else { return };
                let text = String::from_utf8_lossy(&params[2..].join(&b';')).into_owned();
                self.text_sizing(meta, &text);
            }
            // iTerm2's OSC 9 (but not ConEmu's 9;N progress reports)
            "9" => {
                let body = String::from_utf8_lossy(&rest()).into_owned();
                if !body.is_empty() && !params.get(1).is_some_and(|p| p.len() == 1 && p[0].is_ascii_digit()) {
                    self.events.push(Event::Notify { title: body, body: String::new() });
                }
            }
            "777" => {
                if params.get(1).is_some_and(|p| *p == b"notify") {
                    let field = |i: usize| params.get(i).map(|p| String::from_utf8_lossy(p).into_owned()).unwrap_or_default();
                    let body = params.get(3..).map(|p| String::from_utf8_lossy(&p.join(&b';')).into_owned()).unwrap_or_default();
                    self.events.push(Event::Notify { title: field(2), body });
                }
            }
            "99" => self.notification_chunk(params),
            "52" => {
                let Some(data) = params.get(2) else { return };
                if *data == b"?" {
                    return;
                }
                if let Some(text) = base64_decode(data).and_then(|b| String::from_utf8(b).ok()) {
                    self.events.push(Event::Clipboard(text));
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn term(cols: usize, rows: usize) -> (Term, vte::Parser) {
        (Term::new(cols, rows, 100, Palette::default()), vte::Parser::new())
    }

    fn line(t: &Term, y: usize) -> String {
        t.grid().row(y).text(0, t.cols).trim_end().to_string()
    }

    #[test]
    fn prints_and_wraps() {
        let (mut t, mut p) = term(5, 3);
        t.feed(&mut p, b"hello world");
        assert_eq!(line(&t, 0), "hello");
        assert_eq!(line(&t, 1), " worl");
        assert_eq!(line(&t, 2), "d");
        assert!(t.grid().row(0).wrapped);
    }

    #[test]
    fn get_text() {
        let (mut t, mut p) = term(5, 2);
        t.feed(&mut p, b"one\r\nhello world\r\nx");
        // "one" scrolled into history; "hello world" wrapped over two rows.
        assert_eq!(t.text(true), "one\nhello world\nx\n");
        assert_eq!(t.text(false), "d\nx\n");
    }

    #[test]
    fn notifications() {
        let (mut t, mut p) = term(5, 2);
        let notes = |t: &mut Term| {
            t.events.drain(..).filter_map(|e| if let Event::Notify { title, body } = e { Some((title, body)) } else { None }).collect::<Vec<_>>()
        };
        t.feed(&mut p, b"\x1b]99;i=1:d=0;Claude Code\x1b\\\x1b]99;i=1:p=body:e=1;ZG9uZTsgb2s=\x1b\\");
        assert_eq!(notes(&mut t), [("Claude Code".to_string(), "done; ok".to_string())]);
        t.feed(&mut p, b"\x1b]9;hi\x07\x1b]9;4;1;50\x07\x1b]777;notify;T;b;c\x07");
        assert_eq!(notes(&mut t), [("hi".to_string(), String::new()), ("T".to_string(), "b;c".to_string())]);
    }

    #[test]
    fn pending_wrap_then_cr() {
        let (mut t, mut p) = term(5, 3);
        t.feed(&mut p, b"abcde\r\nx");
        assert_eq!(line(&t, 0), "abcde");
        assert_eq!(line(&t, 1), "x");
        assert!(!t.grid().row(0).wrapped);
    }

    #[test]
    fn cursor_moves_and_erases() {
        let (mut t, mut p) = term(10, 3);
        t.feed(&mut p, b"0123456789\x1b[1;4H\x1b[K");
        assert_eq!(line(&t, 0), "012");
        t.feed(&mut p, b"\x1b[2J\x1b[2;2Hx");
        assert_eq!(line(&t, 1), " x");
        assert_eq!(t.cursor(), (2, 1));
    }

    #[test]
    fn sgr_colors() {
        let (mut t, mut p) = term(10, 2);
        t.feed(&mut p, b"\x1b[1;38;2;1;2;3;48:5:200mA\x1b[0mB");
        let row = t.grid().row(0);
        assert_eq!(row.cells[0].attrs.fg, Color::Rgb(1, 2, 3));
        assert_eq!(row.cells[0].attrs.bg, Color::Indexed(200));
        assert!(row.cells[0].attrs.flags & flags::BOLD != 0);
        assert_eq!(row.cells[1].attrs, Attrs::default());
    }

    #[test]
    fn wide_chars() {
        let (mut t, mut p) = term(4, 2);
        t.feed(&mut p, "a日b".as_bytes());
        let row = t.grid().row(0);
        assert!(row.cells[1].attrs.flags & flags::WIDE != 0);
        assert!(row.cells[2].attrs.flags & flags::SPACER != 0);
        assert_eq!(line(&t, 0), "a日b");
        t.feed(&mut p, b"\x1b[1;3Hx");
        assert_eq!(line(&t, 0), "a xb");
    }

    #[test]
    fn scroll_region() {
        let (mut t, mut p) = term(3, 4);
        t.feed(&mut p, b"a\r\nb\r\nc\r\nd\x1b[2;3r\x1b[3;1H\n");
        assert_eq!(line(&t, 0), "a");
        assert_eq!(line(&t, 1), "c");
        assert_eq!(line(&t, 2), "");
        assert_eq!(line(&t, 3), "d");
        assert_eq!(t.grid().history(), 0);
    }

    #[test]
    fn alt_screen_restores() {
        let (mut t, mut p) = term(5, 2);
        t.feed(&mut p, b"main\x1b[?1049hALT\x1b[?1049l");
        assert_eq!(line(&t, 0), "main");
        assert_eq!(t.cursor(), (4, 0));
    }

    #[test]
    fn replies() {
        let (mut t, mut p) = term(10, 5);
        t.feed(&mut p, b"\x1b[3;4H\x1b[6n\x1b[?2026$p");
        assert_eq!(t.replies, b"\x1b[3;4R\x1b[?2026;2$y");
    }

    #[test]
    fn osc_title_and_clipboard() {
        let (mut t, mut p) = term(10, 5);
        t.feed(&mut p, b"\x1b]2;hi there\x07\x1b]52;c;aGVsbG8=\x1b\\");
        assert_eq!(t.events, vec![Event::Title("hi there".into()), Event::Clipboard("hello".into())]);
    }

    #[test]
    fn color_query() {
        let (mut t, mut p) = term(10, 5);
        t.feed(&mut p, b"\x1b]11;?\x1b\\");
        assert_eq!(t.replies, b"\x1b]11;rgb:0000/0000/0000\x1b\\");
        assert_eq!(parse_color("rgb:ff/80/00"), Some(Rgb(255, 128, 0)));
    }

    #[test]
    fn selection_text_joins_wrapped() {
        let (mut t, mut p) = term(4, 3);
        t.feed(&mut p, b"abcdef\r\nxy");
        t.selection = Some(Selection {
            anchor: Point { line: 0, col: 0 },
            head: Point { line: 2, col: 3 },
            mode: SelectMode::Char,
        });
        assert_eq!(t.selection_text().unwrap(), "abcdef\nxy");
    }

    #[test]
    fn selection_clears_when_its_text_changes() {
        let (mut t, mut p) = term(10, 3);
        t.feed(&mut p, b"hello\r\nworld");
        let sel = Selection { anchor: Point { line: 0, col: 0 }, head: Point { line: 0, col: 4 }, mode: SelectMode::Char };
        t.selection = Some(sel);
        t.feed(&mut p, b"\r\nmore\r\n\r\n");
        assert!(t.selection.is_some());
        t.selection = Some(Selection { anchor: Point { line: 2, col: 0 }, head: Point { line: 2, col: 3 }, mode: SelectMode::Char });
        t.feed(&mut p, b"\x1b[Hmo");
        assert!(t.selection.is_some());
        t.feed(&mut p, b"\x1b[Hxx");
        assert!(t.selection.is_none());
    }

    #[test]
    fn clear_screen_keeps_history_only_for_22() {
        let (mut t, mut p) = term(4, 2);
        t.feed(&mut p, b"ab\x1b[2J");
        assert_eq!(t.grid().history(), 0);
        assert_eq!(line(&t, 0), "");
        t.feed(&mut p, b"\x1b[Hab\x1b[22J");
        assert_eq!(t.grid().history(), 1);
        assert_eq!(line(&t, 0), "");
    }

    #[test]
    fn graphics_apc_split_across_reads() {
        let (mut t, mut p) = term(10, 5);
        t.cell_px = (10, 20);
        t.feed(&mut p, b"ab\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AA");
        t.feed(&mut p, b"AA\x1b");
        t.feed(&mut p, b"\\cd");
        assert_eq!(t.replies, b"\x1b_Gi=31;OK\x1b\\");
        assert_eq!(line(&t, 0), "abcd");
    }

    #[test]
    fn graphics_placement_moves_cursor_and_scrolls() {
        let (mut t, mut p) = term(10, 3);
        t.cell_px = (10, 20);
        // 20x40 pixels: 2 columns, 2 rows.
        let data = vec![b'A'; 20 * 40 * 3 * 4 / 3];
        let mut cmd = b"\x1b_Ga=T,f=24,s=20,v=40,i=1,q=2;".to_vec();
        cmd.extend_from_slice(&data);
        cmd.extend_from_slice(b"\x1b\\");
        t.feed(&mut p, &cmd);
        assert_eq!(t.cursor(), (2, 1));
        assert_eq!(t.graphics.placements[0].line, 0);
        t.feed(&mut p, b"\r\n\n\n");
        // Two lines into the history; the placement keeps its stable line.
        assert_eq!(t.grid().history(), 2);
        assert_eq!(t.graphics.placements[0].line, 0);
    }

    #[test]
    fn keyboard_flag_stacks() {
        let (mut t, mut p) = term(10, 5);
        t.feed(&mut p, b"\x1b[>1u\x1b[>5u\x1b[?u");
        assert_eq!(t.replies, b"\x1b[?5u");
        t.feed(&mut p, b"\x1b[?1049h");
        assert_eq!(t.kbd_flags(), 0);
        t.feed(&mut p, b"\x1b[?1049l\x1b[<u");
        assert_eq!(t.kbd_flags(), 1);
        t.feed(&mut p, b"\x1b[=10;2u");
        assert_eq!(t.kbd_flags(), 11);
        t.feed(&mut p, b"\x1b[<10u");
        assert_eq!(t.kbd_flags(), 0);
    }

    #[test]
    fn hyperlinks() {
        let (mut t, mut p) = term(30, 3);
        t.feed(&mut p, b"\x1b]8;id=x;https://a.b/c;d\x1b\\li\x1b[0mnk\x1b]8;;\x1b\\ see https://ex.com/p(1).");
        let row = t.grid().row(0);
        assert_eq!(row.cells[0].attrs.link, 1);
        assert_eq!(row.cells[3].attrs.link, 1);
        assert_eq!(row.cells[4].attrs.link, 0);
        let (uri, span) = t.link_at(Point { line: 0, col: 1 }).unwrap();
        assert_eq!((uri.as_str(), span), ("https://a.b/c;d", LinkSpan::Id(1)));
        let (uri, span) = t.link_at(Point { line: 0, col: 12 }).unwrap();
        assert_eq!(uri, "https://ex.com/p(1)");
        assert_eq!(span, LinkSpan::Range(Point { line: 0, col: 9 }, Point { line: 0, col: 27 }));
        assert!(t.link_at(Point { line: 0, col: 6 }).is_none());
    }

    #[test]
    fn text_sizing_blocks() {
        let (mut t, mut p) = term(20, 4);
        t.feed(&mut p, b"a\x1b]66;s=2;xy\x07b");
        // Each character is a 2x2 block.
        assert_eq!(t.cursor(), (6, 0));
        let m = t.grid().row(1).cells[4].multi.as_deref().copied().unwrap();
        assert_eq!((m.dx, m.dy, m.cols, m.scale), (1, 1, 2, 2));
        assert_eq!(line(&t, 0), "axyb");
        t.feed(&mut p, b"\r\n\x1b]66;s=2:w=3:n=1:d=2:v=2;hello\x1b\\");
        assert_eq!(t.cursor(), (6, 1));
        assert_eq!(line(&t, 1), "hello");
        // Overwriting part of a block clears all of it.
        t.feed(&mut p, b"\x1b[3;2HZ");
        assert!(t.grid().row(1).cells[0].multi.is_none());
        assert_eq!(line(&t, 1), "");
    }

    #[test]
    fn dec_line_drawing() {
        let (mut t, mut p) = term(4, 2);
        t.feed(&mut p, b"\x1b(0qx\x1b(Bq");
        assert_eq!(line(&t, 0), "─│q");
    }
}
