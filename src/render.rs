//! OpenGL ES 3 rendering through EGL: one instanced draw of rectangles and
//! glyphs from an atlas.

use std::collections::HashMap;
use std::ffi::c_void;
use std::ops::Range;

use glow::HasContext;
use khronos_egl as egl;
use smithay_client_toolkit::reexports::client::{protocol::wl_surface::WlSurface, Connection, Proxy};
use wayland_egl::WlEglSurface;

use crate::font::{Fonts, GlyphKey};
use crate::graphics::{self, Graphics, PLACEHOLDER};
use crate::grid::{flags, Cell, Color};
use crate::layout::Rect;
use crate::term::{CursorShape, LinkSpan, Point, Rgb, Term};

const VERTEX: &str = r#"#version 300 es
layout(location = 0) in vec4 a_rect;
layout(location = 1) in vec4 a_uv;
layout(location = 2) in vec4 a_color;
layout(location = 3) in float a_kind;
uniform vec2 u_viewport;
out vec2 v_uv;
out vec4 v_color;
flat out int v_kind;
void main() {
    vec2 corner = vec2(float(gl_VertexID & 1), float((gl_VertexID >> 1) & 1));
    vec2 pos = a_rect.xy + corner * a_rect.zw;
    gl_Position = vec4(pos / u_viewport * vec2(2.0, -2.0) + vec2(-1.0, 1.0), 0.0, 1.0);
    v_uv = mix(a_uv.xy, a_uv.zw, corner);
    v_color = a_color;
    v_kind = int(a_kind);
}
"#;

const FRAGMENT: &str = r#"#version 300 es
precision mediump float;
in vec2 v_uv;
in vec4 v_color;
flat in int v_kind;
uniform sampler2D u_atlas;
out vec4 o;
void main() {
    if (v_kind == 0) {
        o = vec4(v_color.rgb * v_color.a, v_color.a);
    } else if (v_kind == 1) {
        float a = texture(u_atlas, v_uv).a * v_color.a;
        o = vec4(v_color.rgb * a, a);
    } else {
        o = texture(u_atlas, v_uv) * v_color.a;
    }
}
"#;

/// The cursor trail: one filled quadrilateral.
const TRAIL_VERTEX: &str = r#"#version 300 es
layout(location = 0) in vec2 a_pos;
uniform vec2 u_viewport;
void main() {
    gl_Position = vec4(a_pos / u_viewport * vec2(2.0, -2.0) + vec2(-1.0, 1.0), 0.0, 1.0);
}
"#;

const TRAIL_FRAGMENT: &str = r#"#version 300 es
precision mediump float;
uniform vec4 u_color;
out vec4 o;
void main() {
    o = vec4(u_color.rgb * u_color.a, u_color.a);
}
"#;

const SOLID: f32 = 0.0;
const MASK: f32 = 1.0;
const COLOR: f32 = 2.0;

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Debug)]
struct Instance {
    rect: [f32; 4],
    uv: [f32; 4],
    color: [u8; 4],
    kind: f32,
}

#[derive(Clone, Copy)]
struct AtlasGlyph {
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    left: i32,
    top: i32,
    color: bool,
}

const ATLAS: u32 = 2048;

struct Atlas {
    x: u32,
    y: u32,
    row_h: u32,
    glyphs: HashMap<(GlyphKey, u32, u32), Option<AtlasGlyph>, foldhash::fast::RandomState>,
    full: bool,
}

impl Atlas {
    fn new() -> Atlas {
        Atlas { x: 0, y: 0, row_h: 0, glyphs: HashMap::default(), full: false }
    }

    fn alloc(&mut self, w: u32, h: u32) -> Option<(u32, u32)> {
        if self.x + w + 1 > ATLAS {
            self.x = 0;
            self.y += self.row_h + 1;
            self.row_h = 0;
        }
        if self.y + h + 1 > ATLAS || w + 1 > ATLAS {
            self.full = true;
            return None;
        }
        let pos = (self.x, self.y);
        self.x += w + 1;
        self.row_h = self.row_h.max(h);
        Some(pos)
    }
}

#[derive(Clone, Copy, PartialEq)]
pub struct Style {
    pub focused: bool,
    pub cursor_visible: bool,
    /// Cursor opacity, for fading blinks.
    pub cursor_alpha: f32,
    /// Corners of the cursor trail (top left, top right, bottom right,
    /// bottom left), while it is animating.
    pub trail: Option<[[f32; 2]; 4]>,
    pub cursor_shape: CursorShape,
    pub cursor_color: Option<Rgb>,
    pub cursor_text: Option<Rgb>,
    pub selection_fg: Option<Rgb>,
    pub selection_bg: Option<Rgb>,
    pub scale: f32,
    /// The link under the pointer, underlined in `url_color`.
    pub hover: Option<LinkSpan>,
    pub url_color: Option<Rgb>,
    /// Width (logical pixels), minimum handle height (lines) and opacity of
    /// the scrollbar, if it is shown.
    pub scrollbar: Option<(f32, f32, f32)>,
}

impl Style {
    /// Everything but the fade and the trail is the same.
    fn same_text(&self, other: &Style) -> bool {
        Style { cursor_alpha: other.cursor_alpha, trail: other.trail, ..*self } == *other
    }
}

/// Where a window's scrollbar handle runs, in device pixels.
pub struct Scrollbar {
    pub top: f32,
    pub track: f32,
    pub handle: f32,
    pub history: usize,
}

impl Scrollbar {
    /// The scrollbar of a terminal drawn in `area`, if it has history.
    pub fn of(term: &Term, area: Rect, pad: f32, ch: f32, min_lines: f32) -> Option<Scrollbar> {
        let history = term.grid().history();
        if history == 0 {
            return None;
        }
        let track = area.h - 2.0 * pad;
        let total = (history + term.rows) as f32;
        let handle = (track * term.rows as f32 / total).max(min_lines * ch).min(track);
        Some(Scrollbar { top: area.y + pad, track, handle, history })
    }

    pub fn handle_top(&self, scroll: usize) -> f32 {
        let at = (self.history - scroll.min(self.history)) as f32 / self.history as f32;
        self.top + (self.track - self.handle) * at
    }

    /// The scroll that puts the handle's top at `y`.
    pub fn scroll_at(&self, y: f32) -> usize {
        let room = self.track - self.handle;
        let at = if room > 0.0 { ((y - self.top) / room).clamp(0.0, 1.0) } else { 1.0 };
        self.history - (at * self.history as f32).round() as usize
    }
}

/// Window decoration: borders and the tab bar.
pub enum Shape {
    Rect(Rect, Rgb),
    /// Corners: top left, top right, bottom right, bottom left.
    Quad([[f32; 2]; 4], Rgb),
    /// Text from its top left corner, one cell per column.
    Text { x: f32, y: f32, text: String, color: Rgb },
}

/// An image drawn this frame.
struct ImageQuad {
    serial: u64,
    z: i32,
    inst: Instance,
}

/// What a terminal looked like when it was last drawn, to draw it again
/// while only its cursor fades or trails.
struct Built {
    id: u32,
    area: Rect,
    pad: f32,
    style: Style,
    bg: Vec<Instance>,
    fg: Vec<Instance>,
    images: Vec<ImageQuad>,
    /// Where the cursor's cell is in `bg` and `fg`.
    cursor: Option<(Range<usize>, Range<usize>)>,
}

/// The image id a placeholder color encodes.
fn color_id(c: Color) -> u32 {
    match c {
        Color::Default => 0,
        Color::Indexed(i) => i as u32,
        Color::Rgb(r, g, b) => (r as u32) << 16 | (g as u32) << 8 | b as u32,
    }
}

/// What a placeholder cell shows: image id, placement id, row and column.
#[derive(Clone, Copy)]
struct PlaceholderCell {
    x: usize,
    fg: Color,
    ul: Color,
    row: u32,
    col: u32,
    msb: u32,
}

struct Trail {
    program: glow::Program,
    vao: glow::VertexArray,
    vbo: glow::Buffer,
    viewport: Option<glow::UniformLocation>,
    color: Option<glow::UniformLocation>,
}

pub struct Renderer {
    egl: egl::Instance<egl::Static>,
    display: egl::Display,
    context: egl::Context,
    surface: egl::Surface,
    wl_egl: Option<WlEglSurface>,
    gl: glow::Context,
    program: glow::Program,
    vao: glow::VertexArray,
    vbo: glow::Buffer,
    texture: glow::Texture,
    viewport_loc: Option<glow::UniformLocation>,
    trail: Trail,
    atlas: Atlas,
    background: Option<(glow::Texture, u32, u32)>,
    /// Kitty graphics images by serial.
    textures: HashMap<u64, glow::Texture>,
    bg: Vec<Instance>,
    fg: Vec<Instance>,
    images: Vec<ImageQuad>,
    cursor_at: Option<(Range<usize>, Range<usize>)>,
    built: Vec<Built>,
    pub width: u32,
    pub height: u32,
}

fn rgba(c: Rgb, a: u8) -> [u8; 4] {
    [c.0, c.1, c.2, a]
}

impl Renderer {
    pub fn new(conn: &Connection, surface: &WlSurface, width: u32, height: u32) -> Result<Renderer, String> {
        let egl = egl::Instance::new(egl::Static);
        // SAFETY: the pointer is the live wl_display of `conn`.
        let display = unsafe { egl.get_display(conn.backend().display_ptr() as *mut c_void) }.ok_or("no EGL display")?;
        Renderer::on(egl, display, egl::WINDOW_BIT, width, height, |egl, config| {
            let wl_egl = WlEglSurface::new(surface.id(), width as i32, height as i32).map_err(|e| format!("wl_egl_window: {e}"))?;
            // SAFETY: `wl_egl` outlives the EGL surface (both live in Renderer;
            // the surface is destroyed first in Drop).
            let surface = unsafe { egl.create_window_surface(display, config, wl_egl.ptr() as egl::NativeWindowType, None) }
                .map_err(|e| format!("eglCreateWindowSurface: {e}"))?;
            Ok((surface, Some(wl_egl)))
        })
    }

    fn on(
        egl: egl::Instance<egl::Static>,
        display: egl::Display,
        surface_type: egl::Int,
        width: u32,
        height: u32,
        surface: impl FnOnce(&egl::Instance<egl::Static>, egl::Config) -> Result<(egl::Surface, Option<WlEglSurface>), String>,
    ) -> Result<Renderer, String> {
        egl.initialize(display).map_err(|e| format!("eglInitialize: {e}"))?;
        egl.bind_api(egl::OPENGL_ES_API).map_err(|e| format!("eglBindAPI: {e}"))?;
        let attrs = [
            egl::RED_SIZE, 8,
            egl::GREEN_SIZE, 8,
            egl::BLUE_SIZE, 8,
            egl::ALPHA_SIZE, 8,
            egl::SURFACE_TYPE, surface_type,
            egl::RENDERABLE_TYPE, egl::OPENGL_ES3_BIT,
            egl::NONE,
        ];
        let config = egl
            .choose_first_config(display, &attrs)
            .map_err(|e| format!("eglChooseConfig: {e}"))?
            .ok_or("no EGL config with alpha and GLES 3")?;
        let context = egl
            .create_context(display, config, None, &[egl::CONTEXT_MAJOR_VERSION, 3, egl::NONE])
            .map_err(|e| format!("eglCreateContext: {e}"))?;
        let (egl_surface, wl_egl) = surface(&egl, config)?;
        egl.make_current(display, Some(egl_surface), Some(egl_surface), Some(context))
            .map_err(|e| format!("eglMakeCurrent: {e}"))?;
        // Frame callbacks pace drawing; don't block in eglSwapBuffers.
        let _ = egl.swap_interval(display, 0);

        // SAFETY: the context is current on this thread.
        let gl = unsafe {
            glow::Context::from_loader_function(|s| {
                egl.get_proc_address(s).map_or(std::ptr::null(), |p| p as *const c_void)
            })
        };
        let (program, vao, vbo, texture, viewport_loc) = unsafe { setup(&gl)? };
        let trail = unsafe { setup_trail(&gl)? };
        Ok(Renderer {
            egl,
            display,
            context,
            surface: egl_surface,
            wl_egl,
            gl,
            program,
            vao,
            vbo,
            texture,
            viewport_loc,
            trail,
            atlas: Atlas::new(),
            background: None,
            textures: HashMap::new(),
            bg: Vec::new(),
            fg: Vec::new(),
            images: Vec::new(),
            cursor_at: None,
            built: Vec::new(),
            width,
            height,
        })
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        if (width, height) != (self.width, self.height) {
            if let Some(w) = &self.wl_egl {
                w.resize(width as i32, height as i32, 0, 0);
            }
            self.built.clear();
            self.width = width;
            self.height = height;
        }
    }

    /// Sets the image tiled under the text.
    pub fn set_background(&mut self, image: &crate::image::Rgba) -> Result<(), String> {
        unsafe {
            let gl = &self.gl;
            let tex = gl.create_texture()?;
            gl.bind_texture(glow::TEXTURE_2D, Some(tex));
            gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
            gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::RGBA8 as i32,
                image.width as i32,
                image.height as i32,
                0,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(Some(&image.data)),
            );
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MIN_FILTER, glow::NEAREST as i32);
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAG_FILTER, glow::NEAREST as i32);
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_S, glow::REPEAT as i32);
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_T, glow::REPEAT as i32);
            if let Some((old, _, _)) = self.background.replace((tex, image.width, image.height)) {
                gl.delete_texture(old);
            }
        }
        Ok(())
    }

    /// Uploads new graphics images of every terminal and drops textures of
    /// deleted ones.
    pub fn sync_images<'a>(&mut self, all: impl Iterator<Item = &'a mut Graphics>) {
        let mut live = std::collections::HashSet::new();
        for g in all {
            live.extend(g.images.iter().map(|i| i.serial));
            if g.changed {
                self.built.clear();
            }
            self.upload_images(g);
        }
        unsafe {
            let gl = &self.gl;
            self.textures.retain(|serial, tex| {
                let keep = live.contains(serial);
                if !keep {
                    gl.delete_texture(*tex);
                }
                keep
            });
        }
    }

    fn upload_images(&mut self, g: &mut Graphics) {
        unsafe {
            let gl = &self.gl;
            for img in &mut g.images {
                let Some(data) = img.data.take() else { continue };
                let Ok(tex) = gl.create_texture() else { continue };
                gl.bind_texture(glow::TEXTURE_2D, Some(tex));
                gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
                gl.tex_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    glow::RGBA8 as i32,
                    img.width as i32,
                    img.height as i32,
                    0,
                    glow::RGBA,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(Some(&data)),
                );
                gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MIN_FILTER, glow::LINEAR as i32);
                gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAG_FILTER, glow::LINEAR as i32);
                gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE as i32);
                gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE as i32);
                if let Some(old) = self.textures.insert(img.serial, tex) {
                    gl.delete_texture(old);
                }
            }
        }
        g.changed = false;
    }

    /// Forgets rasterized glyphs (after a font size change).
    pub fn clear_glyphs(&mut self) {
        self.atlas = Atlas::new();
        self.built.clear();
    }

    fn glyph(&mut self, fonts: &mut Fonts, key: GlyphKey, cells: u32, scale: f32) -> Option<AtlasGlyph> {
        let k = (key, cells, scale.to_bits());
        if let Some(g) = self.atlas.glyphs.get(&k) {
            return *g;
        }
        let entry = fonts.rasterize(key, cells, scale).and_then(|img| {
            if img.width == 0 || img.height == 0 {
                return None;
            }
            let (x, y) = self.atlas.alloc(img.width, img.height)?;
            let rgba: Vec<u8> = if img.color {
                img.data
            } else {
                img.data.iter().flat_map(|&a| [255, 255, 255, a]).collect()
            };
            unsafe {
                self.gl.bind_texture(glow::TEXTURE_2D, Some(self.texture));
                self.gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
                self.gl.tex_sub_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    x as i32,
                    y as i32,
                    img.width as i32,
                    img.height as i32,
                    glow::RGBA,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(Some(&rgba)),
                );
            }
            Some(AtlasGlyph { x, y, w: img.width, h: img.height, left: img.left, top: img.top, color: img.color })
        });
        if !self.atlas.full {
            self.atlas.glyphs.insert(k, entry);
        }
        entry
    }

    /// Queues glyph `c` with its pen at (x, baseline y).
    #[allow(clippy::too_many_arguments)]
    fn push_glyph(&mut self, fonts: &mut Fonts, c: char, style: u8, cells: u32, scale: f32, x: f32, y: f32, color: Rgb) {
        let Some(key) = fonts.glyph(c, style) else { return };
        let Some(g) = self.glyph(fonts, key, cells, scale) else { return };
        let s = ATLAS as f32;
        self.fg.push(Instance {
            rect: [x + g.left as f32, y - g.top as f32, g.w as f32, g.h as f32],
            uv: [g.x as f32 / s, g.y as f32 / s, (g.x + g.w) as f32 / s, (g.y + g.h) as f32 / s],
            color: rgba(color, 255),
            kind: if g.color { COLOR } else { MASK },
        });
    }

    fn draw_instances(&self, inst: &[Instance], tex: glow::Texture) {
        if inst.is_empty() {
            return;
        }
        unsafe {
            let gl = &self.gl;
            let bytes = std::slice::from_raw_parts(inst.as_ptr() as *const u8, std::mem::size_of_val(inst));
            gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, bytes, glow::STREAM_DRAW);
            gl.bind_texture(glow::TEXTURE_2D, Some(tex));
            gl.draw_arrays_instanced(glow::TRIANGLE_STRIP, 0, 4, inst.len() as i32);
        }
    }

    fn draw_trail(&self, c: [[f32; 2]; 4], color: Rgb) {
        // Strip order: top left, top right, bottom left, bottom right.
        let pts: [f32; 8] = [c[0][0], c[0][1], c[1][0], c[1][1], c[3][0], c[3][1], c[2][0], c[2][1]];
        unsafe {
            let gl = &self.gl;
            let t = &self.trail;
            gl.use_program(Some(t.program));
            gl.uniform_2_f32(t.viewport.as_ref(), self.width as f32, self.height as f32);
            gl.uniform_4_f32(t.color.as_ref(), color.0 as f32 / 255.0, color.1 as f32 / 255.0, color.2 as f32 / 255.0, 1.0);
            gl.bind_vertex_array(Some(t.vao));
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(t.vbo));
            let bytes = std::slice::from_raw_parts(pts.as_ptr() as *const u8, std::mem::size_of_val(&pts));
            gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, bytes, glow::STREAM_DRAW);
            gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
            gl.use_program(Some(self.program));
            gl.bind_vertex_array(Some(self.vao));
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(self.vbo));
        }
    }

    fn draw_images(&self, layer: impl Fn(i32) -> bool) {
        for q in self.images.iter().filter(|q| layer(q.z)) {
            if let Some(&tex) = self.textures.get(&q.serial) {
                self.draw_instances(std::slice::from_ref(&q.inst), tex);
            }
        }
    }

    fn rect(&mut self, fg: bool, x: f32, y: f32, w: f32, h: f32, color: [u8; 4]) {
        let inst = Instance { rect: [x, y, w, h], uv: [0.0; 4], color, kind: SOLID };
        if fg { self.fg.push(inst) } else { self.bg.push(inst) }
    }

    /// Starts a frame: clears to the background color and tiles the
    /// background image.
    pub fn begin(&mut self, bg: Rgb, opacity: f32) {
        let a = opacity.clamp(0.0, 1.0);
        unsafe {
            let gl = &self.gl;
            gl.viewport(0, 0, self.width as i32, self.height as i32);
            gl.clear_color(bg.0 as f32 / 255.0 * a, bg.1 as f32 / 255.0 * a, bg.2 as f32 / 255.0 * a, a);
            gl.clear(glow::COLOR_BUFFER_BIT);
            gl.use_program(Some(self.program));
            gl.uniform_2_f32(self.viewport_loc.as_ref(), self.width as f32, self.height as f32);
            gl.bind_vertex_array(Some(self.vao));
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(self.vbo));
            gl.active_texture(glow::TEXTURE0);
        }
        if let Some((tex, iw, ih)) = self.background {
            let (w, h) = (self.width as f32, self.height as f32);
            let quad = Instance {
                rect: [0.0, 0.0, w, h],
                uv: [0.0, 0.0, w / iw as f32, h / ih as f32],
                color: [255; 4],
                kind: COLOR,
            };
            self.draw_instances(&[quad], tex);
        }
    }

    /// Presents the frame. The caller requests the frame callback before
    /// this commits.
    pub fn finish(&mut self) {
        let _ = self.egl.swap_buffers(self.display, self.surface);
    }

    /// Forgets how the windows not in `shown` were last drawn.
    pub fn retain_built(&mut self, shown: impl Fn(u32) -> bool) {
        self.built.retain(|b| shown(b.id));
    }

    /// Draws terminal `id` in `area` (device pixels, padding included),
    /// clipped to it. Unless it `changed`, what was drawn last is reused.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_term(&mut self, id: u32, term: &Term, fonts: &mut Fonts, style: &Style, area: Rect, pad: f32, changed: bool) {
        self.prepare(id, term, fonts, style, area, pad, changed);
        unsafe {
            let gl = &self.gl;
            gl.enable(glow::SCISSOR_TEST);
            gl.scissor(area.x as i32, self.height as i32 - (area.y + area.h) as i32, area.w as i32, area.h as i32);
        }
        self.draw_images(|z| z < graphics::BELOW_BG);
        self.draw_instances(&self.bg, self.texture);
        if let Some(corners) = style.trail {
            let c = style.cursor_color.or(term.palette.cursor).unwrap_or(term.palette.fg);
            self.draw_trail(corners, c);
        }
        self.draw_images(|z| (graphics::BELOW_BG..0).contains(&z));
        self.draw_instances(&self.fg, self.texture);
        self.draw_images(|z| z >= 0);
        unsafe { self.gl.disable(glow::SCISSOR_TEST) };
        self.built.push(Built {
            id,
            area,
            pad,
            style: *style,
            bg: std::mem::take(&mut self.bg),
            fg: std::mem::take(&mut self.fg),
            images: std::mem::take(&mut self.images),
            cursor: self.cursor_at.take(),
        });
    }

    /// Fills `bg`, `fg` and `images` for a terminal.
    #[allow(clippy::too_many_arguments)]
    fn prepare(&mut self, id: u32, term: &Term, fonts: &mut Fonts, style: &Style, area: Rect, pad: f32, changed: bool) {
        if let Some(i) = self.built.iter().position(|b| b.id == id) {
            let mut last = self.built.swap_remove(i);
            let same = !changed && last.area == area && last.pad == pad && last.style.same_text(style);
            if same && (last.style.cursor_alpha == style.cursor_alpha || self.fade(&mut last, term, fonts, style)) {
                (self.bg, self.fg, self.images, self.cursor_at) = (last.bg, last.fg, last.images, last.cursor);
                return;
            }
            (self.bg, self.fg, self.images) = (last.bg, last.fg, last.images);
        }
        for _ in 0..2 {
            self.build(term, fonts, style, area, pad, None);
            if !self.atlas.full {
                break;
            }
            self.clear_glyphs();
        }
        self.images.sort_by_key(|q| q.z);
    }

    /// Redoes the cursor's cell in `last` for the opacity in `style`. False
    /// if everything has to be built anew.
    fn fade(&mut self, last: &mut Built, term: &Term, fonts: &mut Fonts, style: &Style) -> bool {
        let Some((bg, fg)) = last.cursor.clone() else { return true };
        self.build(term, fonts, style, last.area, last.pad, Some(term.cursor()));
        if self.atlas.full || (self.bg.len(), self.fg.len()) != (bg.len(), fg.len()) {
            return false;
        }
        last.bg[bg].copy_from_slice(&self.bg);
        last.fg[fg].copy_from_slice(&self.fg);
        true
    }

    /// Draws rectangles, filled quadrilaterals and text, in order.
    pub fn draw_shapes(&mut self, fonts: &mut Fonts, shapes: &[Shape]) {
        self.fg.clear();
        let baseline = fonts.metrics.baseline as f32;
        let cw = fonts.metrics.cell_w as f32;
        for s in shapes {
            match s {
                Shape::Rect(r, color) => self.rect(true, r.x, r.y, r.w, r.h, rgba(*color, 255)),
                Shape::Quad(corners, color) => {
                    let fg = std::mem::take(&mut self.fg);
                    self.draw_instances(&fg, self.texture);
                    self.fg = fg;
                    self.fg.clear();
                    self.draw_trail(*corners, *color);
                }
                Shape::Text { x, y, text, color } => {
                    let mut pen = *x;
                    for c in text.chars() {
                        let w = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
                        if c != ' ' {
                            self.push_glyph(fonts, c, 0, w.max(1) as u32, 1.0, pen, y + baseline, *color);
                        }
                        pen += w as f32 * cw;
                    }
                }
            }
        }
        let fg = std::mem::take(&mut self.fg);
        self.draw_instances(&fg, self.texture);
        self.fg = fg;
    }

    /// Fills `bg`, `fg` and `images` with the whole terminal, or with one
    /// cell's rectangles and glyphs if `only` is given.
    fn build(&mut self, term: &Term, fonts: &mut Fonts, style: &Style, area: Rect, pad: f32, only: Option<(usize, usize)>) {
        self.bg.clear();
        self.fg.clear();
        self.images.clear();
        self.cursor_at = None;
        self.atlas.full = false;
        let m = fonts.metrics;
        let (cw, ch) = (m.cell_w as f32, m.cell_h as f32);
        let (ox, oy) = (area.x + pad, area.y + pad);
        let default_bg = term.palette.bg;
        let (cur_x, cur_y) = term.cursor();
        let show_cursor = style.cursor_visible && term.modes.cursor_visible && term.scroll == 0;
        let ca = style.cursor_alpha.clamp(0.0, 1.0);
        let cursor_color = style.cursor_color.or(term.palette.cursor).unwrap_or(term.palette.fg);

        let (cols, rows) = only.map_or((0..term.cols, 0..term.rows), |(x, y)| (x..x + 1, y..y + 1));
        for y in rows {
            let row = term.display_row(y);
            let line = term.display_line(y);
            let py = oy + y as f32 * ch;
            let blank = Cell::default();
            let mut prev_ph: Option<PlaceholderCell> = None;
            for x in cols.clone() {
                let cell = row.cells.get(x).unwrap_or(&blank);
                let f = cell.attrs.flags;
                if f & flags::SPACER != 0 {
                    continue;
                }
                let wide = f & flags::WIDE != 0;
                let width = if wide { 2.0 } else { 1.0 };
                let px = ox + x as f32 * cw;
                let mut fg = term.resolve(cell.attrs.fg, true);
                let mut bg = term.resolve(cell.attrs.bg, false);
                let mut bg_set = cell.attrs.bg != Color::Default;
                if f & flags::INVERSE != 0 {
                    std::mem::swap(&mut fg, &mut bg);
                    bg_set = true;
                }
                let selected = term.is_selected(Point { line, col: x });
                if selected {
                    match (style.selection_fg, style.selection_bg) {
                        (None, None) => (fg, bg) = (term.palette.bg, term.palette.fg),
                        (sfg, sbg) => {
                            fg = sfg.unwrap_or(fg);
                            bg = sbg.unwrap_or(bg);
                        }
                    }
                    bg_set = true;
                }
                if f & flags::DIM != 0 && !(selected && style.selection_fg.is_some()) {
                    fg = Rgb(
                        ((fg.0 as u16 + bg.0 as u16) / 2) as u8,
                        ((fg.1 as u16 + bg.1 as u16) / 2) as u8,
                        ((fg.2 as u16 + bg.2 as u16) / 2) as u8,
                    );
                }
                let is_cursor = show_cursor && x == cur_x && y == cur_y;
                let start = (self.bg.len(), self.fg.len());
                let block = is_cursor && style.focused && style.cursor_shape == CursorShape::Block;
                if bg_set && (bg != default_bg || f & flags::INVERSE != 0 || selected) {
                    self.rect(false, px, py, cw * width, ch, rgba(bg, 255));
                }
                if block {
                    self.rect(false, px, py, cw * width, ch, rgba(cursor_color, (ca * 255.0) as u8));
                    let text = style.cursor_text.unwrap_or(default_bg);
                    let mix = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * ca).round() as u8;
                    fg = Rgb(mix(fg.0, text.0), mix(fg.1, text.1), mix(fg.2, text.2));
                }
                let hovered = match style.hover {
                    Some(LinkSpan::Id(id)) => cell.attrs.link == id,
                    Some(LinkSpan::Range(a, b)) => (a..=b).contains(&Point { line, col: x }),
                    None => false,
                };
                if hovered {
                    let t = m.underline_thickness as f32;
                    let color = style.url_color.unwrap_or(fg);
                    self.rect(true, px, py + m.underline_pos as f32, cw * width, t, rgba(color, 255));
                }
                if cell.c == PLACEHOLDER {
                    let ph = self.placeholder(term, cell, x, prev_ph, px, py, cw, ch);
                    prev_ph = ph;
                } else if let Some(mc) = cell.multi.as_deref().filter(|_| f & flags::HIDDEN == 0) {
                    if mc.is_origin() {
                        let fs = (if f & flags::BOLD != 0 { crate::font::BOLD } else { 0 })
                            | (if f & flags::ITALIC != 0 { crate::font::ITALIC } else { 0 });
                        let scale = mc.font_scale();
                        let text: Vec<char> = std::iter::once(cell.c).chain(cell.extra.iter().flat_map(|e| e.chars())).collect();
                        let text_w: f32 = text.iter().map(|c| unicode_width::UnicodeWidthChar::width(*c).unwrap_or(0) as f32).sum::<f32>() * cw * scale;
                        let (bw, bh) = (mc.cols as f32 * cw, mc.scale as f32 * ch);
                        let line_h = ch * scale;
                        let ox = match mc.halign {
                            1 => bw - text_w,
                            2 => (bw - text_w) / 2.0,
                            _ => 0.0,
                        };
                        let oy = match mc.valign {
                            1 => bh - line_h,
                            2 => (bh - line_h) / 2.0,
                            _ => 0.0,
                        };
                        let baseline = (py + oy + m.baseline as f32 * scale).round();
                        let mut pen = (px + ox).round();
                        let mut last = pen;
                        for &c in &text {
                            let w = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
                            let at = if w == 0 { last } else { pen };
                            if c != ' ' {
                                self.push_glyph(fonts, c, fs, w.max(1) as u32, scale, at, baseline, fg);
                            }
                            if w > 0 {
                                last = pen;
                                pen += w as f32 * cw * scale;
                            }
                        }
                    }
                } else if f & flags::HIDDEN == 0 {
                    let fs = (if f & flags::BOLD != 0 { crate::font::BOLD } else { 0 })
                        | (if f & flags::ITALIC != 0 { crate::font::ITALIC } else { 0 });
                    let chars = std::iter::once(cell.c).chain(cell.extra.iter().flat_map(|e| e.chars()));
                    for c in chars {
                        if c == ' ' {
                            continue;
                        }
                        self.push_glyph(fonts, c, fs, width as u32, 1.0, px, py + m.baseline as f32, fg);
                    }
                    let ul = cell.attrs.underline();
                    if ul != 0 {
                        let color = if cell.attrs.ul == Color::Default || selected { fg } else { term.resolve(cell.attrs.ul, true) };
                        let t = m.underline_thickness as f32;
                        let uy = py + m.underline_pos as f32;
                        self.rect(true, px, uy, cw * width, t, rgba(color, 255));
                        if ul == 2 {
                            self.rect(true, px, (uy - 2.0 * t).max(py), cw * width, t, rgba(color, 255));
                        }
                    }
                    if f & flags::STRIKE != 0 {
                        let t = m.underline_thickness as f32;
                        self.rect(true, px, py + m.strike_pos as f32, cw * width, t, rgba(fg, 255));
                    }
                }
                if cell.c != PLACEHOLDER {
                    prev_ph = None;
                }
                if is_cursor && !block {
                    let t = (style.scale * 1.0).round().max(1.0);
                    let c = rgba(cursor_color, (ca * 255.0) as u8);
                    let w = cw * width;
                    if !style.focused {
                        self.rect(true, px, py, w, t, c);
                        self.rect(true, px, py + ch - t, w, t, c);
                        self.rect(true, px, py, t, ch, c);
                        self.rect(true, px + w - t, py, t, ch, c);
                    } else if style.cursor_shape == CursorShape::Beam {
                        self.rect(true, px, py, (1.5 * style.scale).round().max(1.0), ch, c);
                    } else {
                        let h = (2.0 * style.scale).round().max(1.0);
                        self.rect(true, px, py + ch - h, w, h, c);
                    }
                }
                if is_cursor {
                    self.cursor_at = Some((start.0..self.bg.len(), start.1..self.fg.len()));
                }
            }
        }
        if only.is_some() {
            return;
        }

        let top = term.display_line(0) as f64;
        for p in &term.graphics.placements {
            if p.virt || p.alt != term.alt_active || !self.textures.contains_key(&p.image) {
                continue;
            }
            let Some(img) = term.graphics.image(p.image) else { continue };
            let y = oy + ((p.line as f64 - top) as f32 + p.y) * ch;
            let x = ox + (p.col as f32 + p.x) * cw;
            let (w, h) = (p.w * cw, p.h * ch);
            if y > self.height as f32 || y + h < 0.0 {
                continue;
            }
            let (iw, ih) = (img.width as f32, img.height as f32);
            let [sx, sy, sw, sh] = p.src.map(|v| v as f32);
            self.images.push(ImageQuad {
                serial: p.image,
                z: p.z,
                inst: Instance { rect: [x, y, w, h], uv: [sx / iw, sy / ih, (sx + sw) / iw, (sy + sh) / ih], color: [255; 4], kind: COLOR },
            });
        }

        if let Some((width, min_lines, opacity)) = style.scrollbar
            && let Some(bar) = Scrollbar::of(term, area, pad, ch, min_lines) {
                let w = (width * style.scale).round().max(1.0);
                let a = (opacity.clamp(0.0, 1.0) * 255.0) as u8;
                self.rect(true, area.x + area.w - w, bar.handle_top(term.scroll), w, bar.handle, rgba(term.palette.fg, a));
            }
    }

    /// Draws this cell's part of a unicode placeholder image. Returns what
    /// the cell resolved to, which the next cell may continue.
    #[allow(clippy::too_many_arguments)]
    fn placeholder(
        &mut self,
        term: &Term,
        cell: &Cell,
        x: usize,
        prev: Option<PlaceholderCell>,
        px: f32,
        py: f32,
        cw: f32,
        ch: f32,
    ) -> Option<PlaceholderCell> {
        let mut marks = cell.extra.iter().flat_map(|e| e.chars()).map(graphics::diacritic_index);
        let (row, col, msb) = (marks.next().flatten(), marks.next().flatten(), marks.next().flatten());
        let cont = prev.filter(|p| p.x + 1 == x && p.fg == cell.attrs.fg && p.ul == cell.attrs.ul);
        let ph = match (row, col, cont) {
            (Some(r), Some(c), _) => PlaceholderCell { x, fg: cell.attrs.fg, ul: cell.attrs.ul, row: r, col: c, msb: msb.unwrap_or(0) },
            (r, None, Some(p)) if r.is_none_or(|r| r == p.row) => PlaceholderCell { x, col: p.col + 1, ..p },
            (r, c, _) => PlaceholderCell { x, fg: cell.attrs.fg, ul: cell.attrs.ul, row: r.unwrap_or(0), col: c.unwrap_or(0), msb: msb.unwrap_or(0) },
        };
        let id = color_id(ph.fg) | ph.msb << 24;
        let (img, p) = term.graphics.virtual_placement(id, color_id(ph.ul))?;
        if !self.textures.contains_key(&img.serial) || ph.row >= p.rows || ph.col >= p.cols {
            return Some(ph);
        }
        let [sx, sy, sw, sh] = p.src.map(|v| v as f32);
        let (box_w, box_h) = (p.cols as f32 * cw, p.rows as f32 * ch);
        let scale = (box_w / sw).min(box_h / sh);
        let (iw, ih) = (sw * scale, sh * scale);
        let (ix, iy) = ((box_w - iw) / 2.0, (box_h - ih) / 2.0);
        let (cx, cy) = (ph.col as f32 * cw, ph.row as f32 * ch);
        let (x0, x1) = (cx.max(ix), (cx + cw).min(ix + iw));
        let (y0, y1) = (cy.max(iy), (cy + ch).min(iy + ih));
        if x0 >= x1 || y0 >= y1 {
            return Some(ph);
        }
        let (tw, th) = (img.width as f32, img.height as f32);
        let u = |v: f32| (sx + (v - ix) / scale) / tw;
        let v = |w: f32| (sy + (w - iy) / scale) / th;
        self.images.push(ImageQuad {
            serial: img.serial,
            z: -1,
            inst: Instance {
                rect: [px + x0 - cx, py + y0 - cy, x1 - x0, y1 - y0],
                uv: [u(x0), v(y0), u(x1), v(y1)],
                color: [255; 4],
                kind: COLOR,
            },
        });
        Some(ph)
    }
}

unsafe fn setup_trail(gl: &glow::Context) -> Result<Trail, String> {
    unsafe {
        let program = gl.create_program()?;
        for (kind, src) in [(glow::VERTEX_SHADER, TRAIL_VERTEX), (glow::FRAGMENT_SHADER, TRAIL_FRAGMENT)] {
            let shader = gl.create_shader(kind)?;
            gl.shader_source(shader, src);
            gl.compile_shader(shader);
            if !gl.get_shader_compile_status(shader) {
                return Err(format!("trail shader: {}", gl.get_shader_info_log(shader)));
            }
            gl.attach_shader(program, shader);
        }
        gl.link_program(program);
        if !gl.get_program_link_status(program) {
            return Err(format!("trail program: {}", gl.get_program_info_log(program)));
        }
        let viewport = gl.get_uniform_location(program, "u_viewport");
        let color = gl.get_uniform_location(program, "u_color");
        let vao = gl.create_vertex_array()?;
        gl.bind_vertex_array(Some(vao));
        let vbo = gl.create_buffer()?;
        gl.bind_buffer(glow::ARRAY_BUFFER, Some(vbo));
        gl.enable_vertex_attrib_array(0);
        gl.vertex_attrib_pointer_f32(0, 2, glow::FLOAT, false, 8, 0);
        Ok(Trail { program, vao, vbo, viewport, color })
    }
}

unsafe fn setup(
    gl: &glow::Context,
) -> Result<(glow::Program, glow::VertexArray, glow::Buffer, glow::Texture, Option<glow::UniformLocation>), String> {
    unsafe {
        let program = gl.create_program()?;
        for (kind, src) in [(glow::VERTEX_SHADER, VERTEX), (glow::FRAGMENT_SHADER, FRAGMENT)] {
            let shader = gl.create_shader(kind)?;
            gl.shader_source(shader, src);
            gl.compile_shader(shader);
            if !gl.get_shader_compile_status(shader) {
                return Err(format!("shader: {}", gl.get_shader_info_log(shader)));
            }
            gl.attach_shader(program, shader);
        }
        gl.link_program(program);
        if !gl.get_program_link_status(program) {
            return Err(format!("program: {}", gl.get_program_info_log(program)));
        }
        gl.use_program(Some(program));
        let viewport_loc = gl.get_uniform_location(program, "u_viewport");
        let atlas_loc = gl.get_uniform_location(program, "u_atlas");
        gl.uniform_1_i32(atlas_loc.as_ref(), 0);

        let vao = gl.create_vertex_array()?;
        gl.bind_vertex_array(Some(vao));
        let vbo = gl.create_buffer()?;
        gl.bind_buffer(glow::ARRAY_BUFFER, Some(vbo));
        let stride = std::mem::size_of::<Instance>() as i32;
        gl.enable_vertex_attrib_array(0);
        gl.vertex_attrib_pointer_f32(0, 4, glow::FLOAT, false, stride, 0);
        gl.enable_vertex_attrib_array(1);
        gl.vertex_attrib_pointer_f32(1, 4, glow::FLOAT, false, stride, 16);
        gl.enable_vertex_attrib_array(2);
        gl.vertex_attrib_pointer_f32(2, 4, glow::UNSIGNED_BYTE, true, stride, 32);
        gl.enable_vertex_attrib_array(3);
        gl.vertex_attrib_pointer_f32(3, 1, glow::FLOAT, false, stride, 36);
        for i in 0..4 {
            gl.vertex_attrib_divisor(i, 1);
        }

        let texture = gl.create_texture()?;
        gl.bind_texture(glow::TEXTURE_2D, Some(texture));
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            glow::RGBA8 as i32,
            ATLAS as i32,
            ATLAS as i32,
            0,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(None),
        );
        gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MIN_FILTER, glow::NEAREST as i32);
        gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAG_FILTER, glow::NEAREST as i32);
        gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE as i32);
        gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE as i32);

        gl.enable(glow::BLEND);
        gl.blend_func(glow::ONE, glow::ONE_MINUS_SRC_ALPHA);
        Ok((program, vao, vbo, texture, viewport_loc))
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        let _ = self.egl.make_current(self.display, None, None, None);
        let _ = self.egl.destroy_surface(self.display, self.surface);
        let _ = self.egl.destroy_context(self.display, self.context);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    const W: u32 = 900;
    const H: u32 = 600;

    /// A renderer without a window, or None where there is no GPU driver.
    fn offscreen() -> Option<Renderer> {
        const SURFACELESS: egl::Enum = 0x31DD;
        let egl = egl::Instance::new(egl::Static);
        // SAFETY: the surfaceless platform takes no native display.
        let display = unsafe { egl.get_platform_display(SURFACELESS, std::ptr::null_mut(), &[egl::ATTRIB_NONE]) }.ok()?;
        Renderer::on(egl, display, egl::PBUFFER_BIT, W, H, |egl, config| {
            let attrs = [egl::WIDTH, W as i32, egl::HEIGHT, H as i32, egl::NONE];
            Ok((egl.create_pbuffer_surface(display, config, &attrs).map_err(|e| e.to_string())?, None))
        })
        .ok()
    }

    fn style(alpha: f32, shape: CursorShape) -> Style {
        Style {
            focused: true,
            cursor_visible: true,
            cursor_alpha: alpha,
            trail: None,
            cursor_shape: shape,
            cursor_color: None,
            cursor_text: Some(Rgb(17, 17, 17)),
            selection_fg: None,
            selection_bg: None,
            scale: 1.5,
            hover: None,
            url_color: None,
            scrollbar: None,
        }
    }

    fn frame(r: &mut Renderer, t: &Term, fonts: &mut Fonts, style: &Style, changed: bool) -> Vec<u8> {
        r.begin(t.palette.bg, 0.6);
        r.draw_term(1, t, fonts, style, Rect { x: 0.0, y: 0.0, w: W as f32, h: H as f32 }, 10.0, changed);
        let mut px = vec![0; (W * H * 4) as usize];
        unsafe {
            r.gl.read_pixels(0, 0, W as i32, H as i32, glow::RGBA, glow::UNSIGNED_BYTE, glow::PixelPackData::Slice(Some(&mut px)));
        }
        px
    }

    #[test]
    fn fading_matches_a_full_redraw() {
        let Some(mut r) = offscreen() else {
            eprintln!("skipped: no offscreen EGL");
            return;
        };
        let config = Config::default();
        let mut fonts = Fonts::new(&config.font, 10.0, 1.5).unwrap();
        let mut t = Term::new(60, 20, 100, config.colors.palette());
        let mut p = vte::Parser::new();
        let text = "\x1b[31mred \x1b[1;4;44mbold under\x1b[0m \x1b[4;58;5;3mcolored line\x1b[0m \x1b[7minverse\x1b[0m \x1b[9mstrike\x1b[0m wide \u{4e2d}\u{6587} e\u{301}\r\n";
        for _ in 0..8 {
            t.feed(&mut p, text.as_bytes());
        }
        for shape in [CursorShape::Block, CursorShape::Beam, CursorShape::Underline] {
            for x in 1..=55 {
                t.feed(&mut p, format!("\x1b[3;{x}H").as_bytes());
                frame(&mut r, &t, &mut fonts, &style(1.0, shape), true);
                for alpha in [0.7, 0.0, 0.31] {
                    let faded = frame(&mut r, &t, &mut fonts, &style(alpha, shape), false);
                    let full = frame(&mut r, &t, &mut fonts, &style(alpha, shape), true);
                    assert!(faded == full, "{shape:?} cursor in column {x} at {alpha}");
                }
            }
        }
        let before = frame(&mut r, &t, &mut fonts, &style(1.0, CursorShape::Block), true);
        assert!(before != frame(&mut r, &t, &mut fonts, &style(0.5, CursorShape::Block), false), "the cursor fades");
    }
}
