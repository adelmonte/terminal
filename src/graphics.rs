//! The kitty graphics protocol: image storage, placements and the commands
//! that manage them.

use std::sync::atomic::{AtomicU64, Ordering};

use crate::term::base64_decode;

/// Stored image data beyond this evicts the least recently used images.
const QUOTA: usize = 320 << 20;
/// Largest transmission accepted, compressed or not.
const MAX_DATA: usize = 400 << 20;
const MAX_SIDE: u32 = 10_000;
/// Placements with a z-index below this draw under cell backgrounds.
pub const BELOW_BG: i32 = -1_073_741_824;
/// The unicode placeholder character.
pub const PLACEHOLDER: char = '\u{10EEEE}';

/// Serials identify image data across terminal resets, so the renderer
/// never mistakes a new image for an old texture.
static SERIAL: AtomicU64 = AtomicU64::new(1);

pub struct Image {
    pub serial: u64,
    pub id: u32,
    pub number: u32,
    pub width: u32,
    pub height: u32,
    /// Premultiplied RGBA, until the renderer takes it.
    pub data: Option<Vec<u8>>,
    used: u64,
}

#[derive(Clone, Debug)]
pub struct Placement {
    pub image: u64,
    pub id: u32,
    pub alt: bool,
    /// Stable line (see `Grid::dropped`) and column of the top left cell.
    pub line: u64,
    pub col: usize,
    /// Offset into the top left cell and drawn size, in cells.
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    /// Source rectangle in image pixels: x, y, width, height.
    pub src: [u32; 4],
    pub z: i32,
    /// Cells covered.
    pub cols: u32,
    pub rows: u32,
    /// Shown only through placeholder cells.
    pub virt: bool,
}

/// Where the command runs.
pub struct Ctx {
    /// Stable line and column of the cursor.
    pub line: u64,
    pub col: usize,
    /// Stable line of the top screen row.
    pub top: u64,
    pub rows: usize,
    pub cell: (u32, u32),
    pub alt: bool,
}

#[derive(Default, Debug, PartialEq)]
pub struct Outcome {
    pub reply: Option<String>,
    /// Columns and rows the cursor moves past a new placement.
    pub advance: Option<(u32, u32)>,
}

#[derive(Clone, Debug, Default)]
struct Cmd {
    action: u8,
    delete: u8,
    medium: u8,
    compression: u8,
    format: u32,
    more: bool,
    quiet: u8,
    id: u32,
    number: u32,
    placement: u32,
    width: u32,
    height: u32,
    size: usize,
    offset: usize,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    x_off: u32,
    y_off: u32,
    cols: u32,
    rows: u32,
    z: i32,
    no_move: bool,
    virt: bool,
    /// Relative placement: parent image and placement, offset in cells.
    parent: u32,
    parent_placement: u32,
    h_off: i32,
    v_off: i32,
    /// Feature query: the action asked about, and the keys given.
    feature: u8,
    keys: Vec<(u8, String)>,
    /// Only `m` and `q` were given: the next chunk of a transmission.
    chunk: bool,
}

fn parse(control: &[u8]) -> Cmd {
    let mut c = Cmd { action: b't', delete: b'a', medium: b'd', format: 32, chunk: true, ..Cmd::default() };
    for kv in control.split(|&b| b == b',') {
        let Some(eq) = kv.iter().position(|&b| b == b'=') else { continue };
        let (k, v) = (&kv[..eq], &kv[eq + 1..]);
        let [k] = k else { continue };
        let s = std::str::from_utf8(v).unwrap_or("");
        let num = || s.parse::<u64>().map_or(0, |n| n.min(u32::MAX as u64) as u32);
        let ch = v.first().copied().unwrap_or(0);
        if !matches!(k, b'm' | b'q') {
            c.chunk = false;
        }
        c.keys.push((*k, s.to_string()));
        match k {
            b'a' => c.action = ch,
            b'd' => c.delete = ch,
            b't' => c.medium = ch,
            b'o' => c.compression = ch,
            b'f' => c.format = num(),
            b'm' => c.more = num() == 1,
            b'q' => c.quiet = num() as u8,
            b'i' => c.id = num(),
            b'I' => c.number = num(),
            b'p' => c.placement = num(),
            b's' => c.width = num(),
            b'v' => c.height = num(),
            b'S' => c.size = num() as usize,
            b'O' => c.offset = num() as usize,
            b'x' => c.x = num(),
            b'y' => c.y = num(),
            b'w' => c.w = num(),
            b'h' => c.h = num(),
            b'X' => c.x_off = num(),
            b'Y' => c.y_off = num(),
            b'c' => c.cols = num(),
            b'r' => c.rows = num(),
            b'z' => c.z = s.parse().unwrap_or(0),
            b'C' => c.no_move = num() == 1,
            b'U' => c.virt = num() == 1,
            b'P' => c.parent = num(),
            b'Q' => c.parent_placement = num(),
            b'H' => c.h_off = s.parse().unwrap_or(0),
            b'V' => c.v_off = s.parse().unwrap_or(0),
            b'e' => c.feature = ch,
            _ => {}
        }
    }
    c
}

struct Loading {
    cmd: Cmd,
    data: Vec<u8>,
    error: Option<String>,
}

#[derive(Default)]
pub struct Graphics {
    pub images: Vec<Image>,
    pub placements: Vec<Placement>,
    loading: Option<Loading>,
    clock: u64,
    rng: u64,
    /// Something to draw changed.
    pub changed: bool,
}

type Decoded = (u32, u32, Vec<u8>);

impl Graphics {
    pub fn image(&self, serial: u64) -> Option<&Image> {
        self.images.iter().find(|i| i.serial == serial)
    }

    fn by_id(&self, id: u32) -> Option<&Image> {
        self.images.iter().rev().find(|i| i.id == id)
    }

    /// The newest image with this number.
    fn by_number(&self, number: u32) -> Option<&Image> {
        self.images.iter().rev().find(|i| i.number == number)
    }

    /// The image and virtual placement a placeholder cell refers to.
    pub fn virtual_placement(&self, id: u32, placement: u32) -> Option<(&Image, &Placement)> {
        let img = self.by_id(id)?;
        let p = self
            .placements
            .iter()
            .rev()
            .find(|p| p.virt && p.image == img.serial && (placement == 0 || p.id == placement))?;
        Some((img, p))
    }

    /// Handles one graphics command (the APC body after `G`).
    pub fn command(&mut self, body: &[u8], ctx: &Ctx) -> Outcome {
        let (control, payload) = match body.iter().position(|&b| b == b';') {
            Some(i) => (&body[..i], &body[i + 1..]),
            None => (body, &[][..]),
        };
        let cmd = parse(control);
        if let Some(load) = &mut self.loading {
            if cmd.chunk {
                if load.error.is_none() {
                    match base64_decode(payload) {
                        Some(b) if load.data.len() + b.len() <= MAX_DATA => load.data.extend_from_slice(&b),
                        Some(_) => load.error = Some("EFBIG:image data too large".into()),
                        None => load.error = Some("EINVAL:bad base64".into()),
                    }
                }
                if cmd.more {
                    return Outcome::default();
                }
                let mut load = self.loading.take().unwrap();
                // The last chunk may change the quiet level.
                if control.contains(&b'q') {
                    load.cmd.quiet = cmd.quiet;
                }
                let data = match load.error {
                    Some(e) => Err(e),
                    None => Ok(load.data),
                };
                return self.transmitted(load.cmd, data, ctx);
            }
            self.loading = None;
        }
        match cmd.action {
            b't' | b'T' | b'q' => {
                let data = base64_decode(payload).ok_or_else(|| "EINVAL:bad base64".to_string());
                if cmd.more && cmd.medium == b'd' {
                    let (data, error) = match data {
                        Ok(d) => (d, None),
                        Err(e) => (Vec::new(), Some(e)),
                    };
                    self.loading = Some(Loading { cmd, data, error });
                    return Outcome::default();
                }
                self.transmitted(cmd, data, ctx)
            }
            b'p' => {
                let found = if cmd.id != 0 {
                    self.by_id(cmd.id)
                } else if cmd.number != 0 {
                    self.by_number(cmd.number)
                } else {
                    None
                };
                let Some(img) = found else {
                    return Outcome { reply: reply(&cmd, cmd.id, Err("ENOENT:no such image".into())), advance: None };
                };
                let (serial, id) = (img.serial, img.id);
                self.put(serial, &cmd, ctx, id)
            }
            b'd' => {
                self.delete(&cmd, ctx);
                Outcome::default()
            }
            // Animation and composition are not supported.
            _ => Outcome { reply: reply(&cmd, cmd.id, Err("EINVAL:unsupported action".into())), advance: None },
        }
    }

    fn transmitted(&mut self, cmd: Cmd, data: Result<Vec<u8>, String>, ctx: &Ctx) -> Outcome {
        if cmd.action == b'q' && cmd.feature != 0 {
            return Outcome { reply: feature_reply(&cmd), advance: None };
        }
        let decoded = data.and_then(|d| decode(&cmd, d));
        if cmd.action == b'q' {
            return Outcome { reply: reply(&cmd, cmd.id, decoded.map(|_| ())), advance: None };
        }
        let (width, height, rgba) = match decoded {
            Ok(v) => v,
            Err(e) => return Outcome { reply: reply(&cmd, cmd.id, Err(e)), advance: None },
        };
        let mut id = cmd.id;
        if id == 0 && cmd.number != 0 {
            id = self.fresh_id();
        }
        if id != 0 {
            self.remove_images(|img| img.id == id);
        }
        self.clock += 1;
        let serial = SERIAL.fetch_add(1, Ordering::Relaxed);
        self.images.push(Image { serial, id, number: cmd.number, width, height, data: Some(rgba), used: self.clock });
        self.enforce_quota();
        self.changed = true;
        if cmd.action == b'T' {
            return self.put(serial, &cmd, ctx, id);
        }
        Outcome { reply: reply(&cmd, id, Ok(())), advance: None }
    }

    fn fresh_id(&mut self) -> u32 {
        if self.rng == 0 {
            let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(1, |d| d.as_nanos() as u64);
            self.rng = t | 1;
        }
        loop {
            self.rng ^= self.rng << 13;
            self.rng ^= self.rng >> 7;
            self.rng ^= self.rng << 17;
            let id = (self.rng >> 32) as u32;
            if id != 0 && self.by_id(id).is_none() {
                return id;
            }
        }
    }

    fn put(&mut self, serial: u64, cmd: &Cmd, ctx: &Ctx, id: u32) -> Outcome {
        let Some(img) = self.images.iter_mut().find(|i| i.serial == serial) else { return Outcome::default() };
        self.clock += 1;
        img.used = self.clock;
        let (iw, ih) = (img.width, img.height);
        let sx = cmd.x.min(iw);
        let sy = cmd.y.min(ih);
        let sw = if cmd.w == 0 { iw - sx } else { cmd.w.min(iw - sx) };
        let sh = if cmd.h == 0 { ih - sy } else { cmd.h.min(ih - sy) };
        if sw == 0 || sh == 0 {
            return Outcome { reply: reply(cmd, id, Err("EINVAL:empty source rectangle".into())), advance: None };
        }
        let (cw, ch) = (ctx.cell.0.max(1) as f32, ctx.cell.1.max(1) as f32);
        // With both columns and rows the image is letterboxed in them.
        let mut boxed = None;
        let (w_px, h_px) = match (cmd.cols, cmd.rows) {
            (0, 0) => (sw as f32, sh as f32),
            (c, 0) => (c as f32 * cw, c as f32 * cw * sh as f32 / sw as f32),
            (0, r) => (r as f32 * ch * sw as f32 / sh as f32, r as f32 * ch),
            (c, r) => {
                let (bw, bh) = (c as f32 * cw, r as f32 * ch);
                let f = (bw / sw as f32).min(bh / sh as f32);
                let (w, h) = (sw as f32 * f, sh as f32 * f);
                boxed = Some(((bw - w) / 2.0 / cw, (bh - h) / 2.0 / ch, c, r));
                (w, h)
            }
        };
        let (mut line, mut col) = (ctx.line, ctx.col);
        if cmd.parent != 0 && !cmd.virt {
            let parent = self.by_id(cmd.parent).map(|i| i.serial);
            let anchor = self.placements.iter().rev().find(|p| {
                Some(p.image) == parent && !p.virt && (cmd.parent_placement == 0 || p.id == cmd.parent_placement)
            });
            let Some(a) = anchor else {
                return Outcome { reply: reply(cmd, id, Err("ENOPARENT:no such parent placement".into())), advance: None };
            };
            line = (a.line as i64 + cmd.v_off as i64).max(0) as u64;
            col = (a.col as i64 + cmd.h_off as i64).max(0) as usize;
        }
        let mut p = Placement {
            image: serial,
            id: cmd.placement,
            alt: ctx.alt,
            line,
            col,
            x: 0.0,
            y: 0.0,
            w: w_px / cw,
            h: h_px / ch,
            src: [sx, sy, sw, sh],
            z: cmd.z,
            cols: 0,
            rows: 0,
            virt: cmd.virt,
        };
        if cmd.virt {
            p.cols = if cmd.cols > 0 { cmd.cols } else { p.w.ceil().max(1.0) as u32 };
            p.rows = if cmd.rows > 0 { cmd.rows } else { p.h.ceil().max(1.0) as u32 };
        } else {
            p.x = (cmd.x_off as f32).min(cw - 1.0) / cw;
            p.y = (cmd.y_off as f32).min(ch - 1.0) / ch;
            p.cols = (p.x + p.w).ceil().max(1.0) as u32;
            p.rows = (p.y + p.h).ceil().max(1.0) as u32;
            if let Some((bx, by, c, r)) = boxed {
                p.x += bx;
                p.y += by;
                p.cols = c;
                p.rows = r;
            }
        }
        let advance = (!cmd.virt && !cmd.no_move && cmd.parent == 0).then_some((p.cols, p.rows));
        if cmd.placement != 0 {
            self.placements.retain(|q| !(q.image == serial && q.id == cmd.placement));
        }
        self.placements.push(p);
        self.changed = true;
        Outcome { reply: reply(cmd, id, Ok(())), advance }
    }

    fn delete(&mut self, cmd: &Cmd, ctx: &Ctx) {
        let free = cmd.delete.is_ascii_uppercase();
        let screen = ctx.top..ctx.top + ctx.rows as u64;
        let at = |line: u64, col: usize| {
            move |p: &Placement| {
                !p.virt && p.alt == ctx.alt && (p.line..p.line + p.rows as u64).contains(&line) && (p.col..p.col + p.cols as usize).contains(&col)
            }
        };
        let cell_line = ctx.top + cmd.y.saturating_sub(1) as u64;
        let cell_col = cmd.x.saturating_sub(1) as usize;
        let mut images: Vec<u64> = Vec::new();
        let ids = |f: &dyn Fn(&Image) -> bool| -> Vec<u64> { self.images.iter().filter(|i| f(i)).map(|i| i.serial).collect() };
        let pred: Box<dyn Fn(&Placement) -> bool> = match cmd.delete.to_ascii_lowercase() {
            b'a' => Box::new(|p: &Placement| {
                !p.virt && p.alt == ctx.alt && p.line < screen.end && p.line + p.rows as u64 > screen.start
            }),
            b'i' => {
                images = ids(&|i| i.id == cmd.id && cmd.id != 0);
                let set = images.clone();
                Box::new(move |p: &Placement| set.contains(&p.image) && (cmd.placement == 0 || p.id == cmd.placement))
            }
            b'n' => {
                images = self.by_number(cmd.number).filter(|_| cmd.number != 0).map(|i| vec![i.serial]).unwrap_or_default();
                let set = images.clone();
                Box::new(move |p: &Placement| set.contains(&p.image) && (cmd.placement == 0 || p.id == cmd.placement))
            }
            b'r' => {
                images = ids(&|i| i.id != 0 && (cmd.x..=cmd.y).contains(&i.id));
                let set = images.clone();
                Box::new(move |p: &Placement| set.contains(&p.image))
            }
            b'c' => Box::new(at(ctx.line, ctx.col)),
            b'p' => Box::new(at(cell_line, cell_col)),
            b'q' => {
                let hit = at(cell_line, cell_col);
                Box::new(move |p: &Placement| hit(p) && p.z == cmd.z)
            }
            b'x' => Box::new(move |p: &Placement| {
                !p.virt && p.alt == ctx.alt && (p.col..p.col + p.cols as usize).contains(&cell_col)
            }),
            b'y' => Box::new(move |p: &Placement| {
                !p.virt && p.alt == ctx.alt && (p.line..p.line + p.rows as u64).contains(&cell_line)
            }),
            b'z' => Box::new(|p: &Placement| !p.virt && p.alt == ctx.alt && p.z == cmd.z),
            _ => return,
        };
        let mut touched: Vec<u64> = images;
        self.placements.retain(|p| {
            if pred(p) {
                touched.push(p.image);
                false
            } else {
                true
            }
        });
        drop(pred);
        let placed: Vec<u64> = self.placements.iter().map(|p| p.image).collect();
        if free {
            self.images.retain(|i| !touched.contains(&i.serial) || placed.contains(&i.serial));
        }
        // Images nothing can refer to again go once their last placement does.
        self.images.retain(|i| i.id != 0 || i.number != 0 || placed.contains(&i.serial));
        self.changed = true;
    }

    fn remove_images(&mut self, f: impl Fn(&Image) -> bool) {
        let gone: Vec<u64> = self.images.iter().filter(|i| f(i)).map(|i| i.serial).collect();
        if gone.is_empty() {
            return;
        }
        self.images.retain(|i| !gone.contains(&i.serial));
        self.placements.retain(|p| !gone.contains(&p.image));
        self.changed = true;
    }

    fn enforce_quota(&mut self) {
        loop {
            let total: usize = self.images.iter().map(|i| i.width as usize * i.height as usize * 4).sum();
            if total <= QUOTA || self.images.len() <= 1 {
                return;
            }
            let newest = self.images.iter().map(|i| i.serial).max();
            let unplaced = self
                .images
                .iter()
                .filter(|i| Some(i.serial) != newest && !self.placements.iter().any(|p| p.image == i.serial))
                .min_by_key(|i| i.used);
            let victim = unplaced
                .or_else(|| self.images.iter().filter(|i| Some(i.serial) != newest).min_by_key(|i| i.used))
                .map(|i| i.serial);
            match victim {
                Some(s) => self.remove_images(|i| i.serial == s),
                None => return,
            }
        }
    }

    /// Rows `top..=bottom` (stable lines) of a screen moved up by `n` (down
    /// if negative); placements in them move along, or go if pushed out.
    pub fn scroll(&mut self, alt: bool, top: u64, bottom: u64, n: i64) {
        let before = self.placements.len();
        let mut moved = false;
        self.placements.retain_mut(|p| {
            if p.virt || p.alt != alt || p.line < top || p.line > bottom {
                return true;
            }
            moved = true;
            let line = p.line as i64 - n;
            if line < top as i64 || line > bottom as i64 {
                return false;
            }
            p.line = line as u64;
            true
        });
        if moved || before != self.placements.len() {
            self.changed = true;
        }
    }

    /// Drops placements wholly above `first` (scrolled out of the history).
    pub fn trim(&mut self, alt: bool, first: u64) {
        let before = self.placements.len();
        self.placements.retain(|p| p.virt || p.alt != alt || p.line + p.rows as u64 > first);
        if before != self.placements.len() {
            self.changed = true;
        }
    }

    /// Moves every placement on a screen by `delta` lines (after a reflow).
    pub fn shift(&mut self, alt: bool, delta: i64) {
        if delta == 0 {
            return;
        }
        self.placements.retain_mut(|p| {
            if p.virt || p.alt != alt {
                return true;
            }
            let line = p.line as i64 + delta;
            if line + (p.rows as i64) <= 0 {
                return false;
            }
            p.line = line.max(0) as u64;
            true
        });
        self.changed = true;
    }

    /// Removes the placements on a screen, starting at stable line `from`.
    pub fn clear(&mut self, alt: bool, from: u64) {
        let before = self.placements.len();
        self.placements.retain(|p| p.virt || p.alt != alt || p.line + (p.rows as u64) <= from);
        if before != self.placements.len() {
            self.changed = true;
        }
    }
}

fn reply(cmd: &Cmd, id: u32, result: Result<(), String>) -> Option<String> {
    if id == 0 && cmd.number == 0 {
        return None;
    }
    match &result {
        Ok(()) if cmd.quiet >= 1 => return None,
        Err(_) if cmd.quiet >= 2 => return None,
        _ => {}
    }
    let mut s = format!("\x1b_Gi={id}");
    if cmd.number != 0 {
        s.push_str(&format!(",I={}", cmd.number));
    }
    if cmd.placement != 0 {
        s.push_str(&format!(",p={}", cmd.placement));
    }
    s.push(';');
    match result {
        Ok(()) => s.push_str("OK"),
        Err(e) => s.push_str(&e),
    }
    s.push_str("\x1b\\");
    Some(s)
}

/// Answers a feature query (`a=q` with `e`): the action, if supported,
/// and each given key that is supported with that value.
fn feature_reply(cmd: &Cmd) -> Option<String> {
    let supported: &[u8] = match cmd.feature {
        b't' | b'T' | b'p' => b"ftosvSOiIpmqxywhXYcrCUzPQHV",
        b'd' => b"diIpxyzq",
        b'q' => b"ftosvSOiIq",
        _ => b"",
    };
    if cmd.id == 0 && cmd.number == 0 || cmd.quiet >= 1 {
        return None;
    }
    let mut s = format!("\x1b_Gi={}", cmd.id);
    if cmd.number != 0 {
        s.push_str(&format!(",I={}", cmd.number));
    }
    if !supported.is_empty() {
        s.push_str(&format!(",e={}", cmd.feature as char));
        for (k, v) in &cmd.keys {
            let default = v.is_empty() || v == "0";
            if !matches!(k, b'a' | b'e' | b'i' | b'I' | b'q') && !default && supported.contains(k) {
                s.push_str(&format!(",{}={v}", *k as char));
            }
        }
    }
    s.push_str(";OK\x1b\\");
    Some(s)
}

fn decode(cmd: &Cmd, data: Vec<u8>) -> Result<Decoded, String> {
    let data = match cmd.medium {
        b'd' => data,
        b'f' | b't' | b's' => read_medium(cmd, &data)?,
        _ => return Err("EINVAL:unknown transmission medium".into()),
    };
    let data = match cmd.compression {
        0 => data,
        b'z' => miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(&data, MAX_DATA)
            .map_err(|_| "EINVAL:zlib decompression failed".to_string())?,
        _ => return Err("EINVAL:unknown compression".into()),
    };
    match cmd.format {
        100 => {
            let img = crate::image::decode_png(std::io::Cursor::new(&data)).map_err(|e| format!("EBADPNG:{e}"))?;
            if img.width > MAX_SIDE || img.height > MAX_SIDE {
                return Err("EFBIG:image too large".into());
            }
            Ok((img.width, img.height, img.data))
        }
        24 | 32 => {
            let (w, h) = (cmd.width, cmd.height);
            if w == 0 || h == 0 {
                return Err("EINVAL:image width and height are required".into());
            }
            if w > MAX_SIDE || h > MAX_SIDE {
                return Err("EFBIG:image too large".into());
            }
            let bpp = if cmd.format == 24 { 3 } else { 4 };
            let need = w as usize * h as usize * bpp;
            if data.len() < need {
                return Err(format!("ENODATA:insufficient image data: {} < {need}", data.len()));
            }
            let mut rgba = if bpp == 3 {
                data[..need].chunks_exact(3).flat_map(|p| [p[0], p[1], p[2], 255]).collect()
            } else {
                let mut d = data;
                d.truncate(need);
                d
            };
            crate::image::premultiply(&mut rgba);
            Ok((w, h, rgba))
        }
        _ => Err("EINVAL:unknown format".into()),
    }
}

fn read_medium(cmd: &Cmd, payload: &[u8]) -> Result<Vec<u8>, String> {
    use std::io::{Read, Seek, SeekFrom};
    let name = std::str::from_utf8(payload).map_err(|_| "EINVAL:bad file name".to_string())?;
    let path = match cmd.medium {
        b's' => {
            let n = name.trim_start_matches('/');
            if n.is_empty() || n.contains('/') {
                return Err("EINVAL:bad shared memory name".into());
            }
            std::path::PathBuf::from("/dev/shm").join(n)
        }
        _ => std::path::PathBuf::from(name),
    };
    if cmd.medium == b'f' && ["/proc/", "/sys/", "/dev/"].iter().any(|p| path.starts_with(p)) {
        return Err("EPERM:refusing to read from a device or kernel file".into());
    }
    if cmd.medium == b't' {
        let tmp = std::env::var_os("TMPDIR").map(std::path::PathBuf::from);
        let in_tmp = path.starts_with("/tmp") || path.starts_with("/dev/shm") || tmp.is_some_and(|t| path.starts_with(t));
        if !in_tmp || !name.contains("tty-graphics-protocol") {
            return Err("EPERM:not a temporary file".into());
        }
    }
    let result = (|| {
        let mut f = std::fs::File::open(&path).map_err(|e| format!("EBADF:{e}"))?;
        if !f.metadata().map_err(|e| format!("EBADF:{e}"))?.is_file() {
            return Err("EBADF:not a regular file".to_string());
        }
        f.seek(SeekFrom::Start(cmd.offset as u64)).map_err(|e| format!("EBADF:{e}"))?;
        let mut data = Vec::new();
        let limit = if cmd.size > 0 { cmd.size.min(MAX_DATA) } else { MAX_DATA } as u64;
        f.take(limit).read_to_end(&mut data).map_err(|e| format!("EBADF:{e}"))?;
        Ok(data)
    })();
    if matches!(cmd.medium, b't' | b's') {
        let _ = std::fs::remove_file(&path);
    }
    result
}

/// Combining marks that number placeholder rows and columns, in order.
const DIACRITICS: [u32; 297] = [
    0x305, 0x30D, 0x30E, 0x310, 0x312, 0x33D, 0x33E, 0x33F, 0x346, 0x34A, 0x34B, 0x34C, 0x350, 0x351,
    0x352, 0x357, 0x35B, 0x363, 0x364, 0x365, 0x366, 0x367, 0x368, 0x369, 0x36A, 0x36B, 0x36C, 0x36D,
    0x36E, 0x36F, 0x483, 0x484, 0x485, 0x486, 0x487, 0x592, 0x593, 0x594, 0x595, 0x597, 0x598, 0x599,
    0x59C, 0x59D, 0x59E, 0x59F, 0x5A0, 0x5A1, 0x5A8, 0x5A9, 0x5AB, 0x5AC, 0x5AF, 0x5C4, 0x610, 0x611,
    0x612, 0x613, 0x614, 0x615, 0x616, 0x617, 0x657, 0x658, 0x659, 0x65A, 0x65B, 0x65D, 0x65E, 0x6D6,
    0x6D7, 0x6D8, 0x6D9, 0x6DA, 0x6DB, 0x6DC, 0x6DF, 0x6E0, 0x6E1, 0x6E2, 0x6E4, 0x6E7, 0x6E8, 0x6EB,
    0x6EC, 0x730, 0x732, 0x733, 0x735, 0x736, 0x73A, 0x73D, 0x73F, 0x740, 0x741, 0x743, 0x745, 0x747,
    0x749, 0x74A, 0x7EB, 0x7EC, 0x7ED, 0x7EE, 0x7EF, 0x7F0, 0x7F1, 0x7F3, 0x816, 0x817, 0x818, 0x819,
    0x81B, 0x81C, 0x81D, 0x81E, 0x81F, 0x820, 0x821, 0x822, 0x823, 0x825, 0x826, 0x827, 0x829, 0x82A,
    0x82B, 0x82C, 0x82D, 0x951, 0x953, 0x954, 0xF82, 0xF83, 0xF86, 0xF87, 0x135D, 0x135E, 0x135F,
    0x17DD, 0x193A, 0x1A17, 0x1A75, 0x1A76, 0x1A77, 0x1A78, 0x1A79, 0x1A7A, 0x1A7B, 0x1A7C, 0x1B6B,
    0x1B6D, 0x1B6E, 0x1B6F, 0x1B70, 0x1B71, 0x1B72, 0x1B73, 0x1CD0, 0x1CD1, 0x1CD2, 0x1CDA, 0x1CDB,
    0x1CE0, 0x1DC0, 0x1DC1, 0x1DC3, 0x1DC4, 0x1DC5, 0x1DC6, 0x1DC7, 0x1DC8, 0x1DC9, 0x1DCB, 0x1DCC,
    0x1DD1, 0x1DD2, 0x1DD3, 0x1DD4, 0x1DD5, 0x1DD6, 0x1DD7, 0x1DD8, 0x1DD9, 0x1DDA, 0x1DDB, 0x1DDC,
    0x1DDD, 0x1DDE, 0x1DDF, 0x1DE0, 0x1DE1, 0x1DE2, 0x1DE3, 0x1DE4, 0x1DE5, 0x1DE6, 0x1DFE, 0x20D0,
    0x20D1, 0x20D4, 0x20D5, 0x20D6, 0x20D7, 0x20DB, 0x20DC, 0x20E1, 0x20E7, 0x20E9, 0x20F0, 0x2CEF,
    0x2CF0, 0x2CF1, 0x2DE0, 0x2DE1, 0x2DE2, 0x2DE3, 0x2DE4, 0x2DE5, 0x2DE6, 0x2DE7, 0x2DE8, 0x2DE9,
    0x2DEA, 0x2DEB, 0x2DEC, 0x2DED, 0x2DEE, 0x2DEF, 0x2DF0, 0x2DF1, 0x2DF2, 0x2DF3, 0x2DF4, 0x2DF5,
    0x2DF6, 0x2DF7, 0x2DF8, 0x2DF9, 0x2DFA, 0x2DFB, 0x2DFC, 0x2DFD, 0x2DFE, 0x2DFF, 0xA66F, 0xA67C,
    0xA67D, 0xA6F0, 0xA6F1, 0xA8E0, 0xA8E1, 0xA8E2, 0xA8E3, 0xA8E4, 0xA8E5, 0xA8E6, 0xA8E7, 0xA8E8,
    0xA8E9, 0xA8EA, 0xA8EB, 0xA8EC, 0xA8ED, 0xA8EE, 0xA8EF, 0xA8F0, 0xA8F1, 0xAAB0, 0xAAB2, 0xAAB3,
    0xAAB7, 0xAAB8, 0xAABE, 0xAABF, 0xAAC1, 0xFE20, 0xFE21, 0xFE22, 0xFE23, 0xFE24, 0xFE25, 0xFE26,
    0x10A0F, 0x10A38, 0x1D185, 0x1D186, 0x1D187, 0x1D188, 0x1D189, 0x1D1AA, 0x1D1AB, 0x1D1AC, 0x1D1AD,
    0x1D242, 0x1D243, 0x1D244
];

/// The row/column number a placeholder diacritic stands for.
pub fn diacritic_index(c: char) -> Option<u32> {
    DIACRITICS.binary_search(&(c as u32)).ok().map(|i| i as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> Ctx {
        Ctx { line: 0, col: 0, top: 0, rows: 24, cell: (10, 20), alt: false }
    }

    fn b64(data: &[u8]) -> String {
        const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut s = String::new();
        for chunk in data.chunks(3) {
            let n = chunk.iter().enumerate().fold(0u32, |acc, (i, &b)| acc | (b as u32) << (16 - 8 * i));
            for i in 0..4 {
                if i <= chunk.len() {
                    s.push(T[(n >> (18 - 6 * i) & 63) as usize] as char);
                } else {
                    s.push('=');
                }
            }
        }
        s
    }

    fn run(g: &mut Graphics, s: &str) -> Outcome {
        g.command(s.as_bytes(), &ctx())
    }

    #[test]
    fn query_replies_ok() {
        let mut g = Graphics::default();
        let out = run(&mut g, &format!("i=31,s=1,v=1,a=q,t=d,f=24;{}", b64(&[0, 0, 0])));
        assert_eq!(out.reply.as_deref(), Some("\x1b_Gi=31;OK\x1b\\"));
        assert!(g.images.is_empty());
    }

    #[test]
    fn chunked_transmit_and_display() {
        let mut g = Graphics::default();
        let px = [255u8; 2 * 2 * 4];
        let data = b64(&px);
        let (a, b) = data.split_at(8);
        assert_eq!(run(&mut g, &format!("a=T,f=32,s=2,v=2,i=7,m=1;{a}")), Outcome::default());
        let out = run(&mut g, &format!("m=0;{b}"));
        assert_eq!(out.reply.as_deref(), Some("\x1b_Gi=7;OK\x1b\\"));
        assert_eq!(out.advance, Some((1, 1)));
        assert_eq!(g.images.len(), 1);
        assert_eq!(g.placements.len(), 1);
    }

    #[test]
    fn compressed_rgba() {
        let mut g = Graphics::default();
        let px = vec![128u8; 4 * 3 * 4];
        let z = miniz_oxide::deflate::compress_to_vec_zlib(&px, 6);
        let out = run(&mut g, &format!("a=t,f=32,o=z,s=4,v=3,i=1,q=1;{}", b64(&z)));
        assert_eq!(out.reply, None);
        assert_eq!((g.images[0].width, g.images[0].height), (4, 3));
    }

    #[test]
    fn errors_and_quiet() {
        let mut g = Graphics::default();
        let out = run(&mut g, "a=p,i=99");
        assert!(out.reply.unwrap().starts_with("\x1b_Gi=99;ENOENT"));
        assert_eq!(run(&mut g, "a=p,i=99,q=2").reply, None);
        assert!(run(&mut g, &format!("a=t,f=24,s=2,v=2,i=3;{}", b64(&[0; 3]))).reply.unwrap().starts_with("\x1b_Gi=3;ENODATA"));
    }

    #[test]
    fn number_gets_fresh_id() {
        let mut g = Graphics::default();
        let out = run(&mut g, &format!("a=t,f=24,s=1,v=1,I=5;{}", b64(&[1, 2, 3])));
        let r = out.reply.unwrap();
        assert!(r.contains(",I=5;OK"));
        assert_ne!(g.images[0].id, 0);
    }

    #[test]
    fn placement_size_and_replace() {
        let mut g = Graphics::default();
        run(&mut g, &format!("a=t,f=24,s=40,v=20,i=1;{}", b64(&[0; 40 * 20 * 3])));
        let out = run(&mut g, "a=p,i=1,p=1,c=3");
        assert_eq!(out.advance, Some((3, 1)));
        let p = &g.placements[0];
        assert_eq!((p.w, p.h), (3.0, 0.75));
        run(&mut g, "a=p,i=1,p=1,c=2,r=2,C=1");
        assert_eq!(g.placements.len(), 1);
        let p = &g.placements[0];
        assert_eq!((p.cols, p.rows), (2, 2));
        // 40x20 pixels letterboxed in 20x40: full width, centered vertically.
        assert_eq!((p.w, p.h, p.x, p.y), (2.0, 0.5, 0.0, 0.75));
        run(&mut g, "a=p,i=1,p=2");
        assert_eq!(g.placements.len(), 2);
    }

    #[test]
    fn deletes() {
        let mut g = Graphics::default();
        run(&mut g, &format!("a=t,f=24,s=10,v=20,i=1;{}", b64(&[0; 10 * 20 * 3])));
        run(&mut g, "a=p,i=1,p=1,z=-2");
        run(&mut g, "a=p,i=1,p=2,z=0");
        g.command(b"a=d,d=q,x=1,y=1,z=0", &ctx());
        assert_eq!(g.placements.len(), 1);
        assert_eq!(g.placements[0].z, -2);
        g.command(b"a=d,d=i,i=1", &ctx());
        assert!(g.placements.is_empty());
        assert_eq!(g.images.len(), 1);
        g.command(b"a=d,d=I,i=1", &ctx());
        assert!(g.images.is_empty());
    }

    #[test]
    fn anonymous_images_go_with_their_placements() {
        let mut g = Graphics::default();
        run(&mut g, &format!("a=T,f=24,s=1,v=1;{}", b64(&[1, 2, 3])));
        assert_eq!(g.images.len(), 1);
        g.command(b"a=d", &ctx());
        assert!(g.images.is_empty());
    }

    #[test]
    fn virtual_placement() {
        let mut g = Graphics::default();
        let out = run(&mut g, &format!("a=T,U=1,f=24,s=20,v=40,i=9,c=4,r=2;{}", b64(&[0; 20 * 40 * 3])));
        assert_eq!(out.advance, None);
        let (img, p) = g.virtual_placement(9, 0).unwrap();
        assert_eq!((img.id, p.cols, p.rows), (9, 4, 2));
    }

    #[test]
    fn scrolling_moves_placements() {
        let mut g = Graphics::default();
        run(&mut g, &format!("a=t,f=24,s=1,v=1,i=1;{}", b64(&[0; 3])));
        g.command(b"a=p,i=1", &Ctx { line: 5, ..ctx() });
        g.scroll(false, 0, 9, 2);
        assert_eq!(g.placements[0].line, 3);
        g.scroll(false, 0, 9, 4);
        assert!(g.placements.is_empty());
    }

    #[test]
    fn feature_query() {
        let mut g = Graphics::default();
        let out = run(&mut g, "a=q,i=31,e=T,U=1,C=1,N=1");
        assert_eq!(out.reply.as_deref(), Some("\x1b_Gi=31,e=T,U=1,C=1;OK\x1b\\"));
        let out = run(&mut g, "a=q,i=31,e=f,r=1");
        assert_eq!(out.reply.as_deref(), Some("\x1b_Gi=31;OK\x1b\\"));
    }

    #[test]
    fn relative_placement() {
        let mut g = Graphics::default();
        run(&mut g, &format!("a=t,f=24,s=1,v=1,i=1;{}", b64(&[0; 3])));
        g.command(b"a=p,i=1,p=1", &Ctx { line: 3, col: 4, ..ctx() });
        let out = g.command(b"a=p,i=1,p=2,P=1,Q=1,H=2,V=-1", &ctx());
        assert_eq!(out.advance, None);
        let p = g.placements.iter().find(|p| p.id == 2).unwrap();
        assert_eq!((p.line, p.col), (2, 6));
    }

    #[test]
    fn diacritics() {
        assert_eq!(diacritic_index('\u{305}'), Some(0));
        assert_eq!(diacritic_index('\u{30D}'), Some(1));
        assert_eq!(diacritic_index('a'), None);
        assert!(DIACRITICS.windows(2).all(|w| w[0] < w[1]));
    }
}
