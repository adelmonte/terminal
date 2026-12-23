//! Font lookup (fontconfig), cell metrics and glyph rasterization (swash).

use std::collections::HashMap;
use std::path::PathBuf;

use fontconfig::{CharSet, Fontconfig, Pattern};
use swash::scale::{image::Content, Render, ScaleContext, Source, StrikeWith};
use swash::zeno::Format;
use swash::{CacheKey, FontRef};

use crate::config;

struct Face {
    data: Vec<u8>,
    offset: u32,
    key: CacheKey,
}

impl Face {
    fn load(path: &PathBuf, index: usize) -> Option<Face> {
        let data = std::fs::read(path).ok()?;
        let font = FontRef::from_index(&data, index)?;
        let (offset, key) = (font.offset, font.key);
        Some(Face { data, offset, key })
    }

    fn font(&self) -> FontRef<'_> {
        FontRef { data: &self.data, offset: self.offset, key: self.key }
    }
}

pub struct GlyphImage {
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
    /// Premultiplied RGBA if true, else one coverage byte per pixel.
    pub color: bool,
    pub data: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GlyphKey {
    pub face: u16,
    pub glyph: u16,
}

#[derive(Clone, Copy, Debug)]
pub struct Metrics {
    pub cell_w: u32,
    pub cell_h: u32,
    /// From the top of the cell.
    pub baseline: i32,
    pub underline_pos: i32,
    pub underline_thickness: u32,
    pub strike_pos: i32,
}

pub struct Fonts {
    fc: Fontconfig,
    family: String,
    /// Regular, bold, italic, bold italic, then fallbacks.
    faces: Vec<Face>,
    fallback_paths: HashMap<(PathBuf, usize), u16>,
    lookup: HashMap<(char, u8), Option<GlyphKey>, foldhash::fast::RandomState>,
    ctx: ScaleContext,
    pub px: f32,
    pub metrics: Metrics,
}

pub const BOLD: u8 = 1;
pub const ITALIC: u8 = 2;

fn find(fc: &Fontconfig, family: &str, style: &str) -> Option<(PathBuf, usize)> {
    let mut pat = Pattern::new(fc).ok()?;
    pat.add_string(c"family", &std::ffi::CString::new(family).ok()?).ok()?;
    pat.add_string(c"style", &std::ffi::CString::new(style).ok()?).ok()?;
    let m = pat.font_match().ok()?;
    Some((PathBuf::from(m.filename().ok()?), m.face_index().unwrap_or(0).max(0) as usize))
}

impl Fonts {
    /// Loads the configured faces at `size` points for a display `scale`.
    pub fn new(cfg: &config::Font, size: f32, scale: f64) -> Result<Fonts, String> {
        let fc = Fontconfig::new().ok_or("fontconfig failed to initialize")?;
        let styles = [&cfg.style, &cfg.bold_style, &cfg.italic_style, &cfg.bold_italic_style];
        let mut faces = Vec::new();
        for style in styles {
            let face = find(&fc, &cfg.family, style)
                .and_then(|(p, i)| Face::load(&p, i))
                .or_else(|| find(&fc, "monospace", style).and_then(|(p, i)| Face::load(&p, i)))
                .ok_or_else(|| format!("no font found for {:?} {style:?}", cfg.family))?;
            faces.push(face);
        }
        let px = size * 96.0 / 72.0 * scale as f32;
        let metrics = compute_metrics(&faces[0].font(), px, cfg);
        Ok(Fonts {
            fc,
            family: cfg.family.clone(),
            faces,
            fallback_paths: HashMap::new(),
            lookup: HashMap::default(),
            ctx: ScaleContext::new(),
            px,
            metrics,
        })
    }

    /// Changes the pixel size; glyphs must be rasterized anew.
    pub fn set_size(&mut self, cfg: &config::Font, size: f32, scale: f64) {
        self.px = size * 96.0 / 72.0 * scale as f32;
        self.metrics = compute_metrics(&self.faces[0].font(), self.px, cfg);
    }

    /// The face and glyph that draw `c` in `style` (BOLD | ITALIC).
    pub fn glyph(&mut self, c: char, style: u8) -> Option<GlyphKey> {
        if let Some(k) = self.lookup.get(&(c, style)) {
            return *k;
        }
        let k = self.resolve(c, style);
        self.lookup.insert((c, style), k);
        k
    }

    fn resolve(&mut self, c: char, style: u8) -> Option<GlyphKey> {
        let first = style as usize & 3;
        for i in std::iter::once(first).chain(0..self.faces.len()) {
            let g = self.faces[i].font().charmap().map(c);
            if g != 0 {
                return Some(GlyphKey { face: i as u16, glyph: g });
            }
        }
        let (path, index) = self.fallback_for(c)?;
        let face = match self.fallback_paths.get(&(path.clone(), index)) {
            Some(&f) => f,
            None => {
                let face = Face::load(&path, index)?;
                self.faces.push(face);
                let f = (self.faces.len() - 1) as u16;
                self.fallback_paths.insert((path, index), f);
                f
            }
        };
        let g = self.faces[face as usize].font().charmap().map(c);
        (g != 0).then_some(GlyphKey { face, glyph: g })
    }

    fn fallback_for(&self, c: char) -> Option<(PathBuf, usize)> {
        let mut pat = Pattern::new(&self.fc).ok()?;
        pat.add_string(c"family", &std::ffi::CString::new(self.family.as_str()).ok()?).ok()?;
        let mut cs = CharSet::new(&self.fc).ok()?;
        cs.add_char(c).ok()?;
        pat.add_charset(cs).ok()?;
        let m = pat.font_match().ok()?;
        Some((PathBuf::from(m.filename().ok()?), m.face_index().unwrap_or(0).max(0) as usize))
    }

    /// Rasterizes a glyph at `scale` times the font size; `cells` is how
    /// many cells it may span (color glyphs are scaled down to fit).
    pub fn rasterize(&mut self, key: GlyphKey, cells: u32, scale: f32) -> Option<GlyphImage> {
        let face = self.faces.get(key.face as usize)?;
        let font = face.font();
        let mut scaler = self.ctx.builder(font).size(self.px * scale).hint(true).build();
        let image = Render::new(&[
            Source::ColorOutline(0),
            Source::ColorBitmap(StrikeWith::BestFit),
            Source::Outline,
        ])
        .format(Format::Alpha)
        .render(&mut scaler, key.glyph)?;
        let p = image.placement;
        let color = image.content == Content::Color;
        let mut g = GlyphImage { left: p.left, top: p.top, width: p.width, height: p.height, color, data: image.data };
        if color {
            premultiply(&mut g.data);
            let m = self.metrics;
            let max_w = (m.cell_w as f32 * cells as f32 * scale) as u32;
            let max_h = (m.cell_h as f32 * scale) as u32;
            let baseline = (m.baseline as f32 * scale) as i32;
            if g.height > max_h || g.width > max_w {
                let f = (max_h as f32 / g.height as f32).min(max_w as f32 / g.width as f32);
                g = downscale(&g, f);
                g.left = ((max_w as i32 - g.width as i32) / 2).max(0);
                g.top = baseline - (max_h as i32 - g.height as i32) / 2;
            }
        } else if image.content == Content::SubpixelMask {
            g.data = g.data.chunks_exact(4).map(|p| p[1]).collect();
        }
        Some(g)
    }
}

fn compute_metrics(font: &FontRef, px: f32, cfg: &config::Font) -> Metrics {
    let m = font.metrics(&[]).scale(px);
    let gm = font.glyph_metrics(&[]).scale(px);
    let zero = font.charmap().map('0');
    let advance = if zero != 0 { gm.advance_width(zero) } else { m.average_width };
    let cell_w = (advance.round() as i32 + cfg.adjust_column_width).max(1) as u32;
    let natural = (m.ascent + m.descent + m.leading).round() as i32;
    let cell_h = (natural + cfg.adjust_line_height).max(1) as u32;
    // Spread the height adjustment evenly above and below the text.
    let baseline = m.ascent.round() as i32 + cfg.adjust_line_height / 2;
    let thickness = m.stroke_size.round().max(1.0) as u32;
    let underline_pos = (baseline - m.underline_offset.round() as i32).min(cell_h as i32 - thickness as i32);
    let strike_pos = baseline - (m.x_height / 2.0).round() as i32;
    Metrics { cell_w, cell_h, baseline, underline_pos, underline_thickness: thickness, strike_pos }
}

fn premultiply(rgba: &mut [u8]) {
    for p in rgba.chunks_exact_mut(4) {
        let a = p[3] as u16;
        for c in &mut p[..3] {
            *c = ((*c as u16 * a + 127) / 255) as u8;
        }
    }
}

/// Box-filter downscale of a premultiplied RGBA glyph.
fn downscale(g: &GlyphImage, f: f32) -> GlyphImage {
    let w = ((g.width as f32 * f).round() as u32).max(1);
    let h = ((g.height as f32 * f).round() as u32).max(1);
    let mut out = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        let sy0 = (y as f32 / f) as u32;
        let sy1 = (((y + 1) as f32 / f) as u32).clamp(sy0 + 1, g.height);
        for x in 0..w {
            let sx0 = (x as f32 / f) as u32;
            let sx1 = (((x + 1) as f32 / f) as u32).clamp(sx0 + 1, g.width);
            let mut acc = [0u32; 4];
            for sy in sy0..sy1 {
                for sx in sx0..sx1 {
                    let i = ((sy * g.width + sx) * 4) as usize;
                    for c in 0..4 {
                        acc[c] += g.data[i + c] as u32;
                    }
                }
            }
            let n = ((sy1 - sy0) * (sx1 - sx0)).max(1);
            let o = ((y * w + x) * 4) as usize;
            for c in 0..4 {
                out[o + c] = (acc[c] / n) as u8;
            }
        }
    }
    GlyphImage { left: g.left, top: g.top, width: w, height: h, color: true, data: out }
}
