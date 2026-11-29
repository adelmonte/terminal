//! The window: Wayland events in, frames out, bytes to and from the pty.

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
        keyboard::{KeyEvent, KeyboardHandler, Keysym, Modifiers, RawModifiers},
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

use crate::config::{self, Config};
use crate::font::Fonts;
use crate::keys::{self, Action, Bindings};
use crate::pty::Pty;
use crate::render::{Renderer, Style};
use crate::term::{self, MouseMode, Point, SelectMode, Selection, Term};

pub struct Options {
    pub app_id: String,
    pub title: Option<String>,
    pub directory: Option<std::path::PathBuf>,
    pub command: Vec<String>,
    pub config: Config,
    pub config_error: Option<String>,
}

const TEXT_MIMES: [&str; 4] = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain", "TEXT"];
/// Longest a program may hold back drawing with synchronized output.
const SYNC_TIMEOUT: Duration = Duration::from_millis(150);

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
    serial: u32,
    clipboard: Option<(CopyPasteSource, String)>,
    renderer: Renderer,
    fonts: Fonts,
    term: Term,
    parser: vte::Parser,
    pty: Pty,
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
    held_button: Option<u8>,
    selecting: bool,
    press_point: Option<Point>,
    last_click: Option<(Instant, Point, u8)>,
    scroll_acc: f64,
    blink_on: bool,
    last_input: Instant,
    blink_timer: Option<RegistrationToken>,
    sync_since: Option<Instant>,
    sync_timer: bool,
    exit: bool,
}

impl App {
    fn pad_px(&self) -> f64 {
        (self.config.window.padding as f64 * self.scale).round()
    }

    fn relayout(&mut self) {
        let pw = ((self.width as f64 * self.scale).round() as u32).max(1);
        let ph = ((self.height as f64 * self.scale).round() as u32).max(1);
        self.renderer.resize(pw, ph);
        match &self.viewport {
            Some(v) => v.set_destination(self.width as i32, self.height as i32),
            None => self.window.wl_surface().set_buffer_scale(self.scale.round().max(1.0) as i32),
        }
        let m = self.fonts.metrics;
        let pad = self.pad_px() as u32;
        let cols = (pw.saturating_sub(2 * pad) / m.cell_w).max(1) as usize;
        let rows = (ph.saturating_sub(2 * pad) / m.cell_h).max(1) as usize;
        self.term.cell_px = (m.cell_w, m.cell_h);
        self.term.resize(cols, rows);
        self.pty.resize(winsize(cols, rows, m.cell_w, m.cell_h));
        self.term.dirty = true;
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

    fn draw(&mut self) {
        let surface = self.window.wl_surface().clone();
        surface.frame(&self.qh, FrameCallbackData(surface.clone()));
        let blink_hidden = !self.blink_on && self.blinking();
        let colors = &self.config.colors;
        let style = Style {
            padding: self.config.window.padding,
            opacity: self.config.window.opacity,
            focused: self.focused,
            cursor_visible: !blink_hidden,
            cursor_shape: self.term.cursor_shape,
            cursor_color: colors.cursor.map(|h| h.0),
            cursor_text: colors.cursor_text.map(|h| h.0),
            selection_fg: colors.selection_foreground.map(|h| h.0),
            selection_bg: colors.selection_background.map(|h| h.0),
            scale: self.scale as f32,
        };
        self.renderer.draw(&self.term, &mut self.fonts, &style);
        self.frame_pending = true;
        self.term.dirty = false;
    }

    /// Runs after every batch of events: answers the program, applies
    /// terminal events and draws if something changed.
    fn after_dispatch(&mut self) {
        if !self.term.replies.is_empty() {
            let replies = std::mem::take(&mut self.term.replies);
            self.pty.write(&replies);
        }
        for ev in std::mem::take(&mut self.term.events) {
            match ev {
                term::Event::Title(t) => {
                    if !self.title_locked {
                        self.window.set_title(t);
                    }
                }
                term::Event::Clipboard(text) => self.set_clipboard(text),
                term::Event::Bell => {}
            }
        }
        if self.pty.has_pending() {
            self.pty.flush();
        }
        if self.term.modes.sync {
            let since = *self.sync_since.get_or_insert_with(Instant::now);
            if since.elapsed() < SYNC_TIMEOUT {
                if !self.sync_timer {
                    self.sync_timer = true;
                    let _ = self.lh.insert_source(Timer::from_deadline(since + SYNC_TIMEOUT), |_, _, app: &mut App| {
                        app.sync_timer = false;
                        app.term.dirty = true;
                        TimeoutAction::Drop
                    });
                }
                return;
            }
        } else {
            self.sync_since = None;
        }
        if self.configured && self.term.dirty && !self.frame_pending {
            self.draw();
        }
    }

    fn read_pty(&mut self) -> PostAction {
        let mut buf = [0u8; 65536];
        let mut total = 0;
        while total < 4 << 20 {
            match self.pty.read(&mut buf) {
                Ok(0) => {
                    self.exit = true;
                    return PostAction::Remove;
                }
                Ok(n) => {
                    total += n;
                    self.term.feed(&mut self.parser, &buf[..n]);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => {
                    self.exit = true;
                    return PostAction::Remove;
                }
            }
        }
        PostAction::Continue
    }

    fn send(&mut self, bytes: &[u8]) {
        self.pty.write(bytes);
    }

    // Cursor blinking

    fn blinking(&self) -> bool {
        self.config.cursor.blink_interval > 0.0
            && self.focused
            && self.term.modes.cursor_blink
            && self.last_input.elapsed().as_secs_f32() < self.config.cursor.stop_blinking_after
    }

    fn reset_blink(&mut self) {
        self.last_input = Instant::now();
        if !self.blink_on {
            self.blink_on = true;
            self.term.dirty = true;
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
                    app.term.dirty = true;
                    TimeoutAction::ToDuration(interval)
                } else {
                    if !app.blink_on {
                        app.blink_on = true;
                        app.term.dirty = true;
                    }
                    app.blink_timer = None;
                    TimeoutAction::Drop
                }
            })
            .ok();
    }

    // Keyboard

    fn key(&mut self, event: KeyEvent) {
        let sym = event.keysym;
        if is_modifier(sym) {
            return;
        }
        self.reset_blink();
        if let Some(action) = self.bindings.lookup(sym, &self.modifiers) {
            self.action(action);
            return;
        }
        if let Some(bytes) = keys::encode(sym, event.utf8.as_deref(), &self.modifiers, self.term.modes.app_cursor) {
            self.term.scroll_to_bottom();
            self.send(&bytes);
        }
    }

    fn action(&mut self, action: Action) {
        let page = self.term.rows.saturating_sub(1).max(1) as isize;
        match action {
            Action::Copy => {
                if let Some(text) = self.term.selection_text() {
                    self.set_clipboard(text);
                }
            }
            Action::Paste => self.request_paste(),
            Action::ScrollLineUp => self.term.scroll_view(1),
            Action::ScrollLineDown => self.term.scroll_view(-1),
            Action::ScrollPageUp => self.term.scroll_view(page),
            Action::ScrollPageDown => self.term.scroll_view(-page),
            Action::ScrollHome => self.term.scroll_view(isize::MAX / 2),
            Action::ScrollEnd => self.term.scroll_to_bottom(),
            Action::IncreaseFontSize => self.set_font_size(self.font_size + 1.0),
            Action::DecreaseFontSize => self.set_font_size(self.font_size - 1.0),
            Action::ResetFontSize => self.set_font_size(self.config.font.size),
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
        self.term.scroll_to_bottom();
        if self.term.modes.bracketed_paste {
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
        let m = self.fonts.metrics;
        let pad = self.pad_px();
        let cx = ((x * self.scale - pad) / m.cell_w as f64).floor().max(0.0) as usize;
        let cy = ((y * self.scale - pad) / m.cell_h as f64).floor().max(0.0) as usize;
        (cx.min(self.term.cols - 1), cy.min(self.term.rows - 1))
    }

    fn point_at(&self, cell: (usize, usize)) -> Point {
        Point { line: self.term.display_line(cell.1), col: cell.0 }
    }

    fn reporting(&self) -> bool {
        self.term.modes.mouse != MouseMode::None && !self.modifiers.shift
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
        let bytes = if self.term.modes.mouse_sgr {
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
        let code = match button {
            BTN_LEFT => 0,
            BTN_MIDDLE => 1,
            BTN_RIGHT => 2,
            _ => return,
        };
        if self.reporting() {
            if pressed {
                self.held_button = Some(code);
                self.report(code, false, false);
            } else {
                self.held_button = None;
                if self.term.modes.mouse != MouseMode::X10 {
                    self.report(code, false, true);
                }
            }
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
            self.selecting = true;
            self.press_point = Some(p);
            self.term.selection = match count {
                2 => Some(Selection { anchor: p, head: p, mode: SelectMode::Word }),
                3 => Some(Selection { anchor: p, head: p, mode: SelectMode::Line }),
                _ => None,
            };
            self.term.dirty = true;
        } else if self.selecting {
            self.selecting = false;
            if self.config.mouse.copy_on_select {
                if let Some(text) = self.term.selection_text().filter(|t| !t.is_empty()) {
                    self.set_clipboard(text);
                }
            }
        }
    }

    fn pointer_motion(&mut self, x: f64, y: f64) {
        self.pointer_pos = (x, y);
        let cell = self.cell_at(x, y);
        let moved = cell != self.pointer_cell;
        self.pointer_cell = cell;
        if self.reporting() {
            if moved {
                match (self.term.modes.mouse, self.held_button) {
                    (MouseMode::Button | MouseMode::Any, Some(b)) => self.report(b, true, false),
                    (MouseMode::Any, None) => self.report(3, true, false),
                    _ => {}
                }
            }
            return;
        }
        if self.selecting && moved {
            let p = self.point_at(cell);
            match &mut self.term.selection {
                Some(sel) => sel.head = p,
                None => {
                    let anchor = self.press_point.unwrap_or(p);
                    self.term.selection = Some(Selection { anchor, head: p, mode: SelectMode::Char });
                }
            }
            self.term.dirty = true;
        }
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
        } else if self.term.alt_active {
            let key = if lines > 0 { Keysym::Up } else { Keysym::Down };
            let none = Modifiers::default();
            if let Some(bytes) = keys::encode(key, None, &none, self.term.modes.app_cursor) {
                for _ in 0..lines.unsigned_abs() {
                    self.send(&bytes);
                }
            }
        } else {
            self.term.scroll_view(lines);
        }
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
    window.set_app_id(opts.app_id);
    window.commit();
    if let (Some(act), Ok(token)) = (&activation, std::env::var("XDG_ACTIVATION_TOKEN")) {
        act.activate::<App>(window.wl_surface(), token);
    }

    let (w, h) = (config.window.width.max(1), config.window.height.max(1));
    let mut renderer = Renderer::new(&conn, window.wl_surface(), w, h)?;
    let mut errors: Vec<String> = opts.config_error.into_iter().collect();
    if let Some(path) = &config.window.background_image {
        if let Err(e) = crate::image::load_png(&config::expand_home(path)).and_then(|img| renderer.set_background(&img)) {
            errors.push(format!("background-image: {e}"));
        }
    }
    let m = fonts.metrics;
    let pad = (config.window.padding as f64).round() as u32;
    let cols = (w.saturating_sub(2 * pad) / m.cell_w).max(1) as usize;
    let rows = (h.saturating_sub(2 * pad) / m.cell_h).max(1) as usize;
    let mut term = Term::new(cols, rows, config.scrollback_lines, config.colors.palette());
    term.default_shape = match config.cursor.shape {
        config::CursorShape::Block => term::CursorShape::Block,
        config::CursorShape::Beam => term::CursorShape::Beam,
        config::CursorShape::Underline => term::CursorShape::Underline,
    };
    term.cursor_shape = term.default_shape;
    let mut parser = vte::Parser::new();
    errors.extend(key_errors);
    for e in &errors {
        eprintln!("terminal: {e}");
        term.feed(&mut parser, format!("\x1b[31mterminal: {}\x1b[0m\r\n", e.replace('\n', "\r\n")).as_bytes());
    }

    let pty = Pty::spawn(&command, opts.directory.as_deref(), winsize(cols, rows, m.cell_w, m.cell_h))
        .map_err(|e| format!("cannot run {}: {e}", command[0]))?;
    let pty_fd = pty.try_clone_fd().map_err(|e| e.to_string())?;
    event_loop
        .handle()
        .insert_source(Generic::new(pty_fd, Interest::READ, Mode::Level), |_, _, app: &mut App| Ok(app.read_pty()))
        .map_err(|e| e.to_string())?;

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
        serial: 0,
        clipboard: None,
        renderer,
        fonts,
        term,
        parser,
        pty,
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
        held_button: None,
        selecting: false,
        press_point: None,
        last_click: None,
        scroll_acc: 0.0,
        blink_on: true,
        last_input: Instant::now(),
        blink_timer: None,
        sync_since: None,
        sync_timer: false,
        exit: false,
    };

    while !app.exit {
        let timeout = app.pty.has_pending().then_some(Duration::from_millis(5));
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
                .get_keyboard_with_repeat(qh, &seat, None, lh, Box::new(|app: &mut App, _, event| app.key(event)))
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
        if capability == Capability::Keyboard {
            if let Some(k) = self.keyboard.take() {
                k.release();
            }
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
        if self.term.modes.focus_events {
            self.send(b"\x1b[I");
        }
        self.reset_blink();
        self.term.dirty = true;
    }

    fn leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: &wl_surface::WlSurface, _: u32) {
        self.focused = false;
        if self.term.modes.focus_events {
            self.send(b"\x1b[O");
        }
        self.term.dirty = true;
    }

    fn press_key(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, serial: u32, event: KeyEvent) {
        self.serial = serial;
        self.key(event);
    }

    fn repeat_key(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: u32, event: KeyEvent) {
        self.key(event);
    }

    fn release_key(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: u32, _: KeyEvent) {}

    fn update_modifiers(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        modifiers: Modifiers,
        _: RawModifiers,
        _: u32,
    ) {
        self.modifiers = modifiers;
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
                    self.pointer_motion(x, y);
                }
                PointerEventKind::Leave { .. } => {}
                PointerEventKind::Motion { .. } => self.pointer_motion(x, y),
                PointerEventKind::Press { button, serial, .. } => {
                    self.serial = *serial;
                    self.pointer_motion(x, y);
                    self.pointer_button(*button, true);
                }
                PointerEventKind::Release { button, serial, .. } => {
                    self.serial = *serial;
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
    fn enter(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice, _: f64, _: f64, _: &wl_surface::WlSurface) {}
    fn leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice) {}
    fn motion(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice, _: f64, _: f64) {}
    fn selection(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice) {}
    fn drop_performed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice) {}
}

impl DataOfferHandler for App {
    fn source_actions(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &mut DragOffer, _: DndAction) {}
    fn selected_action(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &mut DragOffer, _: DndAction) {}
}

impl DataSourceHandler for App {
    fn accept_mime(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataSource, _: Option<String>) {}

    fn send_request(&mut self, _: &Connection, _: &QueueHandle<Self>, source: &WlDataSource, _: String, mut fd: WritePipe) {
        if let Some((s, text)) = &self.clipboard {
            if s.inner() == source {
                let _ = fd.write_all(text.as_bytes());
            }
        }
    }

    fn cancelled(&mut self, _: &Connection, _: &QueueHandle<Self>, source: &WlDataSource) {
        if self.clipboard.as_ref().is_some_and(|(s, _)| s.inner() == source) {
            self.clipboard = None;
        }
    }

    fn dnd_dropped(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataSource) {}
    fn dnd_finished(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataSource) {}
    fn action(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataSource, _: DndAction) {}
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
