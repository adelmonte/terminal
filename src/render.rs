//! OpenGL ES 3 rendering through EGL: one instanced draw of rectangles and
//! glyphs from an atlas.

use std::collections::HashMap;
use std::ffi::c_void;

use glow::HasContext;
use khronos_egl as egl;
use smithay_client_toolkit::reexports::client::{protocol::wl_surface::WlSurface, Connection, Proxy};
use wayland_egl::WlEglSurface;

use crate::font::{Fonts, GlyphKey};
use crate::grid::{flags, Cell, Color};
use crate::term::{CursorShape, Point, Rgb, Term};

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

const SOLID: f32 = 0.0;
const MASK: f32 = 1.0;
const COLOR: f32 = 2.0;

#[repr(C)]
#[derive(Clone, Copy)]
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
    glyphs: HashMap<(GlyphKey, u32), Option<AtlasGlyph>>,
    full: bool,
}

impl Atlas {
    fn new() -> Atlas {
        Atlas { x: 0, y: 0, row_h: 0, glyphs: HashMap::new(), full: false }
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

pub struct Style {
    pub padding: f32,
    pub opacity: f32,
    pub focused: bool,
    pub cursor_visible: bool,
    pub cursor_shape: CursorShape,
    pub cursor_color: Option<Rgb>,
    pub cursor_text: Option<Rgb>,
    pub selection_fg: Option<Rgb>,
    pub selection_bg: Option<Rgb>,
    pub scale: f32,
}

pub struct Renderer {
    egl: egl::Instance<egl::Static>,
    display: egl::Display,
    context: egl::Context,
    surface: egl::Surface,
    wl_egl: WlEglSurface,
    gl: glow::Context,
    program: glow::Program,
    vao: glow::VertexArray,
    vbo: glow::Buffer,
    texture: glow::Texture,
    viewport_loc: Option<glow::UniformLocation>,
    atlas: Atlas,
    background: Option<(glow::Texture, u32, u32)>,
    bg: Vec<Instance>,
    fg: Vec<Instance>,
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
        egl.initialize(display).map_err(|e| format!("eglInitialize: {e}"))?;
        egl.bind_api(egl::OPENGL_ES_API).map_err(|e| format!("eglBindAPI: {e}"))?;
        let attrs = [
            egl::RED_SIZE, 8,
            egl::GREEN_SIZE, 8,
            egl::BLUE_SIZE, 8,
            egl::ALPHA_SIZE, 8,
            egl::SURFACE_TYPE, egl::WINDOW_BIT,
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
        let wl_egl = WlEglSurface::new(surface.id(), width as i32, height as i32).map_err(|e| format!("wl_egl_window: {e}"))?;
        // SAFETY: `wl_egl` outlives the EGL surface (both live in Renderer;
        // the surface is destroyed first in Drop).
        let egl_surface = unsafe { egl.create_window_surface(display, config, wl_egl.ptr() as egl::NativeWindowType, None) }
            .map_err(|e| format!("eglCreateWindowSurface: {e}"))?;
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
            atlas: Atlas::new(),
            background: None,
            bg: Vec::new(),
            fg: Vec::new(),
            width,
            height,
        })
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        if (width, height) != (self.width, self.height) {
            self.wl_egl.resize(width as i32, height as i32, 0, 0);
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

    /// Forgets rasterized glyphs (after a font size change).
    pub fn clear_glyphs(&mut self) {
        self.atlas = Atlas::new();
    }

    fn glyph(&mut self, fonts: &mut Fonts, key: GlyphKey, cells: u32) -> Option<AtlasGlyph> {
        if let Some(g) = self.atlas.glyphs.get(&(key, cells)) {
            return *g;
        }
        let entry = fonts.rasterize(key, cells).and_then(|img| {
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
            self.atlas.glyphs.insert((key, cells), entry);
        }
        entry
    }

    fn rect(&mut self, fg: bool, x: f32, y: f32, w: f32, h: f32, color: [u8; 4]) {
        let inst = Instance { rect: [x, y, w, h], uv: [0.0; 4], color, kind: SOLID };
        if fg { self.fg.push(inst) } else { self.bg.push(inst) }
    }

    /// Draws the terminal and presents the frame. The caller requests the
    /// frame callback before this commits.
    pub fn draw(&mut self, term: &Term, fonts: &mut Fonts, style: &Style) {
        for _ in 0..2 {
            self.build(term, fonts, style);
            if !self.atlas.full {
                break;
            }
            self.atlas = Atlas::new();
        }
        let bg = term.palette.bg;
        let a = style.opacity.clamp(0.0, 1.0);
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
            if let Some((tex, iw, ih)) = self.background {
                let (w, h) = (self.width as f32, self.height as f32);
                let quad = Instance {
                    rect: [0.0, 0.0, w, h],
                    uv: [0.0, 0.0, w / iw as f32, h / ih as f32],
                    color: [255; 4],
                    kind: COLOR,
                };
                let bytes = std::slice::from_raw_parts(&quad as *const Instance as *const u8, std::mem::size_of::<Instance>());
                gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, bytes, glow::STREAM_DRAW);
                gl.bind_texture(glow::TEXTURE_2D, Some(tex));
                gl.draw_arrays_instanced(glow::TRIANGLE_STRIP, 0, 4, 1);
            }
            let mut all = std::mem::take(&mut self.bg);
            all.extend_from_slice(&self.fg);
            let bytes = std::slice::from_raw_parts(all.as_ptr() as *const u8, std::mem::size_of_val(all.as_slice()));
            gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, bytes, glow::STREAM_DRAW);
            gl.bind_texture(glow::TEXTURE_2D, Some(self.texture));
            gl.draw_arrays_instanced(glow::TRIANGLE_STRIP, 0, 4, all.len() as i32);
            all.clear();
            self.bg = all;
        }
        let _ = self.egl.swap_buffers(self.display, self.surface);
    }

    fn build(&mut self, term: &Term, fonts: &mut Fonts, style: &Style) {
        self.bg.clear();
        self.fg.clear();
        self.atlas.full = false;
        let m = fonts.metrics;
        let (cw, ch) = (m.cell_w as f32, m.cell_h as f32);
        let pad = (style.padding * style.scale).round();
        let default_bg = term.palette.bg;
        let (cur_x, cur_y) = term.cursor();
        let show_cursor = style.cursor_visible && term.modes.cursor_visible && term.scroll == 0;
        let cursor_color = style.cursor_color.or(term.palette.cursor).unwrap_or(term.palette.fg);

        for y in 0..term.rows {
            let row = term.display_row(y);
            let line = term.display_line(y);
            let py = pad + y as f32 * ch;
            let blank = Cell::default();
            for x in 0..term.cols {
                let cell = row.cells.get(x).unwrap_or(&blank);
                let f = cell.attrs.flags;
                if f & flags::SPACER != 0 {
                    continue;
                }
                let wide = f & flags::WIDE != 0;
                let width = if wide { 2.0 } else { 1.0 };
                let px = pad + x as f32 * cw;
                let mut fg = term.resolve(cell.attrs.fg, true);
                let mut bg = term.resolve(cell.attrs.bg, false);
                let mut bg_set = cell.attrs.bg != Color::Default;
                if f & flags::INVERSE != 0 {
                    std::mem::swap(&mut fg, &mut bg);
                    bg_set = true;
                }
                if term.is_selected(Point { line, col: x }) {
                    match (style.selection_fg, style.selection_bg) {
                        (None, None) => std::mem::swap(&mut fg, &mut bg),
                        (sfg, sbg) => {
                            fg = sfg.unwrap_or(fg);
                            bg = sbg.unwrap_or(bg);
                        }
                    }
                    bg_set = true;
                }
                if f & flags::DIM != 0 {
                    fg = Rgb(
                        ((fg.0 as u16 + bg.0 as u16) / 2) as u8,
                        ((fg.1 as u16 + bg.1 as u16) / 2) as u8,
                        ((fg.2 as u16 + bg.2 as u16) / 2) as u8,
                    );
                }
                let is_cursor = show_cursor && x == cur_x && y == cur_y;
                let block = is_cursor && style.focused && style.cursor_shape == CursorShape::Block;
                if block {
                    bg = cursor_color;
                    bg_set = true;
                    fg = style.cursor_text.unwrap_or(default_bg);
                }
                if bg_set && (bg != default_bg || f & flags::INVERSE != 0 || block) {
                    self.rect(false, px, py, cw * width, ch, rgba(bg, 255));
                }
                if f & flags::HIDDEN == 0 {
                    let fs = (if f & flags::BOLD != 0 { crate::font::BOLD } else { 0 })
                        | (if f & flags::ITALIC != 0 { crate::font::ITALIC } else { 0 });
                    let chars = std::iter::once(cell.c).chain(cell.extra.iter().flat_map(|e| e.chars()));
                    for c in chars {
                        if c == ' ' {
                            continue;
                        }
                        let Some(key) = fonts.glyph(c, fs) else { continue };
                        let Some(g) = self.glyph(fonts, key, width as u32) else { continue };
                        let s = ATLAS as f32;
                        self.fg.push(Instance {
                            rect: [px + g.left as f32, py + m.baseline as f32 - g.top as f32, g.w as f32, g.h as f32],
                            uv: [g.x as f32 / s, g.y as f32 / s, (g.x + g.w) as f32 / s, (g.y + g.h) as f32 / s],
                            color: rgba(fg, 255),
                            kind: if g.color { COLOR } else { MASK },
                        });
                    }
                    let ul = cell.attrs.underline();
                    if ul != 0 {
                        let color = if cell.attrs.ul == Color::Default { fg } else { term.resolve(cell.attrs.ul, true) };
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
                if is_cursor && !block {
                    let t = (style.scale * 1.0).round().max(1.0);
                    let c = rgba(cursor_color, 255);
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
            }
        }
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
