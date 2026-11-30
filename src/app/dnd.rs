//! Kitty's drag and drop protocol (OSC 72) on top of Wayland drag and drop:
//! drops onto a window are offered to its program, and programs can start
//! drags of their own.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};

use smithay_client_toolkit::{
    data_device_manager::{data_offer::DragOffer, data_source::DragSource, WritePipe},
    reexports::{
        calloop::PostAction,
        client::protocol::{wl_data_device_manager::DndAction, wl_data_source::WlDataSource, wl_shm, wl_surface::WlSurface},
    },
    shell::WaylandSurface,
    shm::slot::{Buffer, SlotPool},
};

use super::App;
use crate::term::{base64_decode, base64_encode};

/// Largest payload in one message, after base64 encoding.
const CHUNK: usize = 4096;
/// Most data a program may pre-send for a drag.
const MAX_PRESENT: usize = 64 << 20;
/// Pointer travel, in logical pixels, that makes a press a drag gesture.
const DRAG_DISTANCE: f64 = 6.0;
const MAX_ICON: u32 = 1024;

#[derive(Default)]
pub struct Dnd {
    /// Windows whose programs accept drops / offer drags, with their `i` keys.
    accepting: HashMap<u32, String>,
    offering: HashMap<u32, String>,
    incoming: Option<Incoming>,
    gesture: Option<Gesture>,
    outgoing: Option<Outgoing>,
}

/// A drag from elsewhere over the window.
struct Incoming {
    offer: DragOffer,
    /// The window under the drag, if its program takes drops.
    pane: Option<u32>,
    mimes: Vec<String>,
    cell: (usize, usize),
    dropped: bool,
    op: u32,
}

/// A left button press that may become a drag.
struct Gesture {
    pane: u32,
    start: (f64, f64),
    serial: u32,
    held: bool,
    sent: bool,
}

struct Icon {
    width: u32,
    height: u32,
    /// Premultiplied RGBA.
    rgba: Vec<u8>,
}

/// Keys that came with the first chunk of a pre-sent item.
#[derive(Clone, Copy, Default)]
struct ItemMeta {
    format: i64,
    width: i64,
    height: i64,
    opacity: i64,
}

/// A drag the program is setting up or running.
#[derive(Default)]
struct Outgoing {
    pane: u32,
    ops: u32,
    mime_text: String,
    mimes: Vec<String>,
    mimes_done: bool,
    /// Base64 arriving per item (MIME index, or negative for images).
    receiving: HashMap<i64, (String, ItemMeta)>,
    data: HashMap<i64, Vec<u8>>,
    icons: Vec<Icon>,
    /// Answers to data requests, arriving.
    answers: HashMap<i64, String>,
    /// Data requests waiting for the program to answer.
    waiting: HashMap<i64, Vec<WritePipe>>,
    source: Option<DragSource>,
    icon_surface: Option<(WlSurface, SlotPool, Buffer)>,
}

impl Outgoing {
    fn started(&self) -> bool {
        self.source.is_some()
    }
}

fn parse(meta: &str) -> HashMap<char, String> {
    meta.split(':')
        .filter_map(|kv| {
            let (k, v) = kv.split_once('=')?;
            let mut chars = k.chars();
            match (chars.next(), chars.next()) {
                (Some(c), None) => Some((c, v.to_string())),
                _ => None,
            }
        })
        .collect()
}

fn to_action(op: u32) -> DndAction {
    let mut a = DndAction::empty();
    if op & 1 != 0 {
        a |= DndAction::Copy;
    }
    if op & 2 != 0 {
        a |= DndAction::Move;
    }
    a
}

fn from_action(a: DndAction) -> u32 {
    (a.contains(DndAction::Copy) as u32) | (a.contains(DndAction::Move) as u32) << 1
}

fn write_detached(mut fd: WritePipe, data: Vec<u8>) {
    std::thread::spawn(move || {
        let _ = fd.write_all(&data);
    });
}

impl App {
    fn dnd_send(&mut self, pane: u32, id: Option<&str>, meta: &str, payload: &str) {
        let mut m = meta.to_string();
        if let Some(i) = id.filter(|i| !i.is_empty()) {
            m.push_str(":i=");
            m.push_str(i);
        }
        let s = if payload.is_empty() { format!("\x1b]72;{m}\x1b\\") } else { format!("\x1b]72;{m};{payload}\x1b\\") };
        if let Some(p) = self.pane_by_id_mut(pane) {
            p.pty.write(s.as_bytes());
        }
    }

    fn dnd_send_data(&mut self, pane: u32, id: Option<&str>, meta: &str, data: &[u8]) {
        let b64 = base64_encode(data);
        for chunk in b64.as_bytes().chunks(CHUNK) {
            self.dnd_send(pane, id, &format!("{meta}:m=1"), std::str::from_utf8(chunk).unwrap_or(""));
        }
        self.dnd_send(pane, id, &format!("{meta}:m=0"), "");
    }

    fn accept_id(&self, pane: u32) -> Option<String> {
        self.dnd.accepting.get(&pane).cloned()
    }

    fn offer_id(&self, pane: u32) -> Option<String> {
        self.dnd.offering.get(&pane).cloned()
    }

    /// The window whose drag is running or being set up.
    fn drag_pane(&self) -> Option<u32> {
        self.dnd.outgoing.as_ref().map(|o| o.pane).or(self.dnd.gesture.as_ref().map(|g| g.pane))
    }

    /// Window `pane` closed.
    pub(super) fn dnd_forget(&mut self, pane: u32) {
        self.dnd.accepting.remove(&pane);
        self.dnd.offering.remove(&pane);
        if let Some(inc) = &mut self.dnd.incoming
            && inc.pane == Some(pane) {
                inc.pane = None;
                inc.offer.accept_mime_type(inc.offer.serial, None);
            }
        if self.dnd.gesture.as_ref().is_some_and(|g| g.pane == pane) {
            self.dnd.gesture = None;
        }
        if self.dnd.outgoing.as_ref().is_some_and(|o| o.pane == pane) {
            self.dnd.outgoing = None;
        }
    }

    /// An OSC 72 message from window `pane`'s program.
    pub(super) fn dnd_message(&mut self, pane: u32, meta: &str, payload: &str) {
        let k = parse(meta);
        let int = |c: char| k.get(&c).and_then(|v| v.parse::<i64>().ok()).unwrap_or(0);
        let id = k.get(&'i').cloned();
        let more = int('m') == 1;
        let dragging = self.drag_pane().is_none_or(|p| p == pane);
        match k.get(&'t').and_then(|t| t.chars().next()).unwrap_or('a') {
            'a' => {
                self.dnd.accepting.insert(pane, id.unwrap_or_default());
            }
            'A' => {
                self.dnd.accepting.remove(&pane);
            }
            'q' => self.dnd_send(pane, id.as_deref(), "t=q", ""),
            'm' => self.dnd_accept(pane, int('o') as u32, payload),
            'r' if k.contains_key(&'x') || k.contains_key(&'Y') => self.dnd_request(pane, int('x'), &k),
            'r' => self.dnd_finish(pane, int('o') as u32),
            'o' => match int('x') {
                1 => {
                    self.dnd.offering.insert(pane, id.unwrap_or_default());
                }
                2 => {
                    self.dnd.offering.remove(&pane);
                    if self.dnd.gesture.as_ref().is_some_and(|g| g.pane == pane) {
                        self.dnd.gesture = None;
                    }
                }
                _ if dragging => self.dnd_offer(pane, int('o') as u32, payload, more),
                _ => {}
            },
            _ if !dragging => {}
            'p' => {
                let meta = ItemMeta { format: int('y'), width: int('X'), height: int('Y'), opacity: int('o') };
                self.dnd_present(int('x'), meta, payload, more);
            }
            'P' if int('x') == -1 => self.dnd_start(),
            'P' => self.dnd_set_icon(int('x')),
            'e' => self.dnd_answer(int('y'), payload, more),
            'E' if int('y') == -1 => {
                self.dnd.outgoing = None;
                self.dnd.gesture = None;
            }
            'E' => {
                if let Some(out) = &mut self.dnd.outgoing {
                    out.waiting.remove(&int('y'));
                    out.answers.remove(&int('y'));
                }
            }
            _ => {}
        }
    }

    // Drops onto the windows

    pub(super) fn dnd_enter(&mut self, x: f64, y: f64) {
        let Some(offer) = self.data_device.as_ref().and_then(|d| d.data().drag_offer()) else { return };
        offer.accept_mime_type(offer.serial, None);
        let mimes = offer.with_mime_types(|m| m.to_vec());
        self.dnd.incoming = Some(Incoming { offer, mimes, pane: None, cell: (usize::MAX, usize::MAX), dropped: false, op: 0 });
        self.dnd_motion(x, y);
    }

    fn dnd_position(&self, pane: u32, x: f64, y: f64) -> String {
        let (cx, cy) = self.cell_in(pane, x, y);
        let (px, py) = self.px_in(pane, x, y);
        let ops = self.dnd.incoming.as_ref().map_or(3, |i| match from_action(i.offer.source_actions) {
            0 => 3,
            o => o,
        });
        format!("x={cx}:y={cy}:X={px}:Y={py}:o={ops}")
    }

    /// The drag moved: tells the window under it (if its program takes
    /// drops), and the one it left.
    pub(super) fn dnd_motion(&mut self, x: f64, y: f64) {
        let target = self
            .pane_at((x * self.scale) as f32, (y * self.scale) as f32)
            .filter(|p| self.dnd.accepting.contains_key(p));
        let Some(inc) = &mut self.dnd.incoming else { return };
        if inc.dropped {
            return;
        }
        let first = target != inc.pane;
        if first {
            let left = inc.pane.take();
            inc.pane = target;
            inc.cell = (usize::MAX, usize::MAX);
            inc.op = 0;
            inc.offer.accept_mime_type(inc.offer.serial, None);
            if let Some(old) = left {
                let id = self.accept_id(old);
                self.dnd_send(old, id.as_deref(), "t=m:x=-1:y=-1:X=-1:Y=-1", "");
            }
        }
        let Some(pane) = target else { return };
        let cell = self.cell_in(pane, x, y);
        let pos = self.dnd_position(pane, x, y);
        let Some(inc) = &mut self.dnd.incoming else { return };
        if !first && cell == inc.cell {
            return;
        }
        inc.cell = cell;
        let mimes = if first { inc.mimes.join(" ") } else { String::new() };
        let id = self.accept_id(pane);
        self.dnd_send(pane, id.as_deref(), &format!("t=m:{pos}"), &mimes);
    }

    pub(super) fn dnd_leave(&mut self) {
        if self.dnd.incoming.as_ref().is_some_and(|i| !i.dropped) {
            let inc = self.dnd.incoming.take().unwrap();
            inc.offer.destroy();
            if let Some(pane) = inc.pane {
                let id = self.accept_id(pane);
                self.dnd_send(pane, id.as_deref(), "t=m:x=-1:y=-1:X=-1:Y=-1", "");
            }
        }
    }

    pub(super) fn dnd_drop(&mut self) {
        let Some(inc) = &self.dnd.incoming else { return };
        let (x, y) = (inc.offer.x, inc.offer.y);
        let Some(pane) = inc.pane else {
            if let Some(inc) = self.dnd.incoming.take() {
                inc.offer.destroy();
            }
            return;
        };
        let pos = self.dnd_position(pane, x, y);
        let Some(inc) = &mut self.dnd.incoming else { return };
        inc.dropped = true;
        let mimes = inc.mimes.join(" ");
        let id = self.accept_id(pane);
        self.dnd_send(pane, id.as_deref(), &format!("t=M:{pos}"), &mimes);
    }

    fn dnd_accept(&mut self, pane: u32, op: u32, mimes: &str) {
        let Some(inc) = self.dnd.incoming.as_mut().filter(|i| i.pane == Some(pane)) else { return };
        if inc.dropped {
            return;
        }
        inc.op = op;
        let action = to_action(op);
        inc.offer.set_actions(action, action);
        let mime = mimes.split(' ').find(|m| !m.is_empty()).map(String::from);
        inc.offer.accept_mime_type(inc.offer.serial, if op == 0 { None } else { mime.or_else(|| inc.mimes.first().cloned()) });
    }

    fn dnd_request(&mut self, pane: u32, idx: i64, k: &HashMap<char, String>) {
        let id = self.accept_id(pane);
        let fail = |app: &mut App, err: &str| app.dnd_send(pane, id.as_deref(), &format!("t=R:x={idx}"), err);
        if k.contains_key(&'y') || k.contains_key(&'Y') {
            return fail(self, "EUNKNOWN:remote file transfer is not supported");
        }
        let Some(inc) = self.dnd.incoming.as_ref().filter(|i| i.dropped && i.pane == Some(pane)) else {
            return fail(self, "EPERM:no drop has happened");
        };
        if self.dnd.outgoing.as_ref().is_some_and(|o| o.started() && o.pane == pane) {
            return fail(self, "EPERM:the drag started in this window");
        }
        let Some(mime) = usize::try_from(idx - 1).ok().and_then(|i| inc.mimes.get(i)).cloned() else {
            return fail(self, "ENOENT:no such MIME type");
        };
        let pipe = match inc.offer.receive(mime) {
            Ok(p) => p,
            Err(e) => return fail(self, &format!("EIO:{e}")),
        };
        let mut data = Vec::new();
        let _ = self.lh.insert_source(pipe, move |_, file, app: &mut App| {
            // SAFETY: the file is only read, never closed here.
            let file = unsafe { file.get_mut() };
            let mut reader = BufReader::new(file);
            match reader.fill_buf() {
                Ok([]) => {
                    let id = app.accept_id(pane);
                    app.dnd_send_data(pane, id.as_deref(), &format!("t=r:x={idx}"), &data);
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
                Err(e) => {
                    let id = app.accept_id(pane);
                    app.dnd_send(pane, id.as_deref(), &format!("t=R:x={idx}"), &format!("EIO:{e}"));
                    PostAction::Remove
                }
            }
        });
    }

    fn dnd_finish(&mut self, pane: u32, op: u32) {
        if self.dnd.incoming.as_ref().is_none_or(|i| i.pane != Some(pane)) {
            return;
        }
        let Some(inc) = self.dnd.incoming.take() else { return };
        if op != 0 && inc.op != 0 {
            let action = to_action(op);
            inc.offer.set_actions(action, action);
            inc.offer.finish();
        }
        inc.offer.destroy();
    }

    // Drags started by a program

    /// A left press at (x, y) in window `pane`.
    pub(super) fn dnd_press(&mut self, pane: u32, x: f64, y: f64, serial: u32) {
        if self.dnd.offering.contains_key(&pane) && !self.dnd.outgoing.as_ref().is_some_and(Outgoing::started) {
            self.dnd.gesture = Some(Gesture { pane, start: (x, y), serial, held: true, sent: false });
            self.dnd.outgoing = None;
        }
    }

    pub(super) fn dnd_release(&mut self) {
        if let Some(g) = &mut self.dnd.gesture {
            g.held = false;
        }
    }

    pub(super) fn dnd_pointer_motion(&mut self, x: f64, y: f64) {
        let Some(g) = &mut self.dnd.gesture else { return };
        if !g.held || g.sent || (x - g.start.0).hypot(y - g.start.1) < DRAG_DISTANCE {
            return;
        }
        g.sent = true;
        let (pane, (sx, sy)) = (g.pane, g.start);
        let (cx, cy) = self.cell_in(pane, sx, sy);
        let (px, py) = self.px_in(pane, sx, sy);
        let id = self.offer_id(pane);
        self.dnd_send(pane, id.as_deref(), &format!("t=o:x={cx}:y={cy}:X={px}:Y={py}"), "");
    }

    fn drag_error(&mut self, err: &str) {
        let pane = self.drag_pane();
        self.dnd.outgoing = None;
        if let Some(pane) = pane {
            let id = self.offer_id(pane);
            self.dnd_send(pane, id.as_deref(), "t=E", err);
        }
    }

    /// Sends to the program whose drag this is.
    fn send_to_dragger(&mut self, meta: &str) {
        if let Some(pane) = self.drag_pane() {
            let id = self.offer_id(pane);
            self.dnd_send(pane, id.as_deref(), meta, "");
        }
    }

    fn dnd_offer(&mut self, pane: u32, ops: u32, payload: &str, more: bool) {
        let fresh = self.dnd.outgoing.as_ref().is_none_or(|o| o.mimes_done);
        if fresh {
            self.dnd.outgoing = Some(Outgoing { pane, ops, ..Outgoing::default() });
        }
        let out = self.dnd.outgoing.as_mut().unwrap();
        out.mime_text.push_str(payload);
        if out.mime_text.len() > CHUNK * 16 {
            return self.drag_error("EFBIG:too many MIME types");
        }
        if more {
            return;
        }
        out.mimes = out.mime_text.split(' ').filter(|m| !m.is_empty()).map(String::from).collect();
        out.mimes_done = true;
        if !self.dnd.gesture.as_ref().is_some_and(|g| g.held && g.pane == pane) {
            self.drag_error("EPERM:the drag gesture has ended");
        }
    }

    fn dnd_present(&mut self, idx: i64, meta: ItemMeta, payload: &str, more: bool) {
        let Some(out) = &mut self.dnd.outgoing else { return };
        let total: usize = out.data.values().map(Vec::len).sum::<usize>() + out.receiving.values().map(|r| r.0.len()).sum::<usize>();
        if total + payload.len() > MAX_PRESENT {
            return self.drag_error("EFBIG:too much data");
        }
        let entry = out.receiving.entry(idx).or_insert_with(|| (String::new(), meta));
        entry.0.push_str(payload);
        if more || !payload.is_empty() {
            return;
        }
        let (b64, meta) = out.receiving.remove(&idx).unwrap_or_default();
        let Some(bytes) = base64_decode(b64.as_bytes()) else { return self.drag_error("EINVAL:bad base64") };
        if idx >= 0 {
            out.data.insert(idx, bytes);
            return;
        }
        let icon = match self.decode_icon(meta, bytes) {
            Ok(icon) => icon,
            Err(e) => return self.drag_error(&e),
        };
        if let Some(out) = &mut self.dnd.outgoing {
            out.icons.push(icon);
        }
    }

    fn decode_icon(&mut self, meta: ItemMeta, bytes: Vec<u8>) -> Result<Icon, String> {
        let (w, h) = (meta.width.max(0) as u32, meta.height.max(0) as u32);
        let icon = match meta.format {
            24 | 32 => {
                let bpp = if meta.format == 24 { 3 } else { 4 };
                if w == 0 || h == 0 || bytes.len() != (w * h) as usize * bpp {
                    return Err("EINVAL:image data does not match its size".into());
                }
                let mut rgba: Vec<u8> = if bpp == 3 { bytes.chunks_exact(3).flat_map(|p| [p[0], p[1], p[2], 255]).collect() } else { bytes };
                crate::image::premultiply(&mut rgba);
                Icon { width: w, height: h, rgba }
            }
            100 => {
                let img = crate::image::decode_png(std::io::Cursor::new(&bytes)).map_err(|e| format!("EINVAL:{e}"))?;
                Icon { width: img.width, height: img.height, rgba: img.data }
            }
            0 => {
                let scale = if w > 0 && h > 0 { w as f32 / h as f32 } else { 1.0 };
                self.text_icon(&String::from_utf8_lossy(&bytes), scale, meta.opacity.clamp(0, 1024) as u32)
            }
            _ => return Err("EINVAL:unknown image format".into()),
        };
        if icon.width > MAX_ICON || icon.height > MAX_ICON || icon.width == 0 || icon.height == 0 {
            return Err("EFBIG:image too large".into());
        }
        Ok(icon)
    }

    /// Renders text for a drag icon, at `scale` times the font size, on the
    /// background color at `opacity`/1024.
    fn text_icon(&mut self, text: &str, scale: f32, opacity: u32) -> Icon {
        let scale = scale.clamp(0.25, 8.0) / self.scale as f32;
        let m = self.fonts.metrics;
        let (cw, ch) = (m.cell_w as f32 * scale, m.cell_h as f32 * scale);
        let chars: Vec<(char, usize)> =
            text.chars().filter(|c| !c.is_control()).map(|c| (c, unicode_width::UnicodeWidthChar::width(c).unwrap_or(0))).collect();
        let cells: usize = chars.iter().map(|c| c.1).sum::<usize>().max(1);
        let (w, h) = (((cells as f32 * cw).ceil() as u32).clamp(1, MAX_ICON), (ch.ceil() as u32).clamp(1, MAX_ICON));
        let bg = self.pane().term.palette.bg;
        let fg = self.pane().term.palette.fg;
        let a = opacity * 255 / 1024;
        let px = [(bg.0 as u32 * a / 255) as u8, (bg.1 as u32 * a / 255) as u8, (bg.2 as u32 * a / 255) as u8, a as u8];
        let mut rgba: Vec<u8> = px.iter().copied().cycle().take((w * h * 4) as usize).collect();
        let baseline = m.baseline as f32 * scale;
        let mut pen = 0.0;
        for (c, width) in chars {
            if width == 0 {
                continue;
            }
            if let Some(g) = self.fonts.glyph(c, 0).and_then(|k| self.fonts.rasterize(k, width as u32, scale)) {
                let (ox, oy) = (pen as i32 + g.left, baseline as i32 - g.top);
                for gy in 0..g.height as i32 {
                    for gx in 0..g.width as i32 {
                        let (x, y) = (ox + gx, oy + gy);
                        if x < 0 || y < 0 || x >= w as i32 || y >= h as i32 {
                            continue;
                        }
                        let src = if g.color {
                            let i = ((gy * g.width as i32 + gx) * 4) as usize;
                            [g.data[i], g.data[i + 1], g.data[i + 2], g.data[i + 3]]
                        } else {
                            let cov = g.data[(gy * g.width as i32 + gx) as usize] as u32;
                            [(fg.0 as u32 * cov / 255) as u8, (fg.1 as u32 * cov / 255) as u8, (fg.2 as u32 * cov / 255) as u8, cov as u8]
                        };
                        let o = ((y * w as i32 + x) * 4) as usize;
                        let inv = 255 - src[3] as u32;
                        for i in 0..4 {
                            rgba[o + i] = (src[i] as u32 + rgba[o + i] as u32 * inv / 255).min(255) as u8;
                        }
                    }
                }
            }
            pen += width as f32 * cw;
        }
        Icon { width: w, height: h, rgba }
    }

    fn dnd_start(&mut self) {
        let Some(g) = self.dnd.gesture.as_ref().filter(|g| g.held) else {
            return self.drag_error("EPERM:the drag gesture has ended");
        };
        let serial = g.serial;
        let Some(out) = self.dnd.outgoing.as_ref().filter(|o| o.mimes_done && !o.started()) else {
            return self.drag_error("EINVAL:no drag offer");
        };
        let (mimes, ops) = (out.mimes.clone(), out.ops);
        if self.data_manager.is_none() || self.data_device.is_none() {
            return self.drag_error("EIO:no data device");
        }
        let icon = self.make_icon_surface(0);
        let (Some(manager), Some(device)) = (&self.data_manager, &self.data_device) else { return };
        let source = manager.create_drag_and_drop_source(&self.qh, mimes, to_action(if ops == 0 { 1 } else { ops }));
        source.start_drag(device, self.window.wl_surface(), icon.as_ref().map(|i| &i.0), serial);
        if let Some(out) = &mut self.dnd.outgoing {
            out.source = Some(source);
            out.icon_surface = icon;
        }
        if let Some(pane) = self.drag_pane() {
            let id = self.offer_id(pane);
            self.dnd_send(pane, id.as_deref(), "t=E", "OK");
        }
    }

    fn make_icon_surface(&mut self, idx: usize) -> Option<(WlSurface, SlotPool, Buffer)> {
        let out = self.dnd.outgoing.as_ref()?;
        let icon = out.icons.get(idx)?;
        let (w, h) = (icon.width as i32, icon.height as i32);
        let mut pool = SlotPool::new((w * h * 4) as usize, &self.shm).ok()?;
        let (buffer, canvas) = pool.create_buffer(w, h, w * 4, wl_shm::Format::Argb8888).ok()?;
        for (dst, src) in canvas.chunks_exact_mut(4).zip(icon.rgba.chunks_exact(4)) {
            dst.copy_from_slice(&[src[2], src[1], src[0], src[3]]);
        }
        let surface = match out.icon_surface.as_ref() {
            Some((s, _, _)) => s.clone(),
            None => self.compositor.create_surface(&self.qh),
        };
        buffer.attach_to(&surface).ok()?;
        surface.damage_buffer(0, 0, w, h);
        surface.commit();
        Some((surface, pool, buffer))
    }

    fn dnd_set_icon(&mut self, idx: i64) {
        if !self.dnd.outgoing.as_ref().is_some_and(Outgoing::started) {
            return;
        }
        let icon = usize::try_from(idx).ok().and_then(|i| self.make_icon_surface(i));
        if let Some(out) = &mut self.dnd.outgoing {
            match icon {
                Some(i) => out.icon_surface = Some(i),
                None => {
                    if let Some((s, _, _)) = &out.icon_surface {
                        s.attach(None, 0, 0);
                        s.commit();
                    }
                }
            }
        }
    }

    fn dnd_answer(&mut self, idx: i64, payload: &str, more: bool) {
        let Some(out) = &mut self.dnd.outgoing else { return };
        let entry = out.answers.entry(idx).or_default();
        entry.push_str(payload);
        if more || !payload.is_empty() {
            return;
        }
        let b64 = out.answers.remove(&idx).unwrap_or_default();
        let data = base64_decode(b64.as_bytes()).unwrap_or_default();
        for fd in out.waiting.remove(&idx).unwrap_or_default() {
            write_detached(fd, data.clone());
        }
        out.data.insert(idx, data);
    }

    fn is_drag_source(&self, source: &WlDataSource) -> bool {
        self.dnd.outgoing.as_ref().and_then(|o| o.source.as_ref()).is_some_and(|s| s.inner() == source)
    }

    /// A drop target wants data from our drag. Returns false if the source
    /// is not a drag.
    pub(super) fn drag_send(&mut self, source: &WlDataSource, mime: &str, fd: WritePipe) -> bool {
        if !self.is_drag_source(source) {
            return false;
        }
        let out = self.dnd.outgoing.as_mut().unwrap();
        let Some(idx) = out.mimes.iter().position(|m| m == mime).map(|i| i as i64) else { return true };
        if let Some(data) = out.data.get(&idx) {
            write_detached(fd, data.clone());
            return true;
        }
        let first = !out.waiting.contains_key(&idx);
        out.waiting.entry(idx).or_default().push(fd);
        if first {
            self.send_to_dragger(&format!("t=e:x=5:y={idx}"));
        }
        true
    }

    pub(super) fn drag_accepted(&mut self, source: &WlDataSource, mime: Option<String>) {
        if !self.is_drag_source(source) {
            return;
        }
        let idx = mime.and_then(|m| self.dnd.outgoing.as_ref()?.mimes.iter().position(|x| *x == m));
        if let Some(idx) = idx {
            self.send_to_dragger(&format!("t=e:x=1:y={idx}"));
        }
    }

    pub(super) fn drag_action(&mut self, source: &WlDataSource, action: DndAction) {
        if self.is_drag_source(source) {
            self.send_to_dragger(&format!("t=e:x=2:o={}", from_action(action)));
        }
    }

    pub(super) fn drag_dropped(&mut self, source: &WlDataSource) {
        if self.is_drag_source(source) {
            self.send_to_dragger("t=e:x=3");
        }
    }

    /// The drag ended; `cancelled` if nothing took it.
    pub(super) fn drag_ended(&mut self, source: &WlDataSource, cancelled: bool) -> bool {
        if !self.is_drag_source(source) {
            return false;
        }
        self.send_to_dragger(&format!("t=e:x=4:y={}", cancelled as u8));
        self.dnd.outgoing = None;
        self.dnd.gesture = None;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata() {
        let k = parse("t=m:x=3:y=-1:junk:ab=2");
        assert_eq!(k.get(&'t').map(String::as_str), Some("m"));
        assert_eq!(k.get(&'y').map(String::as_str), Some("-1"));
        assert_eq!(k.len(), 3);
        assert_eq!(from_action(to_action(3)), 3);
        assert_eq!(from_action(to_action(2)), 2);
    }
}
