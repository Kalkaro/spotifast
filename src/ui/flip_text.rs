//! Mechanical 3D rotating-rectangle ("flip / roll clock") text transitions.
//!
//! When a song title, artist line, or playback clock digit changes, the text
//! sits on the front face of a 3D rectangular prism that rotates 90 degrees
//! around its horizontal axis—tilting the old face up and away while the new
//! face rolls up from underneath along a shared beveled crease—rendered with
//! true perspective-correct OpenGL projection at the monitor's refresh rate.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use eframe::egui_glow::{self, ShaderVersion};
use eframe::glow::{self, HasContext};
use egui::{Align, Color32, FontId, Galley, Pos2, Rect, TextureId, pos2, vec2};

/// Duration of a track title / artist rotating-rectangle transition.
pub const LINE_DURATION: f64 = 0.52;
/// Stagger delay before the artist line begins tumbling after the title.
pub const SUBTITLE_STAGGER: f64 = 0.07;

const CONTINUOUS_HOLD_SECONDS: f64 = 2.0;
const TRACK_TRANSITION_SUPPRESSED_ID: &str = "track-transition-suppressed";

/// Marks whether track-switch animations (cover paint + flip text) should be
/// skipped for the current track because the switch happened off-screen or
/// while the window was unfocused/hidden.
pub fn set_track_transition_suppressed(ctx: &egui::Context, suppressed: bool) {
    ctx.data_mut(|data| data.insert_temp(egui::Id::unique(TRACK_TRANSITION_SUPPRESSED_ID), suppressed));
}

pub fn track_transition_suppressed(ctx: &egui::Context) -> bool {
    ctx.data(|data| {
        data.get_temp::<bool>(egui::Id::unique(TRACK_TRANSITION_SUPPRESSED_ID))
            .unwrap_or(false)
    })
}

const VERT_SRC: &str = r#"
#if NEW_SHADER_INTERFACE
    in vec4 a_clip_pos;
    in vec2 a_uv;
    in vec4 a_color;
    out vec2 v_uv;
    out vec4 v_color;
#else
    attribute vec4 a_clip_pos;
    attribute vec2 a_uv;
    attribute vec4 a_color;
    varying vec2 v_uv;
    varying vec4 v_color;
#endif

void main() {
    gl_Position = a_clip_pos;
    v_uv = a_uv;
    v_color = a_color;
}
"#;

const FRAG_SRC: &str = r#"
#ifdef GL_ES
    #if defined(GL_FRAGMENT_PRECISION_HIGH) && GL_FRAGMENT_PRECISION_HIGH == 1
        precision highp float;
    #else
        precision mediump float;
    #endif
#endif

#if NEW_SHADER_INTERFACE
    in vec2 v_uv;
    in vec4 v_color;
    out vec4 f_color;
    #define gl_FragColor f_color
    #define texture2D texture
#else
    varying vec2 v_uv;
    varying vec4 v_color;
#endif

uniform sampler2D u_font;

void main() {
    if (v_uv.x < 0.0) {
        gl_FragColor = v_color;
    } else {
        gl_FragColor = v_color * texture2D(u_font, v_uv);
    }
}
"#;

#[repr(C)]
#[derive(Clone, Copy)]
struct Vertex3D {
    clip_pos: [f32; 4],
    /// Negative x means untextured solid geometry (prism face / bevel / crease);
    /// non-negative values are pixel coordinates into egui's font atlas before
    /// paint-time normalization.
    uv: [f32; 2],
    /// Premultiplied gamma-space RGBA in 0..=1.
    color: [f32; 4],
}

struct FlipProgram {
    program: glow::Program,
    vbo: glow::Buffer,
    ebo: glow::Buffer,
    vao: Option<glow::VertexArray>,
    a_clip_pos: u32,
    a_uv: u32,
    a_color: u32,
    u_font: Option<glow::UniformLocation>,
}

unsafe impl Send for FlipProgram {}

impl FlipProgram {
    unsafe fn new(gl: &glow::Context) -> Result<Self, String> {
        let shader_version = ShaderVersion::get(gl);
        let version_decl = shader_version.version_declaration();
        let new_iface = shader_version.is_new_shader_interface() as i32;

        let vert_source = format!("{version_decl}\n#define NEW_SHADER_INTERFACE {new_iface}\n{VERT_SRC}");
        let frag_source = format!("{version_decl}\n#define NEW_SHADER_INTERFACE {new_iface}\n{FRAG_SRC}");

        let vert = unsafe { compile_shader(gl, glow::VERTEX_SHADER, &vert_source)? };
        let frag = match unsafe { compile_shader(gl, glow::FRAGMENT_SHADER, &frag_source) } {
            Ok(shader) => shader,
            Err(err) => {
                unsafe { gl.delete_shader(vert) };
                return Err(err);
            }
        };

        let program = unsafe { gl.create_program()? };
        unsafe {
            gl.attach_shader(program, vert);
            gl.attach_shader(program, frag);
            gl.link_program(program);
            gl.detach_shader(program, vert);
            gl.detach_shader(program, frag);
            gl.delete_shader(vert);
            gl.delete_shader(frag);
        }
        if !unsafe { gl.get_program_link_status(program) } {
            let log = unsafe { gl.get_program_info_log(program) };
            unsafe { gl.delete_program(program) };
            return Err(format!("flip text program link error: {log}"));
        }

        let a_clip_pos = unsafe { gl.get_attrib_location(program, "a_clip_pos") }
            .ok_or_else(|| "flip text shader missing a_clip_pos".to_owned())?;
        let a_uv = unsafe { gl.get_attrib_location(program, "a_uv") }
            .ok_or_else(|| "flip text shader missing a_uv".to_owned())?;
        let a_color = unsafe { gl.get_attrib_location(program, "a_color") }
            .ok_or_else(|| "flip text shader missing a_color".to_owned())?;
        let u_font = unsafe { gl.get_uniform_location(program, "u_font") };

        let vbo = unsafe { gl.create_buffer()? };
        let ebo = unsafe { gl.create_buffer()? };
        let vao = unsafe { gl.create_vertex_array().ok() };
        let stride = std::mem::size_of::<Vertex3D>() as i32;

        unsafe {
            if let Some(vao) = vao {
                gl.bind_vertex_array(Some(vao));
                gl.bind_buffer(glow::ARRAY_BUFFER, Some(vbo));
                gl.bind_buffer(glow::ELEMENT_ARRAY_BUFFER, Some(ebo));
                gl.enable_vertex_attrib_array(a_clip_pos);
                gl.vertex_attrib_pointer_f32(a_clip_pos, 4, glow::FLOAT, false, stride, 0);
                gl.enable_vertex_attrib_array(a_uv);
                gl.vertex_attrib_pointer_f32(a_uv, 2, glow::FLOAT, false, stride, 16);
                gl.enable_vertex_attrib_array(a_color);
                gl.vertex_attrib_pointer_f32(a_color, 4, glow::FLOAT, false, stride, 24);
                gl.bind_vertex_array(None);
                gl.bind_buffer(glow::ARRAY_BUFFER, None);
                gl.bind_buffer(glow::ELEMENT_ARRAY_BUFFER, None);
            }
        }

        Ok(Self {
            program,
            vbo,
            ebo,
            vao,
            a_clip_pos,
            a_uv,
            a_color,
            u_font,
        })
    }

    unsafe fn draw(
        &self,
        gl: &glow::Context,
        font_tex: glow::Texture,
        vertices: &[Vertex3D],
        indices: &[u32],
    ) {
        if vertices.is_empty() || indices.is_empty() {
            return;
        }
        let stride = std::mem::size_of::<Vertex3D>() as i32;
        unsafe {
            gl.use_program(Some(self.program));
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, Some(font_tex));
            gl.uniform_1_i32(self.u_font.as_ref(), 0);

            if let Some(vao) = self.vao {
                gl.bind_vertex_array(Some(vao));
            }
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(self.vbo));
            gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, slice_as_bytes(vertices), glow::STREAM_DRAW);
            gl.bind_buffer(glow::ELEMENT_ARRAY_BUFFER, Some(self.ebo));
            gl.buffer_data_u8_slice(glow::ELEMENT_ARRAY_BUFFER, slice_as_bytes(indices), glow::STREAM_DRAW);

            if self.vao.is_none() {
                gl.enable_vertex_attrib_array(self.a_clip_pos);
                gl.vertex_attrib_pointer_f32(self.a_clip_pos, 4, glow::FLOAT, false, stride, 0);
                gl.enable_vertex_attrib_array(self.a_uv);
                gl.vertex_attrib_pointer_f32(self.a_uv, 2, glow::FLOAT, false, stride, 16);
                gl.enable_vertex_attrib_array(self.a_color);
                gl.vertex_attrib_pointer_f32(self.a_color, 4, glow::FLOAT, false, stride, 24);
            }

            gl.draw_elements(glow::TRIANGLES, indices.len() as i32, glow::UNSIGNED_INT, 0);

            if self.vao.is_some() {
                gl.bind_vertex_array(None);
            } else {
                gl.disable_vertex_attrib_array(self.a_clip_pos);
                gl.disable_vertex_attrib_array(self.a_uv);
                gl.disable_vertex_attrib_array(self.a_color);
            }
            gl.bind_buffer(glow::ARRAY_BUFFER, None);
            gl.bind_buffer(glow::ELEMENT_ARRAY_BUFFER, None);
            gl.bind_texture(glow::TEXTURE_2D, None);
        }
    }

    unsafe fn destroy(&self, gl: &glow::Context) {
        unsafe {
            if let Some(vao) = self.vao {
                gl.delete_vertex_array(vao);
            }
            gl.delete_buffer(self.vbo);
            gl.delete_buffer(self.ebo);
            gl.delete_program(self.program);
        }
    }
}

unsafe fn compile_shader(
    gl: &glow::Context,
    shader_type: u32,
    source: &str,
) -> Result<glow::Shader, String> {
    let shader = unsafe { gl.create_shader(shader_type)? };
    unsafe {
        gl.shader_source(shader, source);
        gl.compile_shader(shader);
    }
    if !unsafe { gl.get_shader_compile_status(shader) } {
        let log = unsafe { gl.get_shader_info_log(shader) };
        unsafe { gl.delete_shader(shader) };
        return Err(format!("flip text shader compile error: {log}"));
    }
    Ok(shader)
}

fn slice_as_bytes<T>(slice: &[T]) -> &[u8] {
    unsafe { std::slice::from_raw_parts(slice.as_ptr().cast::<u8>(), std::mem::size_of_val(slice)) }
}

fn programs() -> &'static Mutex<HashMap<usize, Option<FlipProgram>>> {
    static PROGRAMS: OnceLock<Mutex<HashMap<usize, Option<FlipProgram>>>> = OnceLock::new();
    PROGRAMS.get_or_init(|| Mutex::new(HashMap::new()))
}

static SHADER_FAILED: AtomicBool = AtomicBool::new(false);

pub fn is_available() -> bool {
    !SHADER_FAILED.load(Ordering::Relaxed)
}

/// Releases the cached shader program for `gl` when the window exits.
#[allow(dead_code)]
pub fn destroy(gl: &glow::Context) {
    let key = std::ptr::from_ref(gl) as usize;
    let removed = programs()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(&key)
        .flatten();
    if let Some(program) = removed {
        unsafe { program.destroy(gl) };
    }
}

#[derive(Clone)]
struct FlipState {
    current: String,
    previous: Option<String>,
    started: f64,
    last_seen: f64,
    last_pass: u64,
}

/// Tracks a piece of text across frames and returns `Some((old_text, progress))`
/// while a rotating-rectangle transition is active (requesting repaints at the
/// monitor's refresh rate). Returns `None` once settled or when motion is off.
pub fn poll_transition(
    ctx: &egui::Context,
    id: egui::Id,
    text: &str,
    delay: f64,
    duration: f64,
    allow_animate: bool,
) -> Option<(String, f32)> {
    let now = ctx.input(|input| input.time);
    let pass = ctx.cumulative_pass_nr();
    let animate = allow_animate
        && !track_transition_suppressed(ctx)
        && ctx.input(|input| input.focused)
        && !crate::motion::reduced(ctx)
        && is_available();

    let mut state = ctx
        .data(|data| data.get_temp::<FlipState>(id))
        .unwrap_or_else(|| FlipState {
            current: text.to_owned(),
            previous: None,
            started: now,
            last_seen: now,
            last_pass: pass,
        });

    if state.current != text {
        let continuous = (now - state.last_seen < CONTINUOUS_HOLD_SECONDS)
            || (pass.saturating_sub(state.last_pass) <= 6);
        if animate && continuous {
            state.previous = Some(std::mem::replace(&mut state.current, text.to_owned()));
            state.started = now;
        } else {
            state.current = text.to_owned();
            state.previous = None;
            state.started = now;
        }
    }

    state.last_seen = now;
    state.last_pass = pass;

    let result = if !animate {
        state.previous = None;
        None
    } else if let Some(prev) = state.previous.clone() {
        let elapsed = (now - state.started).max(0.0);
        if elapsed < delay {
            ctx.request_repaint();
            Some((prev, 0.0))
        } else if elapsed < delay + duration {
            ctx.request_repaint();
            let progress = ((elapsed - delay) / duration).clamp(0.0, 1.0) as f32;
            Some((prev, progress))
        } else {
            state.previous = None;
            None
        }
    } else {
        None
    };

    ctx.data_mut(|data| data.insert_temp(id, state));
    result
}

/// Mechanical tumbler rotation angle in radians for normalized `t` in `[0, 1]`:
/// sweeps smoothly from `0` to `PI/2` with a subtle 2.9° mechanical lock-in
/// overshoot and settle, like a physical roller clock.
pub(crate) fn tumbler_angle(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    let turn = if t < 0.78 {
        let u = t / 0.78;
        let eased = if u < 0.5 {
            4.0 * u * u * u
        } else {
            1.0 - (-2.0 * u + 2.0).powi(3) * 0.5
        };
        eased * 1.032
    } else {
        let u = (t - 0.78) / 0.22;
        let settle = u * u * (3.0 - 2.0 * u);
        1.032 - 0.032 * settle
    };
    turn * std::f32::consts::FRAC_PI_2
}

/// Single-line truncated layout matching `theme::link` and `egui::Label::truncate`.
pub fn layout_single_line(
    painter: &egui::Painter,
    text: &str,
    font: FontId,
    color: Color32,
    max_width: f32,
) -> Arc<Galley> {
    if crate::bidi::is_rtl(text) {
        return crate::bidi::layout(
            painter,
            text,
            font,
            color,
            max_width,
            1,
            Some(crate::bidi::ELLIPSIS),
        );
    }
    let mut job = egui::text::LayoutJob::single_section(
        text.to_owned(),
        egui::TextFormat::simple(font, color),
    );
    job.wrap = egui::text::TextWrapping::truncate_at_width(max_width.max(1.0));
    painter.layout_job(job)
}

#[derive(Clone, Copy)]
struct Prism {
    center: Pos2,
    half_h: f32,
    focal: f32,
    viewport: Rect,
}

impl Prism {
    /// Projects a 2D point `(x, y)` lying on a prism face tilted by `angle`
    /// radians around the horizontal X-axis into homogeneous OpenGL clip space
    /// `(ndc_x * w, ndc_y * w, 0.0, w)` for exact perspective-correct rendering.
    fn project(&self, point: Pos2, angle: f32) -> [f32; 4] {
        let x_local = point.x - self.center.x;
        let y_local = point.y - self.center.y;
        let d = self.half_h;
        let (sin_a, cos_a) = angle.sin_cos();
        let y_rot = y_local * cos_a - d * sin_a;
        let z_rot = y_local * sin_a + d * cos_a;
        let denom = (self.focal - d).max(1.0);
        let w = ((self.focal - z_rot) / denom).max(0.15);
        let inv_w = 1.0 / w;
        let x_scr = self.center.x + x_local * inv_w;
        let y_scr = self.center.y + y_rot * inv_w;
        let ndc_x = ((x_scr - self.viewport.left()) / self.viewport.width()) * 2.0 - 1.0;
        let ndc_y = 1.0 - ((y_scr - self.viewport.top()) / self.viewport.height()) * 2.0;
        [ndc_x * w, ndc_y * w, 0.0, w]
    }
}

fn premul_rgba(color: Color32, light: f32, alpha_scale: f32) -> [f32; 4] {
    let [r, g, b, a] = color.to_array().map(|c| f32::from(c) / 255.0);
    let s = alpha_scale.clamp(0.0, 1.0);
    let a_out = a * s;
    let l = light.clamp(0.0, 1.25);
    [
        (r * l * s).min(a_out),
        (g * l * s).min(a_out),
        (b * l * s).min(a_out),
        a_out,
    ]
}

#[expect(clippy::too_many_arguments)]
fn push_galley_on_face(
    vertices: &mut Vec<Vertex3D>,
    indices: &mut Vec<u32>,
    prism: &Prism,
    galley: &Galley,
    origin: Pos2,
    fallback_color: Color32,
    angle: f32,
    opacity: f32,
) {
    let cos_facing = angle.cos().clamp(0.0, 1.0);
    if cos_facing <= 0.02 {
        return;
    }
    let light = (0.38 + 0.62 * cos_facing).clamp(0.30, 1.0);
    let alpha_scale = opacity * (cos_facing.powf(0.45));

    for row in &galley.rows {
        if row.visuals.mesh.is_empty() {
            continue;
        }
        let row_pos = origin + row.pos.to_vec2();
        let base = vertices.len() as u32;
        let row_has_color_glyphs = row.glyphs.iter().any(|glyph| glyph.is_color);

        indices.extend(row.visuals.mesh.indices.iter().map(|idx| idx + base));
        vertices.extend(row.visuals.mesh.vertices.iter().enumerate().map(|(i, v)| {
            let mut color = v.color;
            if color == Color32::PLACEHOLDER {
                color = fallback_color;
            }
            if row_has_color_glyphs && row.visuals.glyph_vertex_range.contains(&i) {
                let glyph_idx = row
                    .glyphs
                    .partition_point(|glyph| glyph.first_vertex as usize <= i);
                if glyph_idx
                    .checked_sub(1)
                    .and_then(|idx| row.glyphs.get(idx))
                    .is_some_and(|glyph| glyph.is_color && !glyph.uv_rect.is_nothing())
                {
                    color = Color32::from_white_alpha(color.a());
                }
            }
            let world_pos = row_pos + v.pos.to_vec2();
            Vertex3D {
                clip_pos: prism.project(world_pos, angle),
                // Store raw atlas pixel coordinates; normalized at paint time once
                // the frame's final font atlas dimensions are known.
                uv: [v.uv.x, v.uv.y],
                color: premul_rgba(color, light, alpha_scale),
            }
        }));
    }
}

/// Paints a borderless 3D rotating rectangular prism transitioning `old_galley` -> `new_galley`
/// inside `rect` (horizontally aligned by `align`) at normalized `progress` in `[0, 1]`.
#[expect(clippy::too_many_arguments)]
pub fn paint_flip_galleys(
    painter: &egui::Painter,
    ctx: &egui::Context,
    rect: Rect,
    align: Align,
    old_galley: &Galley,
    new_galley: &Galley,
    fallback_color: Color32,
    progress: f32,
    opacity: f32,
) {
    let progress = progress.clamp(0.0, 1.0);
    let angle = tumbler_angle(progress);

    let text_w = old_galley
        .size()
        .x
        .max(new_galley.size().x)
        .min(rect.width())
        .max(6.0);
    let card_h = (rect.height() + 2.0).max(16.0);

    let card_left = match align {
        Align::Min => rect.left(),
        Align::Center => rect.center().x - text_w * 0.5,
        Align::Max => rect.right() - text_w,
    };
    let face_rect = Rect::from_min_size(
        pos2(card_left, rect.center().y - card_h * 0.5),
        vec2(text_w, card_h),
    );
    // Expand the GL viewport slightly beyond the resting face so the rotating
    // 3D text never clips against the viewport edge.
    let viewport = face_rect.expand2(vec2(6.0, card_h * 0.45 + 4.0));

    let prism = Prism {
        center: face_rect.center(),
        half_h: card_h * 0.5,
        focal: card_h * 4.5,
        viewport,
    };

    let galley_origin = |galley: &Galley| -> Pos2 {
        let x = match align {
            Align::Min => rect.left(),
            Align::Center => rect.center().x - galley.size().x * 0.5,
            Align::Max => rect.right() - galley.size().x,
        };
        let y = rect.center().y - galley.size().y * 0.5;
        pos2(x, y)
    };

    let mut vertices = Vec::with_capacity(old_galley.num_vertices + new_galley.num_vertices);
    let mut indices = Vec::with_capacity(old_galley.num_indices + new_galley.num_indices);

    let old_angle = angle;
    let new_angle = angle - std::f32::consts::FRAC_PI_2;
    let show_old = old_angle < std::f32::consts::FRAC_PI_2 - 0.015;
    let show_new = new_angle > -std::f32::consts::FRAC_PI_2 + 0.015;

    // Draw the more-tilted (farther) face first, then the closer face on top.
    let old_first = old_angle.abs() >= new_angle.abs();
    let draw_old = |verts: &mut Vec<Vertex3D>, idxs: &mut Vec<u32>| {
        if show_old {
            push_galley_on_face(
                verts,
                idxs,
                &prism,
                old_galley,
                galley_origin(old_galley),
                fallback_color,
                old_angle,
                opacity,
            );
        }
    };
    let draw_new = |verts: &mut Vec<Vertex3D>, idxs: &mut Vec<u32>| {
        if show_new {
            push_galley_on_face(
                verts,
                idxs,
                &prism,
                new_galley,
                galley_origin(new_galley),
                fallback_color,
                new_angle,
                opacity,
            );
        }
    };

    if old_first {
        draw_old(&mut vertices, &mut indices);
        draw_new(&mut vertices, &mut indices);
    } else {
        draw_new(&mut vertices, &mut indices);
        draw_old(&mut vertices, &mut indices);
    }

    let ctx_clone = ctx.clone();
    let callback = egui_glow::CallbackFn::new(move |_info, painter| {
        let gl = painter.gl();
        let Some(font_tex) = painter.texture(TextureId::default()) else {
            return;
        };
        let [tex_w, tex_h] = ctx_clone.fonts(|fonts| fonts.font_image_resolution());
        let inv_w = 1.0 / (tex_w.max(1) as f32);
        let inv_h = 1.0 / (tex_h.max(1) as f32);
        let normalized: Vec<Vertex3D> = vertices
            .iter()
            .map(|v| {
                let uv = if v.uv[0] < 0.0 {
                    v.uv
                } else {
                    [v.uv[0] * inv_w, v.uv[1] * inv_h]
                };
                Vertex3D {
                    clip_pos: v.clip_pos,
                    uv,
                    color: v.color,
                }
            })
            .collect();

        let key = Arc::as_ptr(gl) as usize;
        let mut cache = programs()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = cache.entry(key).or_insert_with(|| {
            match unsafe { FlipProgram::new(gl) } {
                Ok(program) => Some(program),
                Err(err) => {
                    log::warn!("flip text shader unavailable: {err}");
                    SHADER_FAILED.store(true, Ordering::Relaxed);
                    None
                }
            }
        });
        if let Some(program) = entry.as_ref() {
            unsafe {
                program.draw(gl, font_tex, &normalized, &indices);
            }
        }
    });

    painter.add(egui::PaintCallback {
        rect: viewport,
        callback: Arc::new(callback),
    });
}

/// Paints a single-line text label that tumbles like a 3D rotating rectangle
/// whenever `text` changes. Returns `true` if the transition is currently
/// animating (so the caller can skip its normal static label paint).
#[expect(clippy::too_many_arguments)]
pub fn show_flip_line(
    painter: &egui::Painter,
    ctx: &egui::Context,
    id: egui::Id,
    rect: Rect,
    align: Align,
    text: &str,
    font: FontId,
    color: Color32,
    delay: f64,
    opacity: f32,
) -> bool {
    let Some((old_text, progress)) =
        poll_transition(ctx, id, text, delay, LINE_DURATION, true)
    else {
        return false;
    };
    let old_galley = layout_single_line(painter, &old_text, font.clone(), color, rect.width());
    let new_galley = layout_single_line(painter, text, font, color, rect.width());
    paint_flip_galleys(
        painter,
        ctx,
        rect,
        align,
        &old_galley,
        &new_galley,
        color,
        progress,
        opacity,
    );
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tumbler_angle_starts_flat_and_locks_flat() {
        assert!((tumbler_angle(0.0)).abs() < 1e-6);
        assert!((tumbler_angle(1.0) - std::f32::consts::FRAC_PI_2).abs() < 1e-5);
        assert!(tumbler_angle(0.5) > 0.3 && tumbler_angle(0.5) < std::f32::consts::FRAC_PI_2);
    }

    #[test]
    fn poll_transition_animates_while_focused_and_stops_when_settled() {
        let ctx = egui::Context::default();
        let id = egui::Id::unique("flip-test");

        let step = |time: f64, focused: bool, text: &str| {
            let mut res = None;
            let mut out = ctx.run_ui(
                egui::RawInput {
                    time: Some(time),
                    focused,
                    ..Default::default()
                },
                |ui| {
                    res = poll_transition(ui.ctx(), id, text, 0.0, LINE_DURATION, true);
                },
            );
            let delay = out
                .viewport_output
                .get(&egui::ViewportId::ROOT)
                .map_or(std::time::Duration::MAX, |v| v.repaint_delay);
            out.textures_delta.clear();
            (res, delay)
        };

        let (first, _) = step(1.0, true, "First Song");
        assert!(first.is_none());

        let (mid, delay) = step(1.05, true, "Second Song");
        assert_eq!(mid.as_ref().map(|(s, _)| s.as_str()), Some("First Song"));
        assert_eq!(delay, std::time::Duration::ZERO);

        let (half, delay_half) = step(1.05 + LINE_DURATION * 0.5, true, "Second Song");
        assert!(half.is_some());
        assert!((half.unwrap().1 - 0.5).abs() < 0.05);
        assert_eq!(delay_half, std::time::Duration::ZERO);

        let (done, _) = step(1.05 + LINE_DURATION + 0.05, true, "Second Song");
        assert!(done.is_none());
    }

    #[test]
    fn poll_transition_respects_reduced_motion_and_unfocused_window() {
        let ctx = egui::Context::default();
        let id = egui::Id::unique("flip-reduced-test");
        crate::motion::apply(&ctx, true);

        let mut res = None;
        let mut out = ctx.run_ui(
            egui::RawInput {
                time: Some(1.0),
                focused: true,
                ..Default::default()
            },
            |ui| {
                res = poll_transition(ui.ctx(), id, "Song A", 0.0, LINE_DURATION, true);
            },
        );
        out.textures_delta.clear();
        let mut out = ctx.run_ui(
            egui::RawInput {
                time: Some(1.1),
                focused: true,
                ..Default::default()
            },
            |ui| {
                res = poll_transition(ui.ctx(), id, "Song B", 0.0, LINE_DURATION, true);
            },
        );
        out.textures_delta.clear();
        assert!(res.is_none(), "reduced motion skips the flip");
    }

    #[test]
    fn poll_transition_skips_animation_when_track_switched_offscreen() {
        let ctx = egui::Context::default();
        let id = egui::Id::unique("flip-offscreen-test");

        let step = |time: f64, suppressed: bool, text: &str| {
            set_track_transition_suppressed(&ctx, suppressed);
            let mut res = None;
            let mut out = ctx.run_ui(
                egui::RawInput {
                    time: Some(time),
                    focused: true,
                    ..Default::default()
                },
                |ui| {
                    res = poll_transition(ui.ctx(), id, text, 0.0, LINE_DURATION, true);
                },
            );
            out.textures_delta.clear();
            res
        };

        assert!(step(1.0, false, "Song A").is_none());
        // Track switched off-screen, then window became visible + focused later:
        assert!(
            step(120.0, true, "Song B").is_none(),
            "off-screen switch snaps immediately without flipping on redraw"
        );
        // Subsequent on-screen switch animates normally from Song B -> Song C:
        let anim = step(120.2, false, "Song C");
        assert_eq!(anim.as_ref().map(|(s, _)| s.as_str()), Some("Song B"));
    }
}
