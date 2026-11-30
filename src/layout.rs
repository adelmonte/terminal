//! How a tab's windows share its area: kitty's splits, vertical,
//! horizontal, grid and stack layouts.

use std::collections::HashMap;

use serde::Deserialize;

use crate::keys::{Dir, Resize};

#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    fn split(self, side_by_side: bool, bias: f32) -> (Rect, Rect) {
        if side_by_side {
            let w = (self.w * bias).round();
            (Rect { w, ..self }, Rect { x: self.x + w, w: self.w - w, ..self })
        } else {
            let h = (self.h * bias).round();
            (Rect { h, ..self }, Rect { y: self.y + h, h: self.h - h, ..self })
        }
    }

    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }

    pub fn inset(&self, d: f32) -> Rect {
        Rect { x: self.x + d, y: self.y + d, w: (self.w - 2.0 * d).max(0.0), h: (self.h - 2.0 * d).max(0.0) }
    }
}

#[derive(Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "kebab-case")]
pub enum Kind {
    Splits,
    Vertical,
    Horizontal,
    Grid,
    Stack,
}

enum Node {
    Leaf(u32),
    /// `side`: the halves are side by side; `bias`: the first one's share.
    Split { side: bool, bias: f32, a: Box<Node>, b: Box<Node> },
}

impl Node {
    fn ids(&self, out: &mut Vec<u32>) {
        match self {
            Node::Leaf(id) => out.push(*id),
            Node::Split { a, b, .. } => {
                a.ids(out);
                b.ids(out);
            }
        }
    }

    fn contains(&self, id: u32) -> bool {
        match self {
            Node::Leaf(x) => *x == id,
            Node::Split { a, b, .. } => a.contains(id) || b.contains(id),
        }
    }

    fn leaf_mut(&mut self, id: u32) -> Option<&mut Node> {
        match self {
            Node::Leaf(x) if *x == id => Some(self),
            Node::Leaf(_) => None,
            Node::Split { a, b, .. } => a.leaf_mut(id).or_else(|| b.leaf_mut(id)),
        }
    }

    fn rects(&self, r: Rect, out: &mut Vec<(u32, Rect)>) {
        match self {
            Node::Leaf(id) => out.push((*id, r)),
            Node::Split { side, bias, a, b } => {
                let (ra, rb) = r.split(*side, *bias);
                a.rects(ra, out);
                b.rects(rb, out);
            }
        }
    }

    fn remove(self, id: u32) -> Option<Node> {
        match self {
            Node::Leaf(x) => (x != id).then_some(Node::Leaf(x)),
            Node::Split { side, bias, a, b } => match (a.remove(id), b.remove(id)) {
                (Some(a), Some(b)) => Some(Node::Split { side, bias, a: Box::new(a), b: Box::new(b) }),
                (a, b) => a.or(b),
            },
        }
    }

    fn rename(&mut self, f: &impl Fn(u32) -> u32) {
        match self {
            Node::Leaf(x) => *x = f(*x),
            Node::Split { a, b, .. } => {
                a.rename(f);
                b.rename(f);
            }
        }
    }

    fn reset(&mut self) {
        if let Node::Split { bias, a, b, .. } = self {
            *bias = 0.5;
            a.reset();
            b.reset();
        }
    }

    /// Grows window `id` by `px` along one axis by moving the nearest
    /// divider across that axis.
    fn grow(&mut self, r: Rect, id: u32, side_axis: bool, px: f32) -> Grow {
        match self {
            Node::Leaf(x) => {
                if *x == id {
                    Grow::Pending
                } else {
                    Grow::NotHere
                }
            }
            Node::Split { side, bias, a, b } => {
                let (ra, rb) = r.split(*side, *bias);
                let (res, in_a) = match a.grow(ra, id, side_axis, px) {
                    Grow::NotHere => (b.grow(rb, id, side_axis, px), false),
                    res => (res, true),
                };
                if res == Grow::Pending && *side == side_axis {
                    let extent = if *side { r.w } else { r.h };
                    let d = px / extent.max(1.0);
                    *bias = (*bias + if in_a { d } else { -d }).clamp(0.1, 0.9);
                    Grow::Done
                } else {
                    res
                }
            }
        }
    }
}

#[derive(PartialEq)]
enum Grow {
    NotHere,
    Pending,
    Done,
}

pub struct Layout {
    pub kind: Kind,
    /// The windows' arrangement in the splits layout; its order is the
    /// window order in every layout.
    root: Option<Node>,
    /// Relative sizes of windows in the vertical and horizontal layouts,
    /// and within a grid column.
    weights: HashMap<u32, f32>,
    /// Relative widths of grid columns.
    columns: Vec<f32>,
}

/// kitty's grid: columns, windows per column, windows in the odd column
/// and which column that is.
fn grid_size(n: usize) -> (usize, usize, usize, usize) {
    let ncols = if n <= 5 {
        if n == 1 { 1 } else { 2 }
    } else {
        (3..).find(|c| c * c >= n).unwrap_or(3)
    };
    let nrows = n / ncols;
    let special_rows = n - nrows * (ncols - 1);
    let special_col = if special_rows < nrows { 0 } else { ncols - 1 };
    (ncols, nrows, special_rows, special_col)
}

/// Splits `len` pixels from `start` by `weights`, rounding to whole pixels.
fn shares(start: f32, len: f32, weights: &[f32]) -> Vec<(f32, f32)> {
    let total: f32 = weights.iter().sum::<f32>().max(f32::EPSILON);
    let mut acc = 0.0;
    weights
        .iter()
        .map(|w| {
            let a = (start + len * acc / total).round();
            acc += w;
            let b = (start + len * acc / total).round();
            (a, b - a)
        })
        .collect()
}

/// The new weight that gives entry `i` `px` more of `extent`, or None if
/// it can't change.
fn regrow(weights: &[f32], i: usize, px: f32, extent: f32) -> Option<f32> {
    if weights.len() < 2 {
        return None;
    }
    let total: f32 = weights.iter().sum();
    let share = (weights[i] / total + px / extent.max(1.0)).clamp(0.05, 0.95);
    Some(share * (total - weights[i]) / (1.0 - share))
}

impl Layout {
    pub fn new(kind: Kind) -> Layout {
        Layout { kind, root: None, weights: HashMap::new(), columns: Vec::new() }
    }

    /// Window ids in order.
    pub fn ids(&self) -> Vec<u32> {
        let mut out = Vec::new();
        if let Some(r) = &self.root {
            r.ids(&mut out);
        }
        out
    }

    /// Adds window `id` after `next_to` (splitting it, side by side or one
    /// above the other), or at the end.
    pub fn insert(&mut self, id: u32, next_to: Option<u32>, side_by_side: bool) {
        let leaf = Node::Leaf(id);
        let Some(root) = &mut self.root else {
            self.root = Some(leaf);
            return;
        };
        let target = match next_to.filter(|&t| root.contains(t)) {
            Some(t) => root.leaf_mut(t).expect("contains the leaf"),
            None => root,
        };
        let old = std::mem::replace(target, Node::Leaf(0));
        *target = Node::Split { side: side_by_side, bias: 0.5, a: Box::new(old), b: Box::new(leaf) };
    }

    pub fn remove(&mut self, id: u32) {
        self.root = self.root.take().and_then(|r| r.remove(id));
        self.weights.remove(&id);
    }

    pub fn swap(&mut self, a: u32, b: u32) {
        if let Some(r) = &mut self.root {
            r.rename(&|x| if x == a { b } else if x == b { a } else { x });
        }
        let (wa, wb) = (self.weights.remove(&a), self.weights.remove(&b));
        if let Some(w) = wa {
            self.weights.insert(b, w);
        }
        if let Some(w) = wb {
            self.weights.insert(a, w);
        }
    }

    /// Where the visible windows go in `area`.
    pub fn rects(&self, area: Rect, active: u32) -> Vec<(u32, Rect)> {
        let ids = self.ids();
        let weight = |id: &u32| self.weights.get(id).copied().unwrap_or(1.0);
        match self.kind {
            _ if ids.is_empty() => Vec::new(),
            Kind::Stack => vec![(if ids.contains(&active) { active } else { ids[0] }, area)],
            Kind::Splits => {
                let mut out = Vec::new();
                if let Some(r) = &self.root {
                    r.rects(area, &mut out);
                }
                out
            }
            Kind::Vertical => {
                let w: Vec<f32> = ids.iter().map(weight).collect();
                ids.iter().zip(shares(area.y, area.h, &w)).map(|(&id, (y, h))| (id, Rect { y, h, ..area })).collect()
            }
            Kind::Horizontal => {
                let w: Vec<f32> = ids.iter().map(weight).collect();
                ids.iter().zip(shares(area.x, area.w, &w)).map(|(&id, (x, w))| (id, Rect { x, w, ..area })).collect()
            }
            Kind::Grid => {
                let mut out = Vec::new();
                for (_, members, (x, w)) in self.grid_columns(&ids, area) {
                    let ws: Vec<f32> = members.iter().map(weight).collect();
                    for (&id, (y, h)) in members.iter().zip(shares(area.y, area.h, &ws)) {
                        out.push((id, Rect { x, y, w, h }));
                    }
                }
                out
            }
        }
    }

    /// The grid's columns: index, windows and horizontal extent.
    fn grid_columns(&self, ids: &[u32], area: Rect) -> Vec<(usize, Vec<u32>, (f32, f32))> {
        let (ncols, nrows, special_rows, special_col) = grid_size(ids.len());
        let cw: Vec<f32> = (0..ncols).map(|c| self.columns.get(c).copied().unwrap_or(1.0)).collect();
        let mut rest = ids.iter().copied();
        shares(area.x, area.w, &cw)
            .into_iter()
            .enumerate()
            .map(|(c, ext)| {
                let n = if c == special_col { special_rows } else { nrows };
                (c, rest.by_ref().take(n).collect(), ext)
            })
            .collect()
    }

    /// Resizes window `id` by `px` device pixels in `area`. Returns false
    /// if this layout can't.
    pub fn resize(&mut self, id: u32, how: Resize, px: f32, area: Rect) -> bool {
        let (side_axis, px) = match how {
            Resize::Reset => {
                if let Some(r) = &mut self.root {
                    r.reset();
                }
                self.weights.clear();
                self.columns.clear();
                return true;
            }
            Resize::Wider => (true, px),
            Resize::Narrower => (true, -px),
            Resize::Taller => (false, px),
            Resize::Shorter => (false, -px),
        };
        let ids = self.ids();
        let Some(i) = ids.iter().position(|&x| x == id) else { return false };
        let weight = |w: &HashMap<u32, f32>, id: &u32| w.get(id).copied().unwrap_or(1.0);
        match self.kind {
            Kind::Stack => false,
            Kind::Splits => self.root.as_mut().is_some_and(|r| r.grow(area, id, side_axis, px) == Grow::Done),
            Kind::Vertical | Kind::Horizontal => {
                if side_axis != (self.kind == Kind::Horizontal) {
                    return false;
                }
                let ws: Vec<f32> = ids.iter().map(|x| weight(&self.weights, x)).collect();
                let extent = if side_axis { area.w } else { area.h };
                let Some(w) = regrow(&ws, i, px, extent) else { return false };
                self.weights.insert(id, w);
                true
            }
            Kind::Grid => {
                let cols = self.grid_columns(&ids, area);
                let Some((c, members, _)) = cols.iter().find(|(_, m, _)| m.contains(&id)) else { return false };
                if side_axis {
                    let cw: Vec<f32> = (0..cols.len()).map(|c| self.columns.get(c).copied().unwrap_or(1.0)).collect();
                    let Some(w) = regrow(&cw, *c, px, area.w) else { return false };
                    self.columns = cw;
                    self.columns[*c] = w;
                } else {
                    let ws: Vec<f32> = members.iter().map(|x| weight(&self.weights, x)).collect();
                    let j = members.iter().position(|&x| x == id).unwrap_or(0);
                    let Some(w) = regrow(&ws, j, px, area.h) else { return false };
                    self.weights.insert(id, w);
                }
                true
            }
        }
    }
}


/// Which boundary a divider is.
#[derive(Clone, Debug, PartialEq)]
pub enum Handle {
    /// The split reached by this path from the root (false: first half).
    Split(Vec<bool>),
    /// Between windows `i` and `i + 1` of the vertical or horizontal layout.
    List(usize),
    /// Between grid columns `c` and `c + 1`.
    Column(usize),
    /// Between windows `i` and `i + 1` of grid column `c`.
    Row(usize, usize),
}

/// A boundary between windows that can be dragged.
#[derive(Clone, Debug, PartialEq)]
pub struct Divider {
    /// The line is vertical (dragged sideways).
    pub vertical: bool,
    /// Where the line is across its axis, and where it runs along it.
    pub pos: f32,
    pub from: f32,
    pub to: f32,
    pub handle: Handle,
}

impl Node {
    fn dividers(&self, r: Rect, path: &mut Vec<bool>, out: &mut Vec<Divider>) {
        if let Node::Split { side, bias, a, b } = self {
            let (ra, rb) = r.split(*side, *bias);
            let (pos, from, to) = if *side { (rb.x, r.y, r.y + r.h) } else { (rb.y, r.x, r.x + r.w) };
            out.push(Divider { vertical: *side, pos, from, to, handle: Handle::Split(path.clone()) });
            path.push(false);
            a.dividers(ra, path, out);
            path.pop();
            path.push(true);
            b.dividers(rb, path, out);
            path.pop();
        }
    }

    /// Moves the divider of the split at `path` to `pos`.
    fn drag(&mut self, r: Rect, path: &[bool], pos: f32) {
        let Node::Split { side, bias, a, b } = self else { return };
        match path.split_first() {
            None => {
                let (start, len) = if *side { (r.x, r.w) } else { (r.y, r.h) };
                *bias = ((pos - start) / len.max(1.0)).clamp(0.1, 0.9);
            }
            Some((&second, rest)) => {
                let (ra, rb) = r.split(*side, *bias);
                if second { b.drag(rb, rest, pos) } else { a.drag(ra, rest, pos) }
            }
        }
    }
}

/// Moves the boundary between entries `i` and `i + 1` (starting at `start`
/// with sizes `sizes`) to `pos`, keeping their combined weight.
fn drag_pair(weights: &mut [f32], sizes: &[(f32, f32)], i: usize, pos: f32) {
    let (Some(&(a, alen)), Some(&(_, blen))) = (sizes.get(i), sizes.get(i + 1)) else { return };
    let pair = alen + blen;
    let min = (pair * 0.05).max(1.0);
    let first = (pos - a).clamp(min, (pair - min).max(min));
    let sum = weights[i] + weights[i + 1];
    weights[i] = sum * first / pair;
    weights[i + 1] = sum - weights[i];
}

impl Layout {
    /// Puts window `new` where `old` is.
    pub fn replace(&mut self, old: u32, new: u32) {
        if let Some(r) = &mut self.root {
            r.rename(&|x| if x == old { new } else { x });
        }
        if let Some(w) = self.weights.remove(&old) {
            self.weights.insert(new, w);
        }
    }

    /// The boundaries between windows in `area`.
    pub fn dividers(&self, area: Rect) -> Vec<Divider> {
        let ids = self.ids();
        let weight = |id: &u32| self.weights.get(id).copied().unwrap_or(1.0);
        let mut out = Vec::new();
        match self.kind {
            Kind::Stack => {}
            Kind::Splits => {
                if let Some(r) = &self.root {
                    r.dividers(area, &mut Vec::new(), &mut out);
                }
            }
            Kind::Vertical | Kind::Horizontal => {
                let vertical = self.kind == Kind::Horizontal;
                let w: Vec<f32> = ids.iter().map(weight).collect();
                let (start, len) = if vertical { (area.x, area.w) } else { (area.y, area.h) };
                let (from, to) = if vertical { (area.y, area.y + area.h) } else { (area.x, area.x + area.w) };
                for (i, (p, _)) in shares(start, len, &w).into_iter().enumerate().skip(1) {
                    out.push(Divider { vertical, pos: p, from, to, handle: Handle::List(i - 1) });
                }
            }
            Kind::Grid => {
                let cols = self.grid_columns(&ids, area);
                for (c, members, (x, w)) in &cols {
                    if *c > 0 {
                        out.push(Divider { vertical: true, pos: *x, from: area.y, to: area.y + area.h, handle: Handle::Column(c - 1) });
                    }
                    let ws: Vec<f32> = members.iter().map(weight).collect();
                    for (i, (y, _)) in shares(area.y, area.h, &ws).into_iter().enumerate().skip(1) {
                        out.push(Divider { vertical: false, pos: y, from: *x, to: x + w, handle: Handle::Row(*c, i - 1) });
                    }
                }
            }
        }
        out
    }

    /// Moves a divider to `pos` (device pixels across its axis).
    pub fn drag(&mut self, handle: &Handle, pos: f32, area: Rect) {
        let ids = self.ids();
        let weight = |w: &HashMap<u32, f32>, id: &u32| w.get(id).copied().unwrap_or(1.0);
        match handle {
            Handle::Split(path) => {
                if let Some(r) = &mut self.root {
                    r.drag(area, path, pos);
                }
            }
            Handle::List(i) => {
                let vertical = self.kind == Kind::Horizontal;
                let mut ws: Vec<f32> = ids.iter().map(|x| weight(&self.weights, x)).collect();
                let (start, len) = if vertical { (area.x, area.w) } else { (area.y, area.h) };
                let sizes = shares(start, len, &ws);
                drag_pair(&mut ws, &sizes, *i, pos);
                self.weights = ids.into_iter().zip(ws).collect();
            }
            Handle::Column(c) => {
                let n = self.grid_columns(&ids, area).len();
                let mut cw: Vec<f32> = (0..n).map(|c| self.columns.get(c).copied().unwrap_or(1.0)).collect();
                let sizes = shares(area.x, area.w, &cw);
                drag_pair(&mut cw, &sizes, *c, pos);
                self.columns = cw;
            }
            Handle::Row(c, i) => {
                let cols = self.grid_columns(&ids, area);
                let Some((_, members, _)) = cols.get(*c) else { return };
                let mut ws: Vec<f32> = members.iter().map(|x| weight(&self.weights, x)).collect();
                let sizes = shares(area.y, area.h, &ws);
                drag_pair(&mut ws, &sizes, *i, pos);
                for (id, w) in members.iter().zip(ws) {
                    self.weights.insert(*id, w);
                }
            }
        }
    }
}

fn overlap(a: f32, alen: f32, b: f32, blen: f32) -> f32 {
    (a + alen).min(b + blen) - a.max(b)
}

/// The window next to `id` in direction `dir`: the nearest one, then the
/// one sharing the longest edge.
pub fn neighbor(rects: &[(u32, Rect)], id: u32, dir: Dir) -> Option<u32> {
    let (_, r) = *rects.iter().find(|(i, _)| *i == id)?;
    rects
        .iter()
        .filter(|(i, _)| *i != id)
        .filter_map(|&(i, o)| {
            let (gap, shared) = match dir {
                Dir::Left => (r.x - (o.x + o.w), overlap(r.y, r.h, o.y, o.h)),
                Dir::Right => (o.x - (r.x + r.w), overlap(r.y, r.h, o.y, o.h)),
                Dir::Up => (r.y - (o.y + o.h), overlap(r.x, r.w, o.x, o.w)),
                Dir::Down => (o.y - (r.y + r.h), overlap(r.x, r.w, o.x, o.w)),
            };
            (gap >= -1.0 && shared > 0.0).then_some((i, gap, shared))
        })
        .min_by(|a, b| a.1.total_cmp(&b.1).then(b.2.total_cmp(&a.2)))
        .map(|(i, _, _)| i)
}

#[cfg(test)]
mod tests {
    use super::*;

    const AREA: Rect = Rect { x: 0.0, y: 0.0, w: 800.0, h: 600.0 };

    fn r(x: f32, y: f32, w: f32, h: f32) -> Rect {
        Rect { x, y, w, h }
    }

    #[test]
    fn splits() {
        let mut l = Layout::new(Kind::Splits);
        l.insert(1, None, true);
        l.insert(2, Some(1), true);
        l.insert(3, Some(2), false);
        assert_eq!(l.ids(), [1, 2, 3]);
        assert_eq!(l.rects(AREA, 1), [(1, r(0.0, 0.0, 400.0, 600.0)), (2, r(400.0, 0.0, 400.0, 300.0)), (3, r(400.0, 300.0, 400.0, 300.0))]);
        assert_eq!(neighbor(&l.rects(AREA, 1), 3, Dir::Left), Some(1));
        assert_eq!(neighbor(&l.rects(AREA, 1), 3, Dir::Up), Some(2));
        assert_eq!(neighbor(&l.rects(AREA, 1), 1, Dir::Right), Some(2));
        assert_eq!(neighbor(&l.rects(AREA, 1), 1, Dir::Left), None);
        // Window 3 gets taller by moving the divider it shares with 2.
        assert!(l.resize(3, Resize::Taller, 60.0, AREA));
        assert_eq!(l.rects(AREA, 1)[2].1, r(400.0, 240.0, 400.0, 360.0));
        // Window 1 gets wider by moving the root divider.
        assert!(l.resize(1, Resize::Wider, 80.0, AREA));
        assert_eq!(l.rects(AREA, 1)[0].1, r(0.0, 0.0, 480.0, 600.0));
        l.swap(1, 3);
        assert_eq!(l.ids(), [3, 2, 1]);
        l.remove(2);
        assert_eq!(l.ids(), [3, 1]);
        assert_eq!(l.rects(AREA, 1)[1].1, r(480.0, 0.0, 320.0, 600.0));
        assert!(l.resize(1, Resize::Reset, 0.0, AREA));
        assert_eq!(l.rects(AREA, 1)[1].1, r(400.0, 0.0, 400.0, 600.0));
    }

    #[test]
    fn vertical_and_stack() {
        let mut l = Layout::new(Kind::Vertical);
        for id in 1..=3 {
            l.insert(id, id.checked_sub(1), true);
        }
        let rects = l.rects(AREA, 2);
        assert_eq!(rects[1], (2, r(0.0, 200.0, 800.0, 200.0)));
        assert!(!l.resize(2, Resize::Wider, 10.0, AREA));
        assert!(l.resize(2, Resize::Taller, 100.0, AREA));
        let rects = l.rects(AREA, 2);
        assert_eq!(rects[1].1.h, 300.0);
        assert_eq!(rects[0].1.h + rects[2].1.h, 300.0);
        l.kind = Kind::Stack;
        assert_eq!(l.rects(AREA, 2), [(2, AREA)]);
    }

    #[test]
    fn grid() {
        assert_eq!(grid_size(1), (1, 1, 1, 0));
        assert_eq!(grid_size(3), (2, 1, 2, 1));
        assert_eq!(grid_size(4), (2, 2, 2, 1));
        assert_eq!(grid_size(7), (3, 2, 3, 2));
        let mut l = Layout::new(Kind::Grid);
        for id in 1..=3 {
            l.insert(id, None, true);
        }
        let rects = l.rects(AREA, 1);
        assert_eq!(rects, [(1, r(0.0, 0.0, 400.0, 600.0)), (2, r(400.0, 0.0, 400.0, 300.0)), (3, r(400.0, 300.0, 400.0, 300.0))]);
        assert!(l.resize(1, Resize::Wider, 80.0, AREA));
        assert_eq!(l.rects(AREA, 1)[0].1.w, 480.0);
    }

    #[test]
    fn dragging_dividers() {
        let mut l = Layout::new(Kind::Splits);
        l.insert(1, None, true);
        l.insert(2, Some(1), true);
        l.insert(3, Some(2), false);
        let d = l.dividers(AREA);
        assert_eq!(d.len(), 2);
        assert_eq!((d[0].vertical, d[0].pos), (true, 400.0));
        assert_eq!((d[1].vertical, d[1].pos, d[1].from), (false, 300.0, 400.0));
        l.drag(&d[0].handle, 500.0, AREA);
        l.drag(&d[1].handle, 150.0, AREA);
        assert_eq!(l.rects(AREA, 1)[1].1, r(500.0, 0.0, 300.0, 150.0));
        l.replace(2, 9);
        assert_eq!(l.ids(), [1, 9, 3]);

        let mut v = Layout::new(Kind::Vertical);
        for id in 1..=3 {
            v.insert(id, None, true);
        }
        let d = v.dividers(AREA);
        assert_eq!(d.iter().map(|d| d.pos).collect::<Vec<_>>(), [200.0, 400.0]);
        v.drag(&d[1].handle, 500.0, AREA);
        let rects = v.rects(AREA, 1);
        assert_eq!((rects[1].1.h, rects[2].1.h), (300.0, 100.0));
        assert_eq!(rects[0].1.h, 200.0);
    }
}
