//! Tabs of windows (panes): starting and closing them, focus, layouts and
//! the tab bar.

use std::path::PathBuf;
use std::time::Instant;

use smithay_client_toolkit::reexports::calloop::{generic::Generic, Interest, Mode, PostAction, RegistrationToken};

use super::{winsize, App, Trail};
use crate::config::{self, Edge, PowerlineStyle};
use crate::keys::{Action, Launch, LaunchKind, Location, Resize};
use crate::layout::{self, Kind, Layout, Rect};
use crate::pty::{spawn_detached, Pty};
use crate::render::Shape;
use crate::term::{self, Rgb, Term};

pub struct Pane {
    pub id: u32,
    pub term: Term,
    pub parser: vte::Parser,
    pub pty: Pty,
    source: Option<RegistrationToken>,
    pub title: String,
    /// Its share of the tab, in device pixels.
    pub region: Rect,
    /// Inside the border: padding and text.
    pub inner: Rect,
    pub trail: Option<Trail>,
    /// Rang the bell while not focused.
    pub bell: bool,
    pub sync_since: Option<Instant>,
    /// Shown over this window until it exits.
    pub overlay_for: Option<u32>,
}

pub struct Tab {
    id: u32,
    pub panes: Vec<Pane>,
    pub layout: Layout,
    pub active: u32,
    /// Windows by when they were last focused, the latest last.
    history: Vec<u32>,
    /// New output since the tab was last shown.
    activity: bool,
    /// Set with set-tab-title; otherwise the active window's title.
    pub title: Option<String>,
}

impl Tab {
    pub fn id(&self) -> u32 {
        self.id
    }

    pub fn pane(&self, id: u32) -> Option<&Pane> {
        self.panes.iter().find(|p| p.id == id)
    }

    pub fn pane_mut(&mut self, id: u32) -> Option<&mut Pane> {
        self.panes.iter_mut().find(|p| p.id == id)
    }

    pub fn title(&self) -> &str {
        match &self.title {
            Some(t) => t,
            None => self.pane(self.active).map_or("", |p| p.title.as_str()),
        }
    }

    fn has_bell(&self) -> bool {
        self.panes.iter().any(|p| p.bell)
    }
}

/// A tab's place in the tab bar, for clicks.
pub struct TabHit {
    x0: f32,
    x1: f32,
    tab: u32,
}

fn rgb(c: Option<config::Hex>, default: Rgb) -> Rgb {
    c.map_or(default, |h| h.0)
}

/// WCAG contrast ratio, as kitty uses to pick the soft separator's color.
fn contrast(a: Rgb, b: Rgb) -> f32 {
    let lum = |c: Rgb| {
        let ch = |v: u8| {
            let v = v as f32 / 255.0;
            if v <= 0.03928 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
        };
        0.2126 * ch(c.0) + 0.7152 * ch(c.1) + 0.0722 * ch(c.2)
    };
    let (la, lb) = (lum(a), lum(b));
    (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
}

/// Where window `id` is: its own region, or for a window under an overlay,
/// the overlay's (overlays: (under, over) pairs). None if it is hidden.
fn region_of(rects: &[(u32, Rect)], overlays: &[(u32, u32)], id: u32) -> Option<Rect> {
    let mut id = id;
    for _ in 0..=overlays.len() {
        if let Some((_, r)) = rects.iter().find(|(i, _)| *i == id) {
            return Some(*r);
        }
        id = overlays.iter().find(|(under, _)| *under == id)?.1;
    }
    None
}

impl App {
    pub(super) fn tab(&self) -> &Tab {
        &self.tabs[self.active_tab]
    }

    pub(super) fn pane(&self) -> &Pane {
        let tab = self.tab();
        tab.pane(tab.active).unwrap_or(&tab.panes[0])
    }

    pub(super) fn pane_mut(&mut self) -> &mut Pane {
        let tab = &mut self.tabs[self.active_tab];
        let i = tab.panes.iter().position(|p| p.id == tab.active).unwrap_or(0);
        &mut tab.panes[i]
    }

    pub(super) fn pane_by_id(&self, id: u32) -> Option<&Pane> {
        self.tabs.iter().find_map(|t| t.pane(id))
    }

    pub(super) fn pane_by_id_mut(&mut self, id: u32) -> Option<&mut Pane> {
        self.tabs.iter_mut().find_map(|t| t.pane_mut(id))
    }

    fn find_pane(&self, id: u32) -> Option<(usize, usize)> {
        self.tabs.iter().enumerate().find_map(|(t, tab)| tab.panes.iter().position(|p| p.id == id).map(|p| (t, p)))
    }

    pub(super) fn tab_bar_visible(&self) -> bool {
        self.tabs.len() >= self.config.tab_bar.min_tabs.max(1)
    }

    fn tab_bar_rect(&self) -> Option<Rect> {
        if !self.tab_bar_visible() {
            return None;
        }
        let h = self.fonts.metrics.cell_h as f32;
        let (w, total) = (self.renderer.width as f32, self.renderer.height as f32);
        let y = if self.config.tab_bar.edge == Edge::Top { 0.0 } else { total - h };
        Some(Rect { x: 0.0, y, w, h })
    }

    /// The part of the window the tabs' windows share, in device pixels.
    pub(super) fn content(&self) -> Rect {
        let (w, h) = (self.renderer.width as f32, self.renderer.height as f32);
        match self.tab_bar_rect() {
            Some(bar) if self.config.tab_bar.edge == Edge::Top => Rect { x: 0.0, y: bar.h, w, h: h - bar.h },
            Some(bar) => Rect { x: 0.0, y: 0.0, w, h: h - bar.h },
            None => Rect { x: 0.0, y: 0.0, w, h },
        }
    }

    pub(super) fn pad_px(&self) -> f32 {
        (self.config.window.padding as f64 * self.scale).round() as f32
    }

    fn border_px(&self) -> f32 {
        let b = self.config.window.border_width as f64 * self.scale;
        if b <= 0.0 { 0.0 } else { b.round().max(1.0) as f32 }
    }

    /// Whether the active tab draws borders: only between several windows.
    fn borders(&self, tab: &Tab) -> bool {
        tab.panes.len() > 1 && tab.layout.kind != Kind::Stack && self.border_px() > 0.0
    }

    /// Ids and regions of the active tab's visible windows.
    pub(super) fn visible(&self) -> Vec<(u32, Rect)> {
        let tab = self.tab();
        tab.layout.rects(self.content(), tab.active)
    }

    /// Places every window of every tab and sizes its terminal.
    pub(super) fn layout_panes(&mut self) {
        let m = self.fonts.metrics;
        let content = self.content();
        let pad = self.pad_px();
        let margin = (self.config.window.margin as f64 * self.scale).round() as f32;
        let border = self.border_px();
        for t in 0..self.tabs.len() {
            let tab = &self.tabs[t];
            let rects = tab.layout.rects(content, tab.active);
            let b = if self.borders(tab) { border } else { 0.0 };
            let overlays: Vec<(u32, u32)> = tab.panes.iter().filter_map(|p| Some((p.overlay_for?, p.id))).collect();
            for pane in &mut self.tabs[t].panes {
                let region = region_of(&rects, &overlays, pane.id).unwrap_or(content);
                pane.region = region;
                pane.inner = region.inset(margin + b);
                let cols = (((pane.inner.w - 2.0 * pad) / m.cell_w as f32).floor() as usize).max(1);
                let rows = (((pane.inner.h - 2.0 * pad) / m.cell_h as f32).floor() as usize).max(1);
                if (cols, rows) != (pane.term.cols, pane.term.rows) || pane.term.cell_px != (m.cell_w, m.cell_h) {
                    pane.term.cell_px = (m.cell_w, m.cell_h);
                    pane.term.resize(cols, rows);
                    pane.pty.resize(winsize(cols, rows, m.cell_w, m.cell_h));
                }
                pane.term.dirty = true;
            }
        }
        self.dirty = true;
    }

    pub(super) fn new_term(&self, cols: usize, rows: usize) -> Term {
        let mut term = Term::new(cols, rows, self.config.scrollback_lines, self.config.colors.palette());
        term.default_shape = match self.config.cursor.shape {
            config::CursorShape::Block => term::CursorShape::Block,
            config::CursorShape::Beam => term::CursorShape::Beam,
            config::CursorShape::Underline => term::CursorShape::Underline,
        };
        term.cursor_shape = term.default_shape;
        term.cell_px = (self.fonts.metrics.cell_w, self.fonts.metrics.cell_h);
        term
    }

    /// Starts `command` in a new window (not yet in a tab).
    pub(super) fn spawn_pane(&mut self, term: Term, command: &[String], dir: Option<&std::path::Path>) -> Result<Pane, String> {
        let m = self.fonts.metrics;
        let id = self.next_id;
        self.next_id += 1;
        let mut env = vec![("TERMINAL_WINDOW_ID", id.to_string())];
        if let Some(s) = &self.socket {
            env.push(("TERMINAL_LISTEN_ON", s.0.to_string_lossy().into_owned()));
        }
        let pty = Pty::spawn(command, dir, winsize(term.cols, term.rows, m.cell_w, m.cell_h), &env)
            .map_err(|e| format!("cannot run {}: {e}", command[0]))?;
        let fd = pty.try_clone_fd().map_err(|e| e.to_string())?;
        let source = self
            .lh
            .insert_source(Generic::new(fd, Interest::READ, Mode::Level), move |_, _, app: &mut App| Ok(app.read_pty(id)))
            .map_err(|e| e.to_string())?;
        let title = std::path::Path::new(&command[0]).file_name().map_or("terminal".into(), |n| n.to_string_lossy().into_owned());
        Ok(Pane {
            id,
            term,
            parser: vte::Parser::new(),
            pty,
            source: Some(source),
            title,
            region: Rect::default(),
            inner: Rect::default(),
            trail: None,
            bell: false,
            sync_since: None,
            overlay_for: None,
        })
    }

    pub(super) fn new_tab(&mut self, pane: Pane) -> Tab {
        let kind = self.config.enabled_layouts.first().copied().unwrap_or(Kind::Splits);
        let mut layout = Layout::new(kind);
        layout.insert(pane.id, None, true);
        let id = self.next_id;
        self.next_id += 1;
        Tab { id, active: pane.id, history: vec![pane.id], panes: vec![pane], layout, activity: false, title: None }
    }

    /// Reads what window `id`'s program wrote.
    pub(super) fn read_pty(&mut self, id: u32) -> PostAction {
        let Some((t, p)) = self.find_pane(id) else { return PostAction::Remove };
        let mut buf = [0u8; 65536];
        let mut total = 0;
        let pane = &mut self.tabs[t].panes[p];
        while total < 4 << 20 {
            match pane.pty.read(&mut buf) {
                Ok(0) => {
                    self.close_pane(id, false);
                    return PostAction::Remove;
                }
                Ok(n) => {
                    total += n;
                    pane.term.feed(&mut pane.parser, &buf[..n]);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => {
                    self.close_pane(id, false);
                    return PostAction::Remove;
                }
            }
        }
        if total > 0 && t != self.active_tab && !self.tabs[t].activity {
            self.tabs[t].activity = true;
            self.dirty = true;
        }
        PostAction::Continue
    }

    fn send_focus(pane: &mut Pane, focused: bool) {
        if pane.term.modes.focus_events {
            pane.pty.write(if focused { b"\x1b[I" } else { b"\x1b[O" });
        }
    }

    fn update_title(&mut self) {
        if !self.title_locked {
            let title = self.pane().title.clone();
            self.window.set_title(title);
        }
    }

    /// Focuses window `id` of the active tab.
    pub(super) fn set_active_pane(&mut self, id: u32) {
        let focused = self.focused;
        let tab = &mut self.tabs[self.active_tab];
        if tab.active == id || tab.pane(id).is_none() {
            return;
        }
        let old = tab.active;
        tab.active = id;
        tab.history.retain(|&h| h != id);
        tab.history.push(id);
        if focused
            && let Some(p) = tab.pane_mut(old) {
                Self::send_focus(p, false);
            }
        if let Some(p) = tab.pane_mut(id) {
            if focused {
                Self::send_focus(p, true);
                p.bell = false;
            }
            p.trail = None;
        }
        self.focus_changed();
    }

    fn set_active_tab(&mut self, index: usize) {
        if index == self.active_tab || index >= self.tabs.len() {
            return;
        }
        if self.focused {
            Self::send_focus(self.pane_mut(), false);
        }
        self.enter_tab(index);
    }

    /// Makes tab `index` the active one (the previous one is gone or told
    /// it lost focus).
    fn enter_tab(&mut self, index: usize) {
        let focused = self.focused;
        self.active_tab = index;
        let tab = &mut self.tabs[index];
        tab.activity = false;
        let id = tab.id;
        self.tab_history.retain(|&h| h != id);
        self.tab_history.push(id);
        if focused {
            let p = self.pane_mut();
            Self::send_focus(p, true);
            p.bell = false;
        }
        self.pane_mut().trail = None;
        self.focus_changed();
    }

    fn focus_changed(&mut self) {
        self.hover = None;
        self.selecting = false;
        self.held_button = None;
        self.update_title();
        self.reset_blink();
        self.layout_panes();
    }

    /// Closes window `id`; `remove_source` unless its pty source is
    /// removing itself.
    pub(super) fn close_pane(&mut self, id: u32, remove_source: bool) {
        let Some((t, p)) = self.find_pane(id) else { return };
        // The last window: the terminal quits with it in place.
        if self.tabs.len() == 1 && self.tabs[0].panes.len() == 1 {
            self.exit = true;
            return;
        }
        self.dnd_forget(id);
        let tab = &mut self.tabs[t];
        let pane = tab.panes.remove(p);
        if remove_source && let Some(token) = pane.source {
            self.lh.remove(token);
        }
        // An overlay gives its place back to the window under it.
        let under = pane.overlay_for.filter(|&u| tab.pane(u).is_some());
        drop(pane);
        match under {
            Some(u) => tab.layout.replace(id, u),
            None => tab.layout.remove(id),
        }
        tab.history.retain(|&h| h != id);
        if tab.panes.is_empty() {
            self.close_tab(t);
            return;
        }
        if tab.active == id {
            let next = under.or(tab.history.last().copied()).unwrap_or(tab.panes[0].id);
            tab.history.retain(|&h| h != next);
            tab.history.push(next);
            tab.active = next;
            if t == self.active_tab {
                if self.focused {
                    Self::send_focus(self.pane_mut(), true);
                }
                self.focus_changed();
                return;
            }
        }
        self.layout_panes();
    }

    pub(super) fn close_tab(&mut self, index: usize) {
        if self.tabs.len() == 1 {
            self.exit = true;
            return;
        }
        let was_active = index == self.active_tab;
        let active_id = self.tabs[self.active_tab].id;
        let tab = self.tabs.remove(index);
        for pane in tab.panes {
            self.dnd_forget(pane.id);
            if let Some(token) = pane.source {
                self.lh.remove(token);
            }
        }
        self.tab_history.retain(|&h| h != tab.id);
        let position = |id: u32| self.tabs.iter().position(|t| t.id == id);
        if was_active {
            let next = self.tab_history.last().and_then(|&id| position(id)).unwrap_or(index.min(self.tabs.len() - 1));
            self.enter_tab(next);
        } else {
            self.active_tab = position(active_id).unwrap_or(0);
            self.layout_panes();
        }
    }

    /// The directory, or the ssh command, of the active window's program.
    fn current_target(&self) -> (Option<PathBuf>, Option<Vec<String>>) {
        match self.pane().pty.foreground() {
            Some((_, cmdline)) if cmdline.first().is_some_and(|c| std::path::Path::new(c).file_name().is_some_and(|n| n == "ssh")) => {
                (None, Some(cmdline))
            }
            Some((cwd, _)) => (Some(cwd), None),
            None => (self.start_dir.clone(), None),
        }
    }

    pub(super) fn launch(&mut self, l: Launch) {
        let (dir, cmd) = if l.cwd { self.current_target() } else { (self.start_dir.clone(), None) };
        if l.kind == LaunchKind::OsWindow {
            let mut argv = self.window_argv();
            let cmd = if l.command.is_empty() { cmd } else { Some(l.command.clone()) };
            if let (Some(_), Some(dir)) = (&cmd, &dir) {
                argv.extend(["-d".to_string(), dir.to_string_lossy().into_owned()]);
            }
            match (cmd, dir) {
                (Some(cmd), _) => {
                    argv.push("-e".into());
                    argv.extend(cmd);
                }
                (None, Some(dir)) => argv.extend(["-d".to_string(), dir.to_string_lossy().into_owned()]),
                (None, None) => {}
            }
            spawn_detached(&argv, None);
            return;
        }
        let command = if l.command.is_empty() { cmd.unwrap_or_else(|| self.shell.clone()) } else { l.command.clone() };
        if l.kind == LaunchKind::Overlay {
            let base = self.tab().active;
            self.open_overlay(base, &command, dir.as_deref());
            return;
        }
        let (cols, rows) = (self.pane().term.cols, self.pane().term.rows);
        let term = self.new_term(cols, rows);
        let pane = match self.spawn_pane(term, &command, dir.as_deref()) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("terminal: {e}");
                return;
            }
        };
        let id = pane.id;
        if l.kind == LaunchKind::Tab {
            let tab = self.new_tab(pane);
            self.tabs.insert(self.active_tab + 1, tab);
            self.set_active_tab(self.active_tab + 1);
            return;
        }
        let tab = &mut self.tabs[self.active_tab];
        let cur = tab.active;
        let region = tab.pane(cur).map_or_else(Rect::default, |p| p.region);
        let side = match l.location {
            Location::Vsplit | Location::After => true,
            Location::Hsplit => false,
            Location::Split => region.w >= region.h,
        };
        tab.panes.push(pane);
        tab.layout.insert(id, Some(cur), side);
        self.set_active_pane(id);
    }

    /// Runs `command` over window `base` (or over the overlay already on
    /// it) until it exits.
    pub(super) fn open_overlay(&mut self, base: u32, command: &[String], dir: Option<&std::path::Path>) {
        let Some((t, _)) = self.find_pane(base) else { return };
        let mut top = base;
        while let Some(p) = self.tabs[t].panes.iter().find(|p| p.overlay_for == Some(top)) {
            top = p.id;
        }
        let Some(under) = self.pane_by_id(top) else { return };
        let term = self.new_term(under.term.cols, under.term.rows);
        let mut pane = match self.spawn_pane(term, command, dir) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("terminal: {e}");
                return;
            }
        };
        pane.overlay_for = Some(top);
        let id = pane.id;
        let tab = &mut self.tabs[t];
        tab.panes.push(pane);
        tab.layout.replace(top, id);
        if tab.active != top {
            self.layout_panes();
        } else if t == self.active_tab {
            self.set_active_pane(id);
        } else {
            tab.active = id;
            tab.history.push(id);
            self.layout_panes();
        }
    }

    /// Runs a window, tab or layout action; false if `action` is not one.
    pub(super) fn tab_action(&mut self, action: Action) -> bool {
        let tab = &self.tabs[self.active_tab];
        let ids = tab.layout.ids();
        let cur = tab.active;
        let at = ids.iter().position(|&i| i == cur).unwrap_or(0);
        let n = ids.len();
        let ntabs = self.tabs.len();
        match action {
            Action::Launch(l) => self.launch(l),
            Action::CloseWindow => self.close_pane(cur, true),
            Action::NextWindow => self.set_active_pane(ids[(at + 1) % n]),
            Action::PreviousWindow => self.set_active_pane(ids[(at + n - 1) % n]),
            Action::NthWindow(k) => {
                if let Some(&id) = ids.get(k as usize - 1) {
                    self.set_active_pane(id);
                }
            }
            Action::NeighboringWindow(dir) => {
                if let Some(id) = layout::neighbor(&self.visible(), cur, dir) {
                    self.set_active_pane(id);
                }
            }
            Action::MoveWindow(dir) => {
                if let Some(id) = layout::neighbor(&self.visible(), cur, dir) {
                    self.swap_panes(cur, id);
                }
            }
            Action::MoveWindowForward => self.swap_panes(cur, ids[(at + 1) % n]),
            Action::MoveWindowBackward => self.swap_panes(cur, ids[(at + n - 1) % n]),
            Action::MoveWindowToTop => self.swap_panes(cur, ids[0]),
            Action::ResizeWindow(how, cells) => {
                let m = self.fonts.metrics;
                let cell = if matches!(how, Resize::Taller | Resize::Shorter) { m.cell_h } else { m.cell_w };
                let content = self.content();
                if self.tabs[self.active_tab].layout.resize(cur, how, cells as f32 * cell as f32, content) {
                    self.layout_panes();
                }
            }
            Action::NextLayout => {
                let kinds = &self.config.enabled_layouts;
                let layout = &mut self.tabs[self.active_tab].layout;
                let next = kinds.iter().position(|&k| k == layout.kind).map_or(0, |i| (i + 1) % kinds.len().max(1));
                if let Some(&k) = kinds.get(next) {
                    layout.kind = k;
                    self.layout_panes();
                }
            }
            Action::CloseTab => self.close_tab(self.active_tab),
            Action::NextTab => self.set_active_tab((self.active_tab + 1) % ntabs),
            Action::PreviousTab => self.set_active_tab((self.active_tab + ntabs - 1) % ntabs),
            Action::MoveTabForward => self.move_tab(1),
            Action::MoveTabBackward => self.move_tab(ntabs - 1),
            Action::GotoTab(k) => self.set_active_tab(k as usize - 1),
            Action::SetTabTitle => {
                self.modal = Some(super::Modal::TabTitle(self.tab().title().to_string()));
                self.dirty = true;
            }
            Action::StartResizingWindow => {
                self.modal = Some(super::Modal::Resize);
                self.dirty = true;
            }
            _ => return false,
        }
        true
    }

    fn swap_panes(&mut self, a: u32, b: u32) {
        if a != b {
            self.tabs[self.active_tab].layout.swap(a, b);
            self.layout_panes();
        }
    }

    fn move_tab(&mut self, by: usize) {
        let to = (self.active_tab + by) % self.tabs.len();
        self.tabs.swap(self.active_tab, to);
        self.active_tab = to;
        self.dirty = true;
    }

    /// The window of the active tab under a point (device pixels).
    pub(super) fn pane_at(&self, x: f32, y: f32) -> Option<u32> {
        self.visible().into_iter().find(|(_, r)| r.contains(x, y)).map(|(id, _)| id)
    }

    /// Handles a click on the tab bar; false if (x, y) is not on it.
    pub(super) fn tab_bar_click(&mut self, x: f32, y: f32, button: u32, pressed: bool) -> bool {
        let Some(bar) = self.tab_bar_rect() else { return false };
        if !bar.contains(x, y) {
            return false;
        }
        if pressed {
            let hit = self.tab_hits.iter().find(|h| x >= h.x0 && x < h.x1).map(|h| h.tab);
            if let Some(index) = hit.and_then(|id| self.tabs.iter().position(|t| t.id == id)) {
                match button {
                    smithay_client_toolkit::seat::pointer::BTN_LEFT => self.set_active_tab(index),
                    smithay_client_toolkit::seat::pointer::BTN_MIDDLE => self.close_tab(index),
                    _ => {}
                }
            }
        }
        true
    }

    pub(super) fn on_tab_bar(&self, x: f32, y: f32) -> bool {
        self.tab_bar_rect().is_some_and(|b| b.contains(x, y))
    }

    /// Borders and the tab bar.
    pub(super) fn decorations(&mut self) -> Vec<Shape> {
        let mut shapes = Vec::new();
        let c = &self.config.colors;
        let tab = self.tab();
        if self.borders(tab) {
            let b = self.border_px();
            let margin = (self.config.window.margin as f64 * self.scale).round() as f32;
            let active = rgb(c.active_border, Rgb(0x00, 0xff, 0x00));
            let inactive = rgb(c.inactive_border, Rgb(0xcc, 0xcc, 0xcc));
            let bell = rgb(c.bell_border, Rgb(0xff, 0x5a, 0x00));
            for (id, region) in tab.layout.rects(self.content(), tab.active) {
                let Some(pane) = tab.pane(id) else { continue };
                let color = if id == tab.active { active } else if pane.bell { bell } else { inactive };
                let r = region.inset(margin);
                for side in [
                    Rect { h: b, ..r },
                    Rect { y: r.y + r.h - b, h: b, ..r },
                    Rect { w: b, ..r },
                    Rect { x: r.x + r.w - b, w: b, ..r },
                ] {
                    shapes.push(Shape::Rect(side, color));
                }
            }
        }
        if let Some(bar) = self.tab_bar_rect() {
            self.tab_bar(bar, &mut shapes);
        }
        self.modal_bar(&mut shapes);
        shapes
    }

    /// The tab title prompt or the resizing help, across the top of the
    /// active window.
    fn modal_bar(&self, shapes: &mut Vec<Shape>) {
        let Some(modal) = &self.modal else { return };
        let c = &self.config.colors;
        let fg = rgb(c.active_tab_foreground, Rgb(0, 0, 0));
        let bg = rgb(c.active_tab_background, Rgb(0xee, 0xee, 0xee));
        let m = self.fonts.metrics;
        let r = self.pane().inner;
        let text = match modal {
            super::Modal::TabTitle(s) => format!(" Tab title: {s}"),
            super::Modal::Resize => " Resize: w wider, n narrower, t taller, s shorter, r reset (ctrl: twice as far), Esc done".into(),
        };
        shapes.push(Shape::Rect(Rect { h: m.cell_h as f32, ..r }, bg));
        let cols = unicode_width::UnicodeWidthStr::width(text.as_str());
        shapes.push(Shape::Text { x: r.x, y: r.y, text, color: fg });
        if matches!(modal, super::Modal::TabTitle(_)) {
            let x = r.x + cols as f32 * m.cell_w as f32;
            shapes.push(Shape::Rect(Rect { x, y: r.y, w: (self.scale as f32 * 1.5).round().max(1.0), h: m.cell_h as f32 }, fg));
        }
    }

    /// The divider between windows of the active tab under (x, y) device
    /// pixels.
    pub(super) fn divider_at(&self, x: f32, y: f32) -> Option<layout::Divider> {
        let tab = self.tab();
        if tab.layout.ids().len() < 2 {
            return None;
        }
        let margin = (self.config.window.margin as f64 * self.scale).round() as f32;
        let reach = margin + self.border_px() + (3.0 * self.scale as f32).max(3.0);
        tab.layout
            .dividers(self.content())
            .into_iter()
            .filter(|d| {
                let (across, along) = if d.vertical { (x, y) } else { (y, x) };
                (across - d.pos).abs() <= reach && along >= d.from && along < d.to
            })
            .min_by(|a, b| {
                let dist = |d: &layout::Divider| (if d.vertical { x } else { y } - d.pos).abs();
                dist(a).total_cmp(&dist(b))
            })
    }

    pub(super) fn drag_divider(&mut self, handle: &layout::Handle, pos: f32) {
        let content = self.content();
        self.tabs[self.active_tab].layout.drag(handle, pos, content);
        self.layout_panes();
    }

    /// kitty's powerline tab bar.
    fn tab_bar(&mut self, bar: Rect, shapes: &mut Vec<Shape>) {
        let c = &self.config.colors;
        let palette = self.pane().term.palette.clone();
        let bar_bg = rgb(c.tab_bar_background, palette.bg);
        let active_fg = rgb(c.active_tab_foreground, Rgb(0, 0, 0));
        let active_bg = rgb(c.active_tab_background, Rgb(0xee, 0xee, 0xee));
        let inactive_fg = rgb(c.inactive_tab_foreground, Rgb(0x44, 0x44, 0x44));
        let inactive_bg = rgb(c.inactive_tab_background, Rgb(0x99, 0x99, 0x99));
        let red = palette.colors[1];
        let cfg = &self.config.tab_bar;
        let m = self.fonts.metrics;
        let cw = m.cell_w as f32;
        let ncols = (bar.w / cw).floor() as usize;
        shapes.push(Shape::Rect(bar, bar_bg));
        let max_len = (ncols / self.tabs.len().max(1)).max(1);
        let width = |s: &str| unicode_width::UnicodeWidthStr::width(s);
        let mut x = 0usize;
        let mut hits = Vec::new();
        let colors = |i: usize| if i == self.active_tab { (active_fg, active_bg) } else { (inactive_fg, inactive_bg) };
        let cell = |x: usize| bar.x + x as f32 * cw;
        for (i, tab) in self.tabs.iter().enumerate() {
            if x >= ncols {
                break;
            }
            let (fg, bg) = colors(i);
            let next_bg = if i + 1 < self.tabs.len() { colors(i + 1).1 } else { bar_bg };
            let soft = i + 1 < self.tabs.len() && next_bg == bg;
            let start = x;
            let lead = if x == 0 { 1 } else { 2 };
            let mut runs: Vec<(String, Rgb)> = Vec::new();
            if x == 0 {
                runs.push((" ".into(), fg));
            }
            let mut marks = String::new();
            if i != self.active_tab {
                if tab.has_bell() {
                    marks.push_str(&cfg.bell_symbol);
                }
                if tab.activity {
                    marks.push_str(&cfg.activity_symbol);
                }
            }
            let title = tab.title();
            // Room for the title within this tab's share, an ellipsis
            // replacing what doesn't fit.
            let room = max_len.saturating_sub(lead).max(1);
            let mut used = 0;
            for (text, color) in [(marks.as_str(), red), (title, fg)] {
                let mut s = String::new();
                for ch in text.chars() {
                    let w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
                    if used + w > room {
                        break;
                    }
                    used += w;
                    s.push(ch);
                }
                runs.push((s, color));
            }
            if width(&marks) + width(title) > room {
                while used + 1 > room {
                    let Some((s, _)) = runs.iter_mut().rev().find(|(s, _)| !s.is_empty()) else { break };
                    let ch = s.pop().unwrap_or(' ');
                    used -= unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
                }
                runs.push(("…".into(), fg));
            }
            runs.push((" ".into(), fg));
            let text_cols: usize = runs.iter().map(|(s, _)| width(s)).sum();
            let end = (x + text_cols + 1).min(ncols);
            shapes.push(Shape::Rect(Rect { x: cell(x), y: bar.y, w: (end - x) as f32 * cw, h: bar.h }, bg));
            let mut pen = x;
            for (s, color) in runs {
                if !s.is_empty() {
                    shapes.push(Shape::Text { x: cell(pen), y: bar.y, text: s.clone(), color });
                }
                pen += width(&s);
            }
            if soft {
                // kitty's choice of color for the thin separator.
                let dim = bg == fg || (bg != bar_bg && contrast(inactive_bg, bar_bg) < contrast(inactive_bg, inactive_fg));
                let sep = if dim { bar_bg } else { fg };
                shapes.push(Shape::Text { x: cell(pen), y: bar.y, text: "╱".into(), color: sep });
            } else if pen < ncols {
                let (x0, y0, w, h) = (cell(pen), bar.y, cw, bar.h);
                shapes.push(Shape::Rect(Rect { x: x0, y: y0, w, h }, next_bg));
                let quad = match cfg.powerline_style {
                    PowerlineStyle::Slanted => [[x0, y0], [x0 + w, y0], [x0, y0 + h], [x0, y0 + h]],
                    PowerlineStyle::Angled => [[x0, y0], [x0 + w, y0 + h / 2.0], [x0, y0 + h], [x0, y0 + h]],
                };
                shapes.push(Shape::Quad(quad, bg));
            }
            x = end;
            hits.push(TabHit { x0: cell(start), x1: cell(x), tab: tab.id });
        }
        self.tab_hits = hits;
    }

    /// The pointer moved over (x, y) device pixels: with
    /// focus-follows-mouse, focus the window there.
    pub(super) fn follow_mouse(&mut self, x: f32, y: f32) {
        if self.config.mouse.focus_follows_mouse && self.held_button.is_none() && !self.selecting
            && let Some(id) = self.pane_at(x, y) {
                self.set_active_pane(id);
            }
    }

}
