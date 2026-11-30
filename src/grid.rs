//! Cells, rows and the scrollback-backed grid.

use std::collections::VecDeque;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Color {
    #[default]
    Default,
    Indexed(u8),
    Rgb(u8, u8, u8),
}

pub mod flags {
    pub const BOLD: u16 = 1 << 0;
    pub const DIM: u16 = 1 << 1;
    pub const ITALIC: u16 = 1 << 2;
    pub const BLINK: u16 = 1 << 3;
    pub const INVERSE: u16 = 1 << 4;
    pub const HIDDEN: u16 = 1 << 5;
    pub const STRIKE: u16 = 1 << 6;
    /// The left half of a double-width character.
    pub const WIDE: u16 = 1 << 7;
    /// The right half of a double-width character; draws nothing.
    pub const SPACER: u16 = 1 << 8;
    /// Underline style in three bits: 0 none, 1 single, 2 double, 3 curly,
    /// 4 dotted, 5 dashed.
    pub const UNDERLINE_SHIFT: u16 = 12;
    pub const UNDERLINE_MASK: u16 = 0b111 << UNDERLINE_SHIFT;
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Attrs {
    pub fg: Color,
    pub bg: Color,
    pub ul: Color,
    pub flags: u16,
    /// OSC 8 hyperlink: an index into `Term::links` plus one, 0 for none.
    pub link: u32,
}

impl Attrs {
    pub fn underline(&self) -> u16 {
        (self.flags & flags::UNDERLINE_MASK) >> flags::UNDERLINE_SHIFT
    }

    pub fn set_underline(&mut self, style: u16) {
        self.flags = (self.flags & !flags::UNDERLINE_MASK) | ((style.min(5)) << flags::UNDERLINE_SHIFT);
    }
}

/// A block of cells holding one run of text drawn at a different size
/// (the text sizing protocol, OSC 66). Every cell of the block carries one,
/// with its own offset; the text lives in the top left cell.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Multi {
    /// Scale (1 to 7): the block is `scale` rows tall.
    pub scale: u8,
    /// Block width in columns.
    pub cols: u8,
    /// Fractional scale numerator and denominator on top of `scale`.
    pub num: u8,
    pub den: u8,
    /// Vertical alignment: 0 top, 1 bottom, 2 centered.
    pub valign: u8,
    /// Horizontal alignment: 0 left, 1 right, 2 centered.
    pub halign: u8,
    /// This cell's offset from the top left cell.
    pub dx: u8,
    pub dy: u8,
}

impl Multi {
    pub fn is_origin(&self) -> bool {
        self.dx == 0 && self.dy == 0
    }

    /// The size the text is drawn at, relative to normal.
    pub fn font_scale(&self) -> f32 {
        let frac = if self.num > 0 && self.den > self.num { self.num as f32 / self.den as f32 } else { 1.0 };
        self.scale as f32 * frac
    }
}

#[derive(Clone, PartialEq, Debug)]
pub struct Cell {
    pub c: char,
    pub attrs: Attrs,
    /// Combining characters drawn on top of `c`.
    pub extra: Option<Box<String>>,
    pub multi: Option<Box<Multi>>,
}

impl Default for Cell {
    fn default() -> Cell {
        Cell { c: ' ', attrs: Attrs::default(), extra: None, multi: None }
    }
}

impl Cell {
    /// An erased cell: blank, keeping only the background (BCE).
    pub fn blank(bg: Color) -> Cell {
        Cell { c: ' ', attrs: Attrs { bg, ..Attrs::default() }, extra: None, multi: None }
    }

    pub fn is_blank(&self) -> bool {
        self.c == ' ' && self.extra.is_none() && self.multi.is_none() && self.attrs == Attrs::default()
    }
}

#[derive(Clone, Debug, Default)]
pub struct Row {
    /// May be shorter than the grid width (trimmed in scrollback); missing
    /// cells are blank.
    pub cells: Vec<Cell>,
    /// The line continues on the next row (soft wrap).
    pub wrapped: bool,
}

impl Row {
    pub fn new(cols: usize, bg: Color) -> Row {
        Row { cells: vec![Cell::blank(bg); cols], wrapped: false }
    }

    pub fn trim(&mut self) {
        let len = self.cells.iter().rposition(|c| !c.is_blank()).map_or(0, |i| i + 1);
        self.cells.truncate(len);
        self.cells.shrink_to_fit();
    }

    pub fn text(&self, from: usize, to: usize) -> String {
        let mut s = String::new();
        for cell in self.cells.iter().take(to).skip(from) {
            if cell.attrs.flags & flags::SPACER != 0 || cell.multi.as_ref().is_some_and(|m| !m.is_origin()) {
                continue;
            }
            s.push(cell.c);
            if let Some(extra) = &cell.extra {
                s.push_str(extra);
            }
        }
        s
    }
}

pub struct Grid {
    /// History rows followed by the `rows` screen rows.
    lines: VecDeque<Row>,
    pub cols: usize,
    pub rows: usize,
    pub max_history: usize,
    /// Rows dropped from the front of the history, so `dropped + index` is a
    /// stable line number.
    pub dropped: u64,
}

impl Grid {
    pub fn new(cols: usize, rows: usize, max_history: usize) -> Grid {
        let lines = (0..rows).map(|_| Row::new(cols, Color::Default)).collect();
        Grid { lines, cols, rows, max_history, dropped: 0 }
    }

    pub fn history(&self) -> usize {
        self.lines.len() - self.rows
    }

    pub fn row(&self, y: usize) -> &Row {
        &self.lines[self.history() + y]
    }

    pub fn row_mut(&mut self, y: usize) -> &mut Row {
        let h = self.history();
        let row = &mut self.lines[h + y];
        if row.cells.len() < self.cols {
            row.cells.resize(self.cols, Cell::default());
        }
        row
    }

    /// A row by index into history + screen (0 is the oldest history row).
    pub fn line(&self, i: usize) -> Option<&Row> {
        self.lines.get(i)
    }

    /// Scrolls rows `top..=bottom` up by `n`. With `keep` and a full-screen
    /// region the rows go into the history.
    pub fn scroll_up(&mut self, top: usize, bottom: usize, n: usize, bg: Color, keep: bool) {
        let n = n.min(bottom + 1 - top);
        if top == 0 && bottom + 1 == self.rows && keep && self.max_history > 0 {
            for _ in 0..n {
                let h = self.history();
                self.lines[h].trim();
                self.lines.push_back(Row::new(self.cols, bg));
            }
            while self.history() > self.max_history {
                self.lines.pop_front();
                self.dropped += 1;
            }
            return;
        }
        let h = self.history();
        for _ in 0..n {
            self.lines.remove(h + top);
            self.lines.insert(h + bottom, Row::new(self.cols, bg));
        }
    }

    pub fn scroll_down(&mut self, top: usize, bottom: usize, n: usize, bg: Color) {
        let n = n.min(bottom + 1 - top);
        let h = self.history();
        for _ in 0..n {
            self.lines.remove(h + bottom);
            self.lines.insert(h + top, Row::new(self.cols, bg));
        }
    }

    pub fn clear_history(&mut self) {
        let h = self.history();
        self.lines.drain(..h);
        self.dropped += h as u64;
    }

    pub fn clear_screen(&mut self, bg: Color) {
        for y in 0..self.rows {
            *self.row_mut(y) = Row::new(self.cols, bg);
        }
    }

    /// Resizes without rewrapping (the alternate screen, which has no history).
    pub fn resize_plain(&mut self, cols: usize, rows: usize) {
        for row in &mut self.lines {
            row.cells.resize(cols, Cell::default());
            row.wrapped = false;
        }
        self.lines.resize_with(rows, Row::default);
        for row in &mut self.lines {
            row.cells.resize(cols, Cell::default());
        }
        self.cols = cols;
        self.rows = rows;
    }

    /// Resizes and rewraps soft-wrapped lines to the new width. `cursor` is
    /// (x, y) on the screen; returns where it ends up.
    pub fn resize_reflow(&mut self, cols: usize, rows: usize, cursor: (usize, usize)) -> (usize, usize) {
        let cursor_line = self.history() + cursor.1;
        // Logical lines, each with the offset of the cursor if it is in it.
        let mut logical: Vec<(Vec<Cell>, Option<usize>)> = Vec::new();
        let mut cur: Vec<Cell> = Vec::new();
        let mut cur_cursor = None;
        let old: Vec<Row> = self.lines.drain(..).collect();
        for (i, mut row) in old.into_iter().enumerate() {
            let wrapped = row.wrapped;
            if !wrapped {
                row.trim();
            } else {
                row.cells.resize(self.cols, Cell::default());
            }
            if i == cursor_line {
                cur_cursor = Some(cur.len() + cursor.0);
            }
            cur.extend(row.cells);
            if !wrapped {
                logical.push((std::mem::take(&mut cur), cur_cursor.take()));
            }
        }
        if !cur.is_empty() || cur_cursor.is_some() {
            logical.push((cur, cur_cursor));
        }

        let mut out: VecDeque<Row> = VecDeque::new();
        let mut new_cursor = (0, 0);
        for (cells, cursor_at) in logical {
            let mut row = Row { cells: Vec::with_capacity(cols), wrapped: false };
            let mut positions = Vec::with_capacity(cells.len());
            for cell in cells {
                if cell.attrs.flags & flags::SPACER != 0 {
                    positions.push((out.len(), row.cells.len().saturating_sub(1)));
                    row.cells.push(cell);
                    continue;
                }
                let width = if cell.attrs.flags & flags::WIDE != 0 { 2 } else { 1 };
                if row.cells.len() + width > cols {
                    row.cells.resize(cols, Cell::default());
                    row.wrapped = true;
                    out.push_back(std::mem::replace(&mut row, Row { cells: Vec::with_capacity(cols), wrapped: false }));
                }
                positions.push((out.len(), row.cells.len()));
                row.cells.push(cell);
            }
            if let Some(at) = cursor_at {
                new_cursor = match positions.get(at) {
                    Some(&p) => p,
                    None => {
                        let past = at - positions.len();
                        let x = row.cells.len() + past;
                        if past == 0 && x == cols {
                            (out.len(), cols - 1)
                        } else {
                            (out.len() + x / cols.max(1), x % cols.max(1))
                        }
                    }
                };
            }
            out.push_back(row);
            while out.len() <= new_cursor.0 && cursor_at.is_some() {
                out.push_back(Row::default());
            }
        }

        // Drop blank rows below the cursor so its line stays on screen.
        while out.len() > rows && out.len() > new_cursor.0 + 1 && out.back().is_some_and(|r| r.cells.iter().all(Cell::is_blank)) {
            out.pop_back();
        }
        while out.len() < rows {
            out.push_back(Row::default());
        }
        for row in &mut out {
            row.cells.resize(cols, Cell::default());
        }
        let history = out.len() - rows;
        let max_hist = self.max_history;
        let mut dropped = 0;
        while out.len() - rows > max_hist {
            out.pop_front();
            dropped += 1;
        }
        self.dropped += dropped as u64;
        self.lines = out;
        self.cols = cols;
        self.rows = rows;
        let y = new_cursor.0 as isize - (history - dropped) as isize;
        (new_cursor.1.min(cols.saturating_sub(1)), y.clamp(0, rows as isize - 1) as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(grid: &mut Grid, y: usize, s: &str, wrapped: bool) {
        let row = grid.row_mut(y);
        for (i, c) in s.chars().enumerate() {
            row.cells[i].c = c;
        }
        row.wrapped = wrapped;
    }

    fn text(grid: &Grid, y: usize) -> String {
        grid.row(y).text(0, grid.cols).trim_end().to_string()
    }

    #[test]
    fn scroll_into_history() {
        let mut g = Grid::new(4, 2, 10);
        put(&mut g, 0, "ab", false);
        g.scroll_up(0, 1, 1, Color::Default, true);
        assert_eq!(g.history(), 1);
        assert_eq!(g.line(0).unwrap().text(0, 4), "ab");
    }

    #[test]
    fn history_is_capped() {
        let mut g = Grid::new(4, 2, 3);
        for _ in 0..10 {
            g.scroll_up(0, 1, 1, Color::Default, true);
        }
        assert_eq!(g.history(), 3);
        assert_eq!(g.dropped, 7);
    }

    #[test]
    fn reflow_narrower_and_back() {
        let mut g = Grid::new(6, 3, 100);
        put(&mut g, 0, "abcdef", true);
        put(&mut g, 1, "gh", false);
        let c = g.resize_reflow(4, 3, (2, 1));
        assert_eq!(text(&g, 0), "abcd");
        assert_eq!(text(&g, 1), "efgh");
        assert_eq!(c, (3, 1));
        let c = g.resize_reflow(8, 3, c);
        assert_eq!(text(&g, 0), "abcdefgh");
        assert_eq!(c, (7, 0));
    }

    #[test]
    fn region_scroll_keeps_history() {
        let mut g = Grid::new(2, 3, 10);
        put(&mut g, 0, "a", false);
        put(&mut g, 1, "b", false);
        g.scroll_up(1, 2, 1, Color::Default, true);
        assert_eq!(g.history(), 0);
        assert_eq!(text(&g, 0), "a");
        assert_eq!(text(&g, 1), "");
    }
}
