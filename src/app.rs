//! The window: Wayland events in, frames out, bytes to and from the pty.

mod dnd;
mod tabs;

use std::io::{BufRead, BufReader, Write};
use std::time::{Duration, Instant};

use smithay_client_toolkit::{
    activation::{ActivationHandler, ActivationState, RequestData},
    compositor::{CompositorHandler, CompositorState, FrameCallbackData},
    data_device_manager::{
        data_device::{DataDevice, DataDeviceHandler},
        data_offer::{DataOfferHandler, DragOffer},
        data_source::{CopyPasteSource, DataSourceHandler},
        DataDeviceManagerState, WritePipe,
    },
    dispatch2::Dispatch2,
    output::{OutputHandler, OutputState},
    reexports::{
        calloop::{
            channel,
            generic::Generic,
            timer::{TimeoutAction, Timer},
            EventLoop, Interest, LoopHandle, Mode, PostAction, RegistrationToken,
        },
        calloop_wayland_source::WaylandSource,
        client::{
            globals::registry_queue_init,
            protocol::{
                wl_data_device::WlDataDevice, wl_data_device_manager::DndAction, wl_data_source::WlDataSource,
                wl_keyboard, wl_output, wl_pointer, wl_seat, wl_surface,
            },
            Connection, Proxy, QueueHandle,
        },
        protocols::wp::{
            fractional_scale::v1::client::{
                wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
                wp_fractional_scale_v1::{self, WpFractionalScaleV1},
            },
            viewporter::client::{wp_viewport::WpViewport, wp_viewporter::WpViewporter},
        },
    },
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        keyboard::{KeyEvent, KeyboardHandler, Keymap, Keysym, Modifiers, RawModifiers},
        pointer::{
            CursorIcon, PointerEvent, PointerEventKind, PointerHandler, ThemeSpec, ThemedPointer, BTN_LEFT, BTN_MIDDLE,
            BTN_RIGHT,
        },
        Capability, SeatHandler, SeatState,
    },
    shell::{
        xdg::{
            window::{Window, WindowConfigure, WindowDecorations, WindowHandler},
            XdgShell,
        },
        WaylandSurface,
    },
    shm::{Shm, ShmHandler},
};

use xkbcommon::xkb;

use crate::config::{self, Config, ScrollbarMode};
use crate::font::Fonts;
use crate::keys::{self, Action, Bindings, KeyInput, KeyKind, Resize};
use crate::remote;
use crate::pty::spawn_detached;
use crate::render::{Renderer, Scrollbar, Style};
use crate::term::{self, LinkSpan, MouseMode, Point, SelectMode, Selection};

pub struct Options {
    pub app_id: String,
    pub title: Option<String>,
    pub directory: Option<std::path::PathBuf>,
    pub command: Vec<String>,
    pub config: Config,
    pub config_error: Option<String>,
    /// Arguments a new window is started with (`-c`, `-o`).
    pub passthrough: Vec<String>,
}

const TEXT_MIMES: [&str; 4] = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain", "TEXT"];
/// Longest a program may hold back drawing with synchronized output.
const SYNC_TIMEOUT: Duration = Duration::from_millis(150);
/// Time between the steps of a cursor fading in and out.
const FADE_STEP: Duration = Duration::from_millis(33);

pub enum Modal {
    /// Asking for a tab title; what has been typed.
    TabTitle(String),
    /// kitty's start_resizing_window: letters resize the active window.
    Resize,
}

/// An overlay to open over window `pane`.
pub struct Deferred {
    pane: u32,
    command: Vec<String>,
    dir: Option<std::path::PathBuf>,
}

/// The cursor trail animation: four corners chasing the cursor's cell.
struct Trail {
    corners: [[f32; 2]; 4],
    target: [f32; 4],
    moved: Instant,
    tick: Instant,
    active: bool,
}

fn corners(r: [f32; 4]) -> [[f32; 2]; 4] {
    [[r[0], r[1]], [r[0] + r[2], r[1]], [r[0] + r[2], r[1] + r[3]], [r[0], r[1] + r[3]]]
}

fn center(c: &[[f32; 2]; 4]) -> [f32; 2] {
    [(c[0][0] + c[1][0] + c[2][0] + c[3][0]) / 4.0, (c[0][1] + c[1][1] + c[2][1] + c[3][1]) / 4.0]
}

pub struct App {
    conn: Connection,
    qh: QueueHandle<App>,
    lh: LoopHandle<'static, App>,
    registry: RegistryState,
    seat_state: SeatState,
    output_state: OutputState,
    compositor: CompositorState,
    shm: Shm,
    window: Window,
    viewport: Option<WpViewport>,
    fractional: Option<WpFractionalScaleV1>,
    data_manager: Option<DataDeviceManagerState>,
    data_device: Option<DataDevice>,
    seat: Option<wl_seat::WlSeat>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    pointer: Option<ThemedPointer>,
    modifiers: Modifiers,
    /// The compositor's keymap and a US one, for the kitty keyboard
    /// protocol's unshifted and base layout keys.
    xkb_keymap: Option<xkb::Keymap>,
    xkb_us: Option<xkb::Keymap>,
    layout: u32,
    /// Keys whose press ran a binding; their release is not sent.
    consumed_keys: Vec<u32>,
    serial: u32,
    clipboard: Option<(CopyPasteSource, String)>,
    renderer: Renderer,
    fonts: Fonts,
    tabs: Vec<tabs::Tab>,
    active_tab: usize,
    /// Tab ids by when they were last shown, the latest last.
    tab_history: Vec<u32>,
    tab_hits: Vec<tabs::TabHit>,
    /// Ids for new windows and tabs.
    next_id: u32,
    /// Something besides a terminal (the tab bar, focus) needs a redraw.
    dirty: bool,
    /// What new windows run, and where.
    shell: Vec<String>,
    start_dir: Option<std::path::PathBuf>,
    config: Config,
    bindings: Bindings,
    font_size: f32,
    width: u32,
    height: u32,
    scale: f64,
    configured: bool,
    frame_pending: bool,
    focused: bool,
    title_locked: bool,
    pointer_pos: (f64, f64),
    pointer_cell: (usize, usize),
    /// Buttons pressed while reporting, one bit per button code.
    held_buttons: u8,
    selecting: bool,
    press_point: Option<Point>,
    last_click: Option<(Instant, Point, u8)>,
    scroll_acc: f64,
    blink_on: bool,
    last_input: Instant,
    blink_timer: Option<RegistrationToken>,
    sync_timer: bool,
    last_draw: Instant,
    fade_timer: bool,
    hover: Option<(String, LinkSpan)>,
    pointer_icon: CursorIcon,
    /// The left button went down on the tab bar.
    bar_press: bool,
    /// The divider being dragged.
    dragging: Option<crate::layout::Divider>,
    /// The window whose scrollbar is being dragged, and where on the
    /// handle it was grabbed.
    scrollbar_drag: Option<(u32, f32)>,
    /// The tab title prompt or resizing mode, taking the keyboard.
    modal: Option<Modal>,
    /// Overlays to open, from threads.
    deferred: channel::Sender<Deferred>,
    /// The remote control socket.
    socket: Option<remote::SocketFile>,
    dnd: dnd::Dnd,
    last_bell: Option<Instant>,
    app_id: String,
    passthrough: Vec<String>,
    exit: bool,
}

impl App {
    fn relayout(&mut self) {
        let pw = ((self.width as f64 * self.scale).round() as u32).max(1);
        let ph = ((self.height as f64 * self.scale).round() as u32).max(1);
        self.renderer.resize(pw, ph);
        match &self.viewport {
            Some(v) => v.set_destination(self.width as i32, self.height as i32),
            None => self.window.wl_surface().set_buffer_scale(self.scale.round().max(1.0) as i32),
        }
        self.layout_panes();
    }

    fn set_font_size(&mut self, size: f32) {
        self.font_size = size.clamp(4.0, 200.0);
        self.fonts.set_size(&self.config.font, self.font_size, self.scale);
        self.renderer.clear_glyphs();
        self.relayout();
    }

    fn set_scale(&mut self, scale: f64) {
        if (scale - self.scale).abs() > f64::EPSILON {
            self.scale = scale;
            self.fonts.set_size(&self.config.font, self.font_size, self.scale);
            self.renderer.clear_glyphs();
            if self.configured {
                self.relayout();
            }
        }
    }

    /// Advances the active window's cursor trail; returns its corners while
    /// it animates.
    fn update_trail(&mut self) -> Option<[[f32; 2]; 4]> {
        let cfg = self.config.cursor.clone();
        let m = self.fonts.metrics;
        let pad = self.pad_px();
        let pane = self.pane_mut();
        if cfg.trail == 0 {
            pane.trail = None;
            return None;
        }
        let (cx, cy) = pane.term.cursor();
        let (cw, ch) = (m.cell_w as f32, m.cell_h as f32);
        let rect = [pane.inner.x + pad + cx as f32 * cw, pane.inner.y + pad + cy as f32 * ch, cw, ch];
        let visible = pane.term.modes.cursor_visible && pane.term.scroll == 0;
        let now = Instant::now();
        let t = pane.trail.get_or_insert_with(|| Trail { corners: corners(rect), target: rect, moved: now, tick: now, active: false });
        if !visible {
            t.active = false;
            t.target = rect;
            t.corners = corners(rect);
            return None;
        }
        if rect != t.target {
            let dist = ((rect[0] - t.target[0]).abs() / cw).max((rect[1] - t.target[1]).abs() / ch);
            let still = now.duration_since(t.moved).as_millis() >= cfg.trail as u128;
            if (still || t.active) && dist >= cfg.trail_start_threshold {
                if !t.active {
                    t.tick = now;
                }
                t.active = true;
            } else if !t.active {
                t.corners = corners(rect);
            }
            t.target = rect;
            t.moved = now;
        }
        if !t.active {
            return None;
        }
        let dt = now.duration_since(t.tick).as_secs_f32();
        t.tick = now;
        let goal = corners(rect);
        let (gc, cc) = (center(&goal), center(&t.corners));
        let mv = [gc[0] - cc[0], gc[1] - cc[1]];
        let mut done = true;
        for i in 0..4 {
            // Corners on the side the cursor moved to lead; the rest trail.
            let rel = [goal[i][0] - gc[0], goal[i][1] - gc[1]];
            let leading = rel[0] * mv[0] + rel[1] * mv[1] > 0.0;
            let decay = if leading { cfg.trail_decay[0] } else { cfg.trail_decay[1] }.max(0.001);
            let k = 1.0 - (-10.0 * dt / decay).exp2();
            for j in 0..2 {
                t.corners[i][j] += (goal[i][j] - t.corners[i][j]) * k;
                if (goal[i][j] - t.corners[i][j]).abs() > 0.5 {
                    done = false;
                }
            }
        }
        if done {
            t.active = false;
            t.corners = goal;
            return None;
        }
        Some(t.corners)
    }

    /// The cursor is animating and needs another frame now.
    fn animating(&mut self) -> bool {
        if self.pane().trail.as_ref().is_some_and(|t| t.active) {
            return true;
        }
        if self.frame_pending || !self.config.cursor.blink_ease || !self.blinking() {
            return false;
        }
        let due = self.last_draw + FADE_STEP;
        if Instant::now() >= due {
            return true;
        }
        if !self.fade_timer {
            self.fade_timer = true;
            let _ = self.lh.insert_source(Timer::from_deadline(due), |_, _, app: &mut App| {
                app.fade_timer = false;
                TimeoutAction::Drop
            });
        }
        false
    }

    fn draw(&mut self) {
        let surface = self.window.wl_surface().clone();
        surface.frame(&self.qh, FrameCallbackData(surface.clone()));
        let trail = self.update_trail();
        let ease = self.config.cursor.blink_ease;
        let cursor_alpha = if ease && self.blinking() {
            let phase = self.last_input.elapsed().as_secs_f32() / self.config.cursor.blink_interval;
            0.5 + 0.5 * (std::f32::consts::PI * phase).cos()
        } else {
            1.0
        };
        let blink_hidden = !ease && !self.blink_on && self.blinking();
        let visible = self.visible();
        self.renderer.retain_built(|id| visible.iter().any(|v| v.0 == id));
        let decorations = self.decorations();
        let pad = self.pad_px();
        self.renderer.sync_images(self.tabs.iter_mut().flat_map(|t| t.panes.iter_mut().map(|p| &mut p.term.graphics)));
        let bg = self.pane().term.palette.bg;
        self.renderer.begin(bg, self.config.window.opacity);
        let colors = &self.config.colors;
        let tab = &mut self.tabs[self.active_tab];
        for (id, _) in &visible {
            let active = *id == tab.active;
            let Some(pane) = tab.panes.iter_mut().find(|p| p.id == *id) else { continue };
            let style = Style {
                focused: self.focused && active,
                cursor_visible: !(active && blink_hidden),
                cursor_alpha: if active { cursor_alpha } else { 1.0 },
                trail: if active { trail } else { None },
                cursor_shape: pane.term.cursor_shape,
                cursor_color: colors.cursor.map(|h| h.0),
                cursor_text: colors.cursor_text.map(|h| h.0),
                selection_fg: colors.selection_foreground.map(|h| h.0),
                selection_bg: colors.selection_background.map(|h| h.0),
                scale: self.scale as f32,
                hover: if active { self.hover.as_ref().map(|h| h.1) } else { None },
                url_color: colors.url.map(|h| h.0),
                scrollbar: {
                    let sb = &self.config.scrollbar;
                    scrollbar_shown(sb.mode, &pane.term).then_some((sb.width, sb.min_handle_height, sb.opacity))
                },
            };
            let changed = self.dirty || pane.term.dirty;
            self.renderer.draw_term(*id, &pane.term, &mut self.fonts, &style, pane.inner, pad, changed);
            pane.term.dirty = false;
        }
        self.renderer.draw_shapes(&mut self.fonts, &decorations);
        self.renderer.finish();
        self.frame_pending = true;
        self.last_draw = Instant::now();
        self.dirty = false;
    }

    /// Runs after every batch of events: answers the programs, applies
    /// terminal events and draws if something changed.
    fn after_dispatch(&mut self) {
        let mut events = Vec::new();
        for tab in &mut self.tabs {
            for pane in &mut tab.panes {
                if !pane.term.replies.is_empty() {
                    let replies = std::mem::take(&mut pane.term.replies);
                    pane.pty.write(&replies);
                }
                events.extend(std::mem::take(&mut pane.term.events).into_iter().map(|e| (pane.id, e)));
                if pane.pty.has_pending() {
                    pane.pty.flush();
                }
            }
        }
        let focused_id = self.tab().active;
        for (id, ev) in events {
            let is_focused = id == focused_id;
            match ev {
                term::Event::Title(t) => {
                    if let Some(p) = self.tabs.iter_mut().find_map(|tab| tab.pane_mut(id)) {
                        p.title = t;
                    }
                    if is_focused && !self.title_locked {
                        self.window.set_title(self.pane().title.clone());
                    }
                    self.dirty = true;
                }
                term::Event::Clipboard(text) => self.set_clipboard(text),
                term::Event::Dnd(meta, payload) => self.dnd_message(id, &meta, &payload),
                term::Event::Notify { title, body } => notify(&title, &body),
                term::Event::Bell => {
                    if !(is_focused && self.focused) {
                        if let Some(p) = self.tabs.iter_mut().find_map(|tab| tab.pane_mut(id)) {
                            p.bell = true;
                        }
                        self.dirty = true;
                    }
                    let cmd = &self.config.bell.command;
                    if !cmd.is_empty() && self.last_bell.is_none_or(|t| t.elapsed() > Duration::from_millis(100)) {
                        self.last_bell = Some(Instant::now());
                        spawn_detached(cmd, None);
                    }
                }
            }
        }
        if self.exit {
            return;
        }
        let visible: Vec<u32> = self.visible().into_iter().map(|(id, _)| id).collect();
        let tab = &mut self.tabs[self.active_tab];
        let mut waiting = None;
        for pane in tab.panes.iter_mut().filter(|p| visible.contains(&p.id)) {
            if pane.term.modes.sync {
                let since = *pane.sync_since.get_or_insert_with(Instant::now);
                if since.elapsed() < SYNC_TIMEOUT {
                    waiting = Some(waiting.map_or(since, |w: Instant| w.min(since)));
                }
            } else {
                pane.sync_since = None;
            }
        }
        if let Some(since) = waiting {
            if !self.sync_timer {
                self.sync_timer = true;
                let _ = self.lh.insert_source(Timer::from_deadline(since + SYNC_TIMEOUT), |_, _, app: &mut App| {
                    app.sync_timer = false;
                    app.dirty = true;
                    TimeoutAction::Drop
                });
            }
            return;
        }
        let animating = self.animating();
        let tab = &self.tabs[self.active_tab];
        let changed = animating || self.dirty || tab.panes.iter().any(|p| p.term.dirty && visible.contains(&p.id));
        if self.configured && changed && !self.frame_pending {
            self.draw();
        }
    }

    fn send(&mut self, bytes: &[u8]) {
        self.pane_mut().pty.write(bytes);
    }

    // Cursor blinking

    fn blinking(&self) -> bool {
        self.config.cursor.blink_interval > 0.0
            && self.focused
            && self.pane().term.modes.cursor_blink
            && self.last_input.elapsed().as_secs_f32() < self.config.cursor.stop_blinking_after
    }

    fn reset_blink(&mut self) {
        self.last_input = Instant::now();
        if !self.blink_on {
            self.blink_on = true;
            self.dirty = true;
        }
        if let Some(t) = self.blink_timer.take() {
            self.lh.remove(t);
        }
        if self.config.cursor.blink_interval <= 0.0 {
            return;
        }
        let interval = Duration::from_secs_f32(self.config.cursor.blink_interval);
        self.blink_timer = self
            .lh
            .insert_source(Timer::from_duration(interval), move |_, _, app: &mut App| {
                if app.blinking() {
                    app.blink_on = !app.blink_on;
                    app.dirty |= !app.config.cursor.blink_ease;
                    TimeoutAction::ToDuration(interval)
                } else {
                    // Fading may have stopped at any opacity.
                    if !app.blink_on || app.config.cursor.blink_ease {
                        app.blink_on = true;
                        app.dirty = true;
                    }
                    app.blink_timer = None;
                    TimeoutAction::Drop
                }
            })
            .ok();
    }

    // Keyboard

    fn key(&mut self, event: KeyEvent, kind: KeyKind) {
        let sym = event.keysym;
        let flags = self.pane().term.kbd_flags();
        let level0 = |km: &Option<xkb::Keymap>, layout: u32| {
            km.as_ref()?.key_get_syms_by_level(xkb::Keycode::new(event.raw_code + 8), layout, 0).first().copied()
        };
        let base = level0(&self.xkb_keymap, self.layout);
        let modifier = is_modifier(sym);
        if kind == KeyKind::Release {
            if let Some(i) = self.consumed_keys.iter().position(|&k| k == event.raw_code) {
                self.consumed_keys.swap_remove(i);
                return;
            }
            if flags & 2 == 0 {
                return;
            }
        } else if !modifier {
            self.reset_blink();
            if self.modal.is_some() {
                if kind == KeyKind::Press {
                    self.consumed_keys.push(event.raw_code);
                }
                self.modal_key(&event);
                return;
            }
            let syms: Vec<Keysym> = std::iter::once(sym).chain(base).collect();
            if let Some(action) = self.bindings.lookup(&syms, &self.modifiers) {
                if kind == KeyKind::Press {
                    self.consumed_keys.push(event.raw_code);
                }
                self.action(action);
                return;
            }
        }
        let app_cursor = self.pane().term.modes.app_cursor;
        let bytes = if flags == 0 {
            if kind == KeyKind::Release || modifier {
                return;
            }
            keys::encode(sym, event.utf8.as_deref(), &self.modifiers, app_cursor)
        } else {
            let input = KeyInput {
                sym,
                base,
                us: level0(&self.xkb_us, 0),
                text: event.utf8.as_deref(),
                mods: self.modifiers,
                kind,
            };
            keys::encode_kitty(&input, flags, app_cursor)
        };
        if let Some(bytes) = bytes {
            if kind != KeyKind::Release {
                self.pane_mut().term.scroll_to_bottom();
            }
            self.send(&bytes);
        }
    }

    /// A key while the tab title prompt or resizing mode is up.
    fn modal_key(&mut self, event: &KeyEvent) {
        let Some(mut modal) = self.modal.take() else { return };
        self.dirty = true;
        let sym = event.keysym;
        match &mut modal {
            Modal::TabTitle(text) => match sym {
                Keysym::Escape => return,
                Keysym::Return | Keysym::KP_Enter => {
                    let title = text.trim().to_string();
                    self.tabs[self.active_tab].title = (!title.is_empty()).then_some(title);
                    return;
                }
                Keysym::BackSpace => {
                    text.pop();
                }
                _ => {
                    if let Some(t) = event.utf8.as_deref() {
                        text.extend(t.chars().filter(|c| !c.is_control()));
                    }
                }
            },
            Modal::Resize => {
                let cells = if self.modifiers.ctrl { 4 } else { 2 };
                let how = match sym.key_char().map(|c| c.to_ascii_lowercase()) {
                    Some('w') => Some(Resize::Wider),
                    Some('n') => Some(Resize::Narrower),
                    Some('t') => Some(Resize::Taller),
                    Some('s') => Some(Resize::Shorter),
                    Some('r') => Some(Resize::Reset),
                    _ => None,
                };
                match how {
                    Some(how) => {
                        self.tab_action(Action::ResizeWindow(how, cells));
                    }
                    None if matches!(sym, Keysym::Escape | Keysym::Return | Keysym::KP_Enter | Keysym::q) => return,
                    None => {}
                }
            }
        }
        self.modal = Some(modal);
    }

    /// A remote control request (`terminal @ ...`).
    fn remote(&mut self, stream: std::os::unix::net::UnixStream) {
        let Some(req) = remote::read(&stream) else { return };
        let id = if req.window == 0 { self.tab().active } else { req.window };
        let result = match req.cmd.as_str() {
            "get-text" => {
                let mut extent = "screen";
                let mut bad = None;
                for a in &req.args {
                    match a.strip_prefix("--extent=") {
                        Some(e) => extent = e,
                        None if a == "--ansi" => {}
                        None => bad = Some(a.clone()),
                    }
                }
                match (bad, self.pane_by_id(id)) {
                    (Some(a), _) => Err(format!("get-text: unknown option {a}")),
                    (None, None) => Err(format!("no window with id {id}")),
                    (None, Some(p)) => match extent {
                        "screen" => Ok(p.term.text(false)),
                        "all" => Ok(p.term.text(true)),
                        "selection" => Ok(p.term.selection_text().map(|s| s + "\n").unwrap_or_default()),
                        e => Err(format!("get-text: unknown extent {e} (screen, all or selection)")),
                    },
                }
            }
            "set-tab-title" => match self.tabs.iter_mut().find(|t| t.pane(id).is_some()) {
                Some(tab) => {
                    let title = req.args.join(" ");
                    tab.title = (!title.trim().is_empty()).then(|| title.trim().to_string());
                    self.dirty = true;
                    Ok(String::new())
                }
                None => Err(format!("no window with id {id}")),
            },
            c => Err(format!("unknown command {c} (see terminal @ --help)")),
        };
        remote::reply(stream, result);
    }

    fn action(&mut self, action: Action) {
        if self.tab_action(action.clone()) {
            return;
        }
        let term = &mut self.pane_mut().term;
        let page = term.rows.saturating_sub(1).max(1) as isize;
        match action {
            Action::Copy => {
                if let Some(text) = term.selection_text() {
                    self.set_clipboard(text);
                }
            }
            Action::Paste => self.request_paste(),
            Action::ScrollLineUp => term.scroll_view(1),
            Action::ScrollLineDown => term.scroll_view(-1),
            Action::ScrollPageUp => term.scroll_view(page),
            Action::ScrollPageDown => term.scroll_view(-page),
            Action::ScrollHome => term.scroll_view(isize::MAX / 2),
            Action::ScrollEnd => term.scroll_to_bottom(),
            Action::IncreaseFontSize => self.set_font_size(self.font_size + 1.0),
            Action::DecreaseFontSize => self.set_font_size(self.font_size - 1.0),
            Action::ResetFontSize => self.set_font_size(self.config.font.size),
            _ => {}
        }
    }

    /// The command that starts a new window of this terminal (before `-e`).
    fn window_argv(&self) -> Vec<String> {
        let exe = std::env::current_exe().map_or_else(|_| "terminal".into(), |p| p.to_string_lossy().into_owned());
        let mut argv = vec![exe, "--app-id".into(), self.app_id.clone()];
        argv.extend(self.passthrough.iter().cloned());
        argv
    }

    fn open_link(&self, uri: &str) {
        let scheme = uri.split_once(':').map_or("", |(s, _)| s).to_ascii_lowercase();
        let path = match uri.strip_prefix("file://") {
            Some(rest) => {
                let (host, path) = rest.find('/').map_or((rest, "/"), |i| (&rest[..i], &rest[i..]));
                let local = host.is_empty()
                    || host == "localhost"
                    || std::fs::read_to_string("/etc/hostname").is_ok_and(|h| h.trim() == host);
                if !local {
                    return;
                }
                // A fragment or query is not part of the path.
                let path = path.split(['#', '?']).next().unwrap_or(path);
                Some(percent_decode(path))
            }
            None => None,
        };
        let actions = self.config.open_actions.clone();
        let fallback = self.config.links.open_command.clone();
        let window = self.window_argv();
        let cwd = self.pane().term.cwd.as_deref().and_then(cwd_path);
        let uri = uri.to_string();
        let (deferred, pane) = (self.deferred.clone(), self.tab().active);
        // Finding a file's type runs a program; keep it off the event loop.
        std::thread::spawn(move || {
            let mime = path.as_deref().map(mime_type);
            let action = actions.iter().find(|a| a.matches(&scheme, mime.as_deref()));
            let file_path = path.clone().unwrap_or_default();
            let file = std::path::Path::new(&file_path).file_name().map_or(String::new(), |n| n.to_string_lossy().into_owned());
            let argv = match action {
                Some(a) => {
                    let cmd: Vec<String> = a
                        .command
                        .iter()
                        .map(|arg| arg.replace("${URL}", &uri).replace("${FILE_PATH}", &file_path).replace("${FILE}", &file))
                        .collect();
                    let dir = path.as_deref().map(std::path::Path::new).and_then(|p| if p.is_dir() { Some(p) } else { p.parent() });
                    if a.overlay {
                        let dir = dir.map(std::path::Path::to_path_buf).or(cwd);
                        let _ = deferred.send(Deferred { pane, command: cmd, dir });
                        return;
                    }
                    if a.window {
                        let mut argv = window;
                        if let Some(dir) = dir {
                            argv.extend(["-d".to_string(), dir.to_string_lossy().into_owned()]);
                        }
                        argv.push("-e".into());
                        argv.extend(cmd);
                        argv
                    } else {
                        cmd
                    }
                }
                None if fallback.is_empty() => return,
                None => {
                    let mut argv = fallback;
                    argv.push(path.unwrap_or(uri));
                    argv
                }
            };
            spawn_detached(&argv, cwd.as_deref());
        });
    }

    fn update_hover(&mut self) {
        let hover = if self.reporting() || self.selecting {
            None
        } else {
            let p = self.point_at(self.pointer_cell);
            self.pane().term.link_at(p).filter(|(_, span)| self.config.links.detect_urls || matches!(span, LinkSpan::Id(_)))
        };
        if hover.as_ref().map(|h| h.1) != self.hover.as_ref().map(|h| h.1) {
            self.hover = hover;
            self.pane_mut().term.dirty = true;
        }
        let icon = if self.hover.is_some() {
            CursorIcon::Pointer
        } else if self.reporting() {
            CursorIcon::Default
        } else {
            CursorIcon::Text
        };
        self.set_pointer_icon(icon);
    }

    fn set_pointer_icon(&mut self, icon: CursorIcon) {
        if icon != self.pointer_icon {
            self.pointer_icon = icon;
            if let Some(p) = &self.pointer {
                let _ = p.set_cursor(&self.conn, icon);
            }
        }
    }

    // Clipboard

    fn set_clipboard(&mut self, text: String) {
        let (Some(manager), Some(device)) = (&self.data_manager, &self.data_device) else { return };
        let source = manager.create_copy_paste_source(&self.qh, TEXT_MIMES.to_vec());
        source.set_selection(device, self.serial);
        self.clipboard = Some((source, text));
    }

    fn request_paste(&mut self) {
        if let Some((_, text)) = &self.clipboard {
            let text = text.clone();
            self.paste(&text);
            return;
        }
        let Some(offer) = self.data_device.as_ref().and_then(|d| d.data().selection_offer()) else { return };
        let Some(mime) = offer.with_mime_types(|mimes| {
            TEXT_MIMES.iter().find(|m| mimes.iter().any(|x| x == *m)).map(|m| m.to_string())
        }) else {
            return;
        };
        let Ok(pipe) = offer.receive(mime) else { return };
        let mut data = Vec::new();
        let _ = self.lh.insert_source(pipe, move |_, file, app: &mut App| {
            // SAFETY: the file is only read, never closed here.
            let file = unsafe { file.get_mut() };
            let mut reader = BufReader::new(file);
            match reader.fill_buf() {
                Ok([]) => {
                    let text = String::from_utf8_lossy(&data).into_owned();
                    app.paste(&text);
                    PostAction::Remove
                }
                Ok(buf) => {
                    let n = buf.len();
                    data.extend_from_slice(buf);
                    reader.consume(n);
                    PostAction::Continue
                }
                Err(e) if matches!(e.kind(), std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock) => {
                    PostAction::Continue
                }
                Err(_) => PostAction::Remove,
            }
        });
    }

    fn paste(&mut self, text: &str) {
        self.pane_mut().term.scroll_to_bottom();
        if self.pane().term.modes.bracketed_paste {
            // A pasted ESC could end the bracket early and run commands.
            let clean: String = text.chars().filter(|&c| c != '\x1b').collect();
            self.send(b"\x1b[200~");
            self.send(clean.as_bytes());
            self.send(b"\x1b[201~");
        } else {
            let text = text.replace("\r\n", "\r").replace('\n', "\r");
            self.send(text.as_bytes());
        }
    }

    // Mouse

    fn cell_at(&self, x: f64, y: f64) -> (usize, usize) {
        self.cell_in(self.tab().active, x, y)
    }

    /// The cell of window `id` at (x, y) logical pixels, clamped to it.
    fn cell_in(&self, id: u32, x: f64, y: f64) -> (usize, usize) {
        let m = self.fonts.metrics;
        let Some(pane) = self.pane_by_id(id) else { return (0, 0) };
        let pad = self.pad_px() as f64;
        let cx = ((x * self.scale - pane.inner.x as f64 - pad) / m.cell_w as f64).floor().max(0.0) as usize;
        let cy = ((y * self.scale - pane.inner.y as f64 - pad) / m.cell_h as f64).floor().max(0.0) as usize;
        (cx.min(pane.term.cols - 1), cy.min(pane.term.rows - 1))
    }

    /// A point in logical pixels, in device pixels from window `id`'s text
    /// area.
    fn px_in(&self, id: u32, x: f64, y: f64) -> (i64, i64) {
        let Some(pane) = self.pane_by_id(id) else { return (0, 0) };
        let pad = self.pad_px() as f64;
        ((x * self.scale - pane.inner.x as f64 - pad) as i64, (y * self.scale - pane.inner.y as f64 - pad) as i64)
    }

    fn point_at(&self, cell: (usize, usize)) -> Point {
        Point { line: self.pane().term.display_line(cell.1), col: cell.0 }
    }

    /// The lowest button held for the program, which drag motion reports.
    fn held_button(&self) -> Option<u8> {
        (self.held_buttons != 0).then(|| self.held_buttons.trailing_zeros() as u8)
    }

    fn reporting(&self) -> bool {
        self.pane().term.modes.mouse != MouseMode::None && !(self.modifiers.shift && self.config.mouse.shift_overrides_grab)
    }

    fn report(&mut self, button: u8, motion: bool, release: bool) {
        let (x, y) = self.pointer_cell;
        let mut code = button as u32;
        if motion {
            code += 32;
        }
        if self.modifiers.shift {
            code += 4;
        }
        if self.modifiers.alt {
            code += 8;
        }
        if self.modifiers.ctrl {
            code += 16;
        }
        let bytes = if self.pane().term.modes.mouse_sgr {
            format!("\x1b[<{code};{};{}{}", x + 1, y + 1, if release { 'm' } else { 'M' }).into_bytes()
        } else {
            let code = if release { 3 + (code & !3) } else { code };
            if x > 222 || y > 222 {
                return;
            }
            vec![0x1b, b'[', b'M', (32 + code) as u8, (33 + x) as u8, (33 + y) as u8]
        };
        self.send(&bytes);
    }

    fn pointer_button(&mut self, button: u32, pressed: bool) {
        let (dx, dy) = ((self.pointer_pos.0 * self.scale) as f32, (self.pointer_pos.1 * self.scale) as f32);
        if pressed && self.tab_bar_click(dx, dy, button, true) {
            self.bar_press = true;
            return;
        }
        if !pressed && std::mem::take(&mut self.bar_press) {
            return;
        }
        if button == BTN_LEFT {
            if pressed && self.held_button().is_none() && !self.selecting {
                if let Some((id, bar)) = self.scrollbar_at(dx, dy) {
                    let top = bar.handle_top(self.pane_by_id(id).map_or(0, |p| p.term.scroll));
                    let grab = if (top..top + bar.handle).contains(&dy) { dy - top } else { bar.handle / 2.0 };
                    self.scrollbar_drag = Some((id, grab));
                    self.drag_scrollbar(dy);
                    return;
                }
                if let Some(d) = self.divider_at(dx, dy) {
                    self.dragging = Some(d);
                    return;
                }
            } else if !pressed && (self.dragging.take().is_some() || self.scrollbar_drag.take().is_some()) {
                return;
            }
        }
        if pressed && self.held_button().is_none() && !self.selecting
            && let Some(id) = self.pane_at(dx, dy).filter(|&id| id != self.tab().active) {
                self.set_active_pane(id);
                self.pointer_cell = self.cell_at(self.pointer_pos.0, self.pointer_pos.1);
            }
        if pressed && button == BTN_LEFT {
            let (id, (x, y)) = (self.tab().active, self.pointer_pos);
            self.dnd_press(id, x, y, self.serial);
        }
        let code = match button {
            BTN_LEFT => 0,
            BTN_MIDDLE => 1,
            BTN_RIGHT => 2,
            _ => return,
        };
        // A release goes to whoever took the press, whatever shift or the
        // program's mouse mode says now.
        if !pressed && self.held_buttons & 1 << code != 0 {
            self.held_buttons &= !(1 << code);
            if !matches!(self.pane().term.modes.mouse, MouseMode::None | MouseMode::X10) {
                self.report(code, false, true);
            }
            return;
        }
        if pressed && !self.selecting && self.reporting() {
            self.held_buttons |= 1 << code;
            self.report(code, false, false);
            return;
        }
        if button != BTN_LEFT {
            return;
        }
        let p = self.point_at(self.pointer_cell);
        if pressed {
            let now = Instant::now();
            let count = match self.last_click {
                Some((t, q, n)) if now.duration_since(t) < Duration::from_millis(400) && q == p => n % 3 + 1,
                _ => 1,
            };
            self.last_click = Some((now, p, count));
            if count == 1 && self.pane().term.is_selected(p) {
                let (id, (x, y)) = (self.tab().active, self.pointer_pos);
                if self.text_drag_press(id, x, y, self.serial) {
                    return;
                }
            }
            self.selecting = true;
            self.press_point = Some(p);
            self.pane_mut().term.selection = match count {
                2 => Some(Selection { anchor: p, head: p, mode: SelectMode::Word }),
                3 => Some(Selection { anchor: p, head: p, mode: SelectMode::Line }),
                _ => None,
            };
            self.pane_mut().term.dirty = true;
        } else if self.selecting {
            if self.pane().term.selection.is_none()
                && let Some((uri, _)) = self.hover.clone() {
                    self.open_link(&uri);
                }
            self.end_selection();
        }
    }

    fn end_selection(&mut self) {
        if !std::mem::take(&mut self.selecting) {
            return;
        }
        if self.config.mouse.copy_on_select
            && let Some(text) = self.pane_mut().term.selection_text().filter(|t| !t.is_empty()) {
                self.set_clipboard(text);
            }
    }

    /// The pointer left without its button release (the compositor took
    /// the grab): ends whatever the press started, as a release would.
    fn pointer_lost(&mut self) {
        self.dnd_release();
        self.bar_press = false;
        self.dragging = None;
        self.scrollbar_drag = None;
        self.end_selection();
        let held = std::mem::take(&mut self.held_buttons);
        if !matches!(self.pane().term.modes.mouse, MouseMode::None | MouseMode::X10) {
            for code in (0..3).filter(|c| held & 1 << c != 0) {
                self.report(code, false, true);
            }
        }
    }

    fn pointer_motion(&mut self, x: f64, y: f64) {
        self.pointer_pos = (x, y);
        let (dx, dy) = ((x * self.scale) as f32, (y * self.scale) as f32);
        if let Some(d) = &self.dragging {
            let (handle, pos) = (d.handle.clone(), if d.vertical { dx } else { dy });
            self.drag_divider(&handle, pos);
            return;
        }
        if self.scrollbar_drag.is_some() {
            self.drag_scrollbar(dy);
            return;
        }
        if self.held_button().is_none() && !self.selecting && self.scrollbar_at(dx, dy).is_some() {
            if self.hover.take().is_some() {
                self.dirty = true;
            }
            self.set_pointer_icon(CursorIcon::Default);
            return;
        }
        if self.held_button().is_none() && !self.selecting
            && let Some(d) = self.divider_at(dx, dy) {
                if self.hover.take().is_some() {
                    self.dirty = true;
                }
                self.set_pointer_icon(if d.vertical { CursorIcon::EwResize } else { CursorIcon::NsResize });
                return;
            }
        if self.held_button().is_none() && !self.selecting && self.on_tab_bar(dx, dy) {
            if self.hover.take().is_some() {
                self.dirty = true;
            }
            self.set_pointer_icon(CursorIcon::Default);
            return;
        }
        self.follow_mouse(dx, dy);
        let cell = self.cell_at(x, y);
        let moved = cell != self.pointer_cell;
        self.pointer_cell = cell;
        if moved || self.hover.is_none() {
            self.update_hover();
        }
        if !self.selecting && (self.reporting() || self.held_button().is_some()) {
            if moved {
                match (self.pane().term.modes.mouse, self.held_button()) {
                    (MouseMode::Button | MouseMode::Any, Some(b)) => self.report(b, true, false),
                    (MouseMode::Any, None) => self.report(3, true, false),
                    _ => {}
                }
            }
            return;
        }
        if self.selecting && moved {
            let p = self.point_at(cell);
            let anchor = self.press_point.unwrap_or(p);
            let term = &mut self.pane_mut().term;
            match &mut term.selection {
                Some(sel) => sel.head = p,
                None => term.selection = Some(Selection { anchor, head: p, mode: SelectMode::Char }),
            }
            term.dirty = true;
        }
    }

    /// The shown scrollbar under (x, y) device pixels, and its window.
    fn scrollbar_at(&self, x: f32, y: f32) -> Option<(u32, Scrollbar)> {
        let sb = &self.config.scrollbar;
        let reach = (sb.width.max(8.0) * self.scale as f32).round();
        let (id, _) = self.visible().into_iter().find(|(_, r)| r.contains(x, y))?;
        let pane = self.pane_by_id(id)?;
        let r = pane.inner;
        if !scrollbar_shown(sb.mode, &pane.term) || x < r.x + r.w - reach || x >= r.x + r.w || y < r.y || y >= r.y + r.h {
            return None;
        }
        let bar = Scrollbar::of(&pane.term, r, self.pad_px(), self.fonts.metrics.cell_h as f32, sb.min_handle_height)?;
        Some((id, bar))
    }

    /// Moves the dragged scrollbar's handle to the pointer at `y` device
    /// pixels.
    fn drag_scrollbar(&mut self, y: f32) {
        let Some((id, grab)) = self.scrollbar_drag else { return };
        let (pad, ch, min) = (self.pad_px(), self.fonts.metrics.cell_h as f32, self.config.scrollbar.min_handle_height);
        let Some(pane) = self.pane_by_id_mut(id) else { return };
        let Some(bar) = Scrollbar::of(&pane.term, pane.inner, pad, ch, min) else { return };
        let to = bar.scroll_at(y - grab);
        pane.term.scroll_view(to as isize - pane.term.scroll as isize);
    }

    fn scroll(&mut self, lines: isize) {
        if lines == 0 {
            return;
        }
        if self.reporting() {
            let button = if lines > 0 { 64 } else { 65 };
            for _ in 0..lines.unsigned_abs() {
                self.report(button, false, false);
            }
        } else if self.pane().term.alt_active {
            let key = if lines > 0 { Keysym::Up } else { Keysym::Down };
            let none = Modifiers::default();
            if let Some(bytes) = keys::encode(key, None, &none, self.pane().term.modes.app_cursor) {
                for _ in 0..lines.unsigned_abs() {
                    self.send(&bytes);
                }
            }
        } else {
            self.pane_mut().term.scroll_view(lines);
        }
    }
}

fn scrollbar_shown(mode: ScrollbarMode, term: &term::Term) -> bool {
    match mode {
        ScrollbarMode::Never => false,
        ScrollbarMode::Always => true,
        ScrollbarMode::Scrolled => term.scroll > 0,
    }
}

fn is_modifier(sym: Keysym) -> bool {
    matches!(
        sym,
        Keysym::Shift_L
            | Keysym::Shift_R
            | Keysym::Control_L
            | Keysym::Control_R
            | Keysym::Alt_L
            | Keysym::Alt_R
            | Keysym::Super_L
            | Keysym::Super_R
            | Keysym::Meta_L
            | Keysym::Meta_R
            | Keysym::Caps_Lock
            | Keysym::Num_Lock
            | Keysym::ISO_Level3_Shift
    )
}

fn winsize(cols: usize, rows: usize, cw: u32, ch: u32) -> rustix::termios::Winsize {
    rustix::termios::Winsize {
        ws_row: rows as u16,
        ws_col: cols as u16,
        ws_xpixel: (cols as u32 * cw).min(u16::MAX as u32) as u16,
        ws_ypixel: (rows as u32 * ch).min(u16::MAX as u32) as u16,
    }
}

/// A local file's MIME type, as `file` reports it.
fn mime_type(path: &str) -> String {
    if std::path::Path::new(path).is_dir() {
        return "inode/directory".into();
    }
    std::process::Command::new("file")
        .args(["--brief", "--mime-type", "--dereference", "--", path])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| "application/octet-stream".into())
}

/// The path in an OSC 7 `file://host/path` URL.
fn cwd_path(url: &str) -> Option<std::path::PathBuf> {
    let rest = url.strip_prefix("file://")?;
    let path = &rest[rest.find('/')?..];
    Some(std::path::PathBuf::from(percent_decode(path)))
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = |c: u8| (c as char).to_digit(16);
        if b[i] == b'%' && i + 2 < b.len()
            && let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn default_shell() -> String {
    std::env::var("SHELL").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "/bin/sh".into())
}

pub fn run(opts: Options) -> Result<(), String> {
    let conn = Connection::connect_to_env().map_err(|e| format!("cannot connect to the Wayland compositor: {e}"))?;
    let (globals, event_queue) = registry_queue_init::<App>(&conn).map_err(|e| e.to_string())?;
    let qh = event_queue.handle();
    let mut event_loop: EventLoop<App> = EventLoop::try_new().map_err(|e| e.to_string())?;
    WaylandSource::new(conn.clone(), event_queue).insert(event_loop.handle()).map_err(|e| e.to_string())?;

    let compositor = CompositorState::bind(&globals, &qh).map_err(|_| "the compositor has no wl_compositor")?;
    let xdg = XdgShell::bind(&globals, &qh).map_err(|_| "the compositor has no xdg_wm_base")?;
    let shm = Shm::bind(&globals, &qh).map_err(|_| "the compositor has no wl_shm")?;
    let fractional_manager: Option<WpFractionalScaleManagerV1> = globals.bind(&qh, 1..=1, ScaleData).ok();
    let viewporter: Option<WpViewporter> = globals.bind(&qh, 1..=1, ScaleData).ok();
    let activation = ActivationState::bind(&globals, &qh).ok();
    let data_manager = DataDeviceManagerState::bind(&globals, &qh).ok();

    let config = opts.config;
    let (bindings, key_errors) = Bindings::new(&config.keys);
    let scale = 1.0;
    let fonts = Fonts::new(&config.font, config.font.size, scale)?;

    let surface = compositor.create_surface(&qh);
    let (viewport, fractional) = match (&fractional_manager, &viewporter) {
        (Some(m), Some(v)) => (Some(v.get_viewport(&surface, &qh, ScaleData)), Some(m.get_fractional_scale(&surface, &qh, ScaleData))),
        _ => (None, None),
    };
    let window = xdg.create_window(surface, WindowDecorations::RequestServer, &qh);
    let command = if opts.command.is_empty() {
        vec![config.shell.clone().unwrap_or_else(default_shell)]
    } else {
        opts.command
    };
    let title = opts.title.clone().unwrap_or_else(|| {
        std::path::Path::new(&command[0]).file_name().map_or("terminal".into(), |n| n.to_string_lossy().into_owned())
    });
    window.set_title(title);
    window.set_app_id(opts.app_id.clone());
    window.commit();
    if let (Some(act), Ok(token)) = (&activation, std::env::var("XDG_ACTIVATION_TOKEN")) {
        act.activate::<App>(window.wl_surface(), token);
    }

    let (w, h) = (config.window.width.max(1), config.window.height.max(1));
    let mut renderer = Renderer::new(&conn, window.wl_surface(), w, h)?;
    let mut errors: Vec<String> = opts.config_error.into_iter().collect();
    if let Some(path) = &config.window.background_image
        && let Err(e) = crate::image::load_png(&config::expand_home(path)).and_then(|img| renderer.set_background(&img)) {
            errors.push(format!("background-image: {e}"));
        }
    errors.extend(key_errors);
    let (deferred, deferred_rx) = channel::channel::<Deferred>();
    event_loop
        .handle()
        .insert_source(deferred_rx, |ev, _, app: &mut App| {
            if let channel::Event::Msg(d) = ev {
                app.open_overlay(d.pane, &d.command, d.dir.as_deref());
            }
        })
        .map_err(|e| e.to_string())?;
    let socket = match remote::listen() {
        Ok((listener, file)) => {
            event_loop
                .handle()
                .insert_source(Generic::new(listener, Interest::READ, Mode::Level), |_, l, app: &mut App| {
                    while let Ok((stream, _)) = l.accept() {
                        app.remote(stream);
                    }
                    Ok(PostAction::Continue)
                })
                .map_err(|e| e.to_string())?;
            Some(file)
        }
        Err(e) => {
            errors.push(format!("remote control: {e}"));
            None
        }
    };
    let shell = vec![config.shell.clone().unwrap_or_else(default_shell)];
    let start_dir = opts.directory.clone().or_else(|| std::env::current_dir().ok());

    let mut app = App {
        conn: conn.clone(),
        qh: qh.clone(),
        lh: event_loop.handle(),
        registry: RegistryState::new(&globals),
        seat_state: SeatState::new(&globals, &qh),
        output_state: OutputState::new(&globals, &qh),
        compositor,
        shm,
        window,
        viewport,
        fractional,
        data_manager,
        data_device: None,
        seat: None,
        keyboard: None,
        pointer: None,
        modifiers: Modifiers::default(),
        xkb_keymap: None,
        xkb_us: None,
        layout: 0,
        consumed_keys: Vec::new(),
        serial: 0,
        clipboard: None,
        renderer,
        fonts,
        tabs: Vec::new(),
        active_tab: 0,
        tab_history: Vec::new(),
        tab_hits: Vec::new(),
        next_id: 1,
        dirty: true,
        shell,
        start_dir,
        font_size: config.font.size,
        bindings,
        config,
        width: w,
        height: h,
        scale,
        configured: false,
        frame_pending: false,
        focused: false,
        title_locked: opts.title.is_some(),
        pointer_pos: (0.0, 0.0),
        pointer_cell: (0, 0),
        held_buttons: 0,
        selecting: false,
        press_point: None,
        last_click: None,
        scroll_acc: 0.0,
        blink_on: true,
        last_input: Instant::now(),
        blink_timer: None,
        sync_timer: false,
        last_draw: Instant::now(),
        fade_timer: false,
        hover: None,
        pointer_icon: CursorIcon::Text,
        bar_press: false,
        dragging: None,
        scrollbar_drag: None,
        modal: None,
        deferred,
        socket,
        dnd: dnd::Dnd::default(),
        last_bell: None,
        app_id: opts.app_id.clone(),
        passthrough: opts.passthrough,
        exit: false,
    };

    let m = app.fonts.metrics;
    let pad = app.config.window.padding.round() as u32 + app.config.window.margin.round() as u32;
    let cols = (w.saturating_sub(2 * pad) / m.cell_w).max(1) as usize;
    let rows = (h.saturating_sub(2 * pad) / m.cell_h).max(1) as usize;
    let mut term = app.new_term(cols, rows);
    let mut parser = vte::Parser::new();
    for e in &errors {
        eprintln!("terminal: {e}");
        term.feed(&mut parser, format!("\x1b[31mterminal: {}\x1b[0m\r\n", e.replace('\n', "\r\n")).as_bytes());
    }
    let mut pane = app.spawn_pane(term, &command, opts.directory.as_deref())?;
    pane.parser = parser;
    if let Some(t) = &opts.title {
        pane.title = t.clone();
    }
    let tab = app.new_tab(pane);
    app.tab_history.push(tab.id());
    app.tabs.push(tab);

    while !app.exit {
        let timeout = app.tabs.iter().any(|t| t.panes.iter().any(|p| p.pty.has_pending())).then_some(Duration::from_millis(5));
        event_loop.dispatch(timeout, &mut app).map_err(|e| e.to_string())?;
        app.after_dispatch();
        let _ = app.conn.flush();
    }
    Ok(())
}

struct ScaleData;

impl Dispatch2<WpFractionalScaleV1, App> for ScaleData {
    fn event(&self, app: &mut App, _: &WpFractionalScaleV1, event: wp_fractional_scale_v1::Event, _: &Connection, _: &QueueHandle<App>) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
            app.set_scale(scale as f64 / 120.0);
        }
    }
}

macro_rules! no_events {
    ($($iface:ty),*) => {$(
        impl Dispatch2<$iface, App> for ScaleData {
            fn event(&self, _: &mut App, _: &$iface, _: <$iface as Proxy>::Event, _: &Connection, _: &QueueHandle<App>) {}
        }
    )*};
}

no_events!(WpFractionalScaleManagerV1, WpViewporter, WpViewport);

impl CompositorHandler for App {
    fn scale_factor_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, factor: i32) {
        if self.fractional.is_none() {
            self.set_scale(factor as f64);
        }
    }

    fn transform_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: wl_output::Transform) {}

    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {
        self.frame_pending = false;
    }

    fn surface_enter(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}

    fn surface_leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}
}

impl OutputHandler for App {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl WindowHandler for App {
    fn request_close(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &Window) {
        self.exit = true;
    }

    fn configure(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &Window, configure: WindowConfigure, _: u32) {
        let w = configure.new_size.0.map_or(self.width, |v| v.get());
        let h = configure.new_size.1.map_or(self.height, |v| v.get());
        let changed = !self.configured || (w, h) != (self.width, self.height);
        self.width = w;
        self.height = h;
        self.configured = true;
        if changed {
            self.relayout();
        }
        // A configure must be answered with a commit even while a frame is pending.
        self.draw();
    }
}

impl ActivationHandler for App {
    type RequestUdata = ();
    fn new_token(&mut self, _: String, _: &RequestData<()>) {}
}

impl SeatHandler for App {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }

    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}

    fn new_capability(&mut self, _: &Connection, qh: &QueueHandle<Self>, seat: wl_seat::WlSeat, capability: Capability) {
        if self.seat.is_none() {
            if let Some(m) = &self.data_manager {
                self.data_device = Some(m.get_data_device(qh, &seat));
            }
            self.seat = Some(seat.clone());
        }
        if capability == Capability::Keyboard && self.keyboard.is_none() {
            let lh = self.lh.clone();
            self.keyboard = self
                .seat_state
                .get_keyboard_with_repeat(qh, &seat, None, lh, Box::new(|app: &mut App, _, event| app.key(event, KeyKind::Repeat)))
                .ok();
        }
        if capability == Capability::Pointer && self.pointer.is_none() {
            let surface = self.compositor.create_surface(qh);
            self.pointer = self
                .seat_state
                .get_pointer_with_theme::<App, ()>(qh, &seat, self.shm.wl_shm(), surface, ThemeSpec::default())
                .ok();
        }
    }

    fn remove_capability(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat, capability: Capability) {
        if capability == Capability::Keyboard
            && let Some(k) = self.keyboard.take() {
                k.release();
            }
        if capability == Capability::Pointer {
            self.pointer = None;
        }
    }

    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

impl KeyboardHandler for App {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: &wl_surface::WlSurface,
        serial: u32,
        _: &[u32],
        _: &[Keysym],
    ) {
        self.serial = serial;
        self.focused = true;
        self.pane_mut().bell = false;
        if self.pane().term.modes.focus_events {
            self.send(b"\x1b[I");
        }
        self.reset_blink();
        self.pane_mut().term.dirty = true;
    }

    fn leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: &wl_surface::WlSurface, _: u32) {
        self.focused = false;
        if self.pane().term.modes.focus_events {
            self.send(b"\x1b[O");
        }
        self.pane_mut().term.dirty = true;
    }

    fn press_key(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, serial: u32, event: KeyEvent) {
        self.serial = serial;
        self.key(event, KeyKind::Press);
    }

    fn repeat_key(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: u32, event: KeyEvent) {
        self.key(event, KeyKind::Repeat);
    }

    fn release_key(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: u32, event: KeyEvent) {
        self.key(event, KeyKind::Release);
    }

    fn update_keymap(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, keymap: Keymap<'_>) {
        let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        self.xkb_keymap =
            xkb::Keymap::new_from_string(&ctx, keymap.as_string(), xkb::KEYMAP_FORMAT_TEXT_V1, xkb::COMPILE_NO_FLAGS);
        if self.xkb_us.is_none() {
            self.xkb_us = xkb::Keymap::new_from_names(&ctx, "", "", "us", "", None, xkb::COMPILE_NO_FLAGS);
        }
    }

    fn update_modifiers(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        modifiers: Modifiers,
        _: RawModifiers,
        layout: u32,
    ) {
        self.modifiers = modifiers;
        self.layout = layout;
    }
}

impl PointerHandler for App {
    fn pointer_frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_pointer::WlPointer, events: &[PointerEvent]) {
        for event in events {
            if &event.surface != self.window.wl_surface() {
                continue;
            }
            let (x, y) = event.position;
            match &event.kind {
                PointerEventKind::Enter { .. } => {
                    if let Some(p) = &self.pointer {
                        let _ = p.set_cursor(&self.conn, CursorIcon::Text);
                    }
                    self.pointer_icon = CursorIcon::Text;
                    self.pointer_motion(x, y);
                }
                PointerEventKind::Leave { .. } => self.pointer_lost(),
                PointerEventKind::Motion { .. } => {
                    self.pointer_motion(x, y);
                    self.dnd_pointer_motion(x, y);
                }
                PointerEventKind::Press { button, serial, .. } => {
                    self.serial = *serial;
                    self.pointer_motion(x, y);
                    self.pointer_button(*button, true);
                }
                PointerEventKind::Release { button, serial, .. } => {
                    self.serial = *serial;
                    if *button == BTN_LEFT {
                        self.dnd_release();
                    }
                    self.pointer_button(*button, false);
                }
                PointerEventKind::Axis { vertical, source, .. } => {
                    let lines = if vertical.value120 != 0 || vertical.discrete != 0 {
                        let v120 = if vertical.value120 != 0 { vertical.value120 } else { vertical.discrete * 120 };
                        self.scroll_acc += -(v120 as f64) / 120.0 * self.config.mouse.wheel_scroll_multiplier as f64;
                        let n = self.scroll_acc.trunc();
                        self.scroll_acc -= n;
                        n as isize
                    } else if vertical.absolute != 0.0 {
                        // Touchpads: kitty-compatible units, a tenth of the
                        // reported distance times the multiplier, in pixels.
                        let px = -vertical.absolute / 10.0 * self.config.mouse.touch_scroll_multiplier as f64;
                        self.scroll_acc += px / self.fonts.metrics.cell_h as f64;
                        let n = self.scroll_acc.trunc();
                        self.scroll_acc -= n;
                        n as isize
                    } else {
                        0
                    };
                    if vertical.stop || source.is_some() && lines != 0 && vertical.absolute == 0.0 {
                        self.scroll_acc = 0.0;
                    }
                    self.scroll(lines);
                }
            }
        }
    }
}

impl DataDeviceHandler for App {
    fn enter(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice, x: f64, y: f64, surface: &wl_surface::WlSurface) {
        if surface == self.window.wl_surface() {
            self.dnd_enter(x, y);
        }
    }
    fn leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice) {
        self.dnd_leave();
    }
    fn motion(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice, x: f64, y: f64) {
        self.dnd_motion(x, y);
    }
    fn selection(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice) {}
    fn drop_performed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice) {
        self.dnd_drop();
    }
}

impl DataOfferHandler for App {
    fn source_actions(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &mut DragOffer, _: DndAction) {}
    fn selected_action(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &mut DragOffer, _: DndAction) {}
}

impl DataSourceHandler for App {
    fn accept_mime(&mut self, _: &Connection, _: &QueueHandle<Self>, source: &WlDataSource, mime: Option<String>) {
        self.drag_accepted(source, mime);
    }

    fn send_request(&mut self, _: &Connection, _: &QueueHandle<Self>, source: &WlDataSource, mime: String, mut fd: WritePipe) {
        if let Some((s, text)) = &self.clipboard
            && s.inner() == source {
                let _ = fd.write_all(text.as_bytes());
                return;
            }
        self.drag_send(source, &mime, fd);
    }

    fn cancelled(&mut self, _: &Connection, _: &QueueHandle<Self>, source: &WlDataSource) {
        if self.clipboard.as_ref().is_some_and(|(s, _)| s.inner() == source) {
            self.clipboard = None;
            return;
        }
        self.drag_ended(source, true);
    }

    fn dnd_dropped(&mut self, _: &Connection, _: &QueueHandle<Self>, source: &WlDataSource) {
        self.drag_dropped(source);
    }

    fn dnd_finished(&mut self, _: &Connection, _: &QueueHandle<Self>, source: &WlDataSource) {
        self.drag_ended(source, false);
    }

    fn action(&mut self, _: &Connection, _: &QueueHandle<Self>, source: &WlDataSource, action: DndAction) {
        self.drag_action(source, action);
    }
}

impl ShmHandler for App {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for App {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }
    registry_handlers![OutputState, SeatState];
}

smithay_client_toolkit::delegate_dispatch2!(App);
smithay_client_toolkit::delegate_registry!(App);

/// Shows a desktop notification through the notification daemon (gdbus
/// from glib, so no D-Bus library is linked in).
fn notify(title: &str, body: &str) {
    let quote = |s: &str| format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"));
    let argv: Vec<String> = [
        "gdbus", "call", "--session", "--dest", "org.freedesktop.Notifications", "--object-path", "/org/freedesktop/Notifications",
        "--method", "org.freedesktop.Notifications.Notify", "'terminal'", "0", "'adelmonte-terminal'",
    ]
    .iter()
    .map(|s| s.to_string())
    .chain([quote(title), quote(body), "@as []".into(), "@a{sv} {}".into(), "int32 -1".into()])
    .collect();
    spawn_detached(&argv, None);
}
