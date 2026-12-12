//! OpenGL fluid paint transition shader for album covers.
//!
//! Draws a smooth, refresh-rate-locked painterly dissolve between two already
//! uploaded egui cover textures (`from` -> `to`) using domain-warped FBM flow,
//! wet-paint UV advection, subtle pigment pooling along the active paint front,
//! and anti-aliased SDF rounded corners.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use eframe::egui_glow::{self, ShaderVersion};
use eframe::glow::{self, HasContext};
use egui::{Rect, TextureId};

/// Duration of the painterly cover-to-cover transition in seconds.
pub const TRANSITION_SECONDS: f64 = 0.80;

const VERT_SRC: &str = r#"
#if NEW_SHADER_INTERFACE
    in vec2 a_pos;
    out vec2 v_uv;
#else
    attribute vec2 a_pos;
    varying vec2 v_uv;
#endif

void main() {
    gl_Position = vec4(a_pos, 0.0, 1.0);
    v_uv = vec2(a_pos.x * 0.5 + 0.5, 0.5 - a_pos.y * 0.5);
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
    out vec4 f_color;
    #define gl_FragColor f_color
    #define texture2D texture
#else
    varying vec2 v_uv;
#endif

uniform sampler2D u_from;
uniform sampler2D u_to;
uniform vec4 u_uv_from;
uniform vec4 u_uv_to;
uniform float u_progress;
uniform float u_seed;
uniform vec2 u_size_px;
uniform float u_radius_px;
uniform float u_opacity;

float hash21(vec2 p) {
    p = fract(p * vec2(127.1, 311.7));
    p += dot(p, p + 34.23);
    return fract(p.x * p.y);
}

float value_noise(vec2 p) {
    vec2 i = floor(p);
    vec2 f = fract(p);
    vec2 u = f * f * (3.0 - 2.0 * f);
    float a = hash21(i);
    float b = hash21(i + vec2(1.0, 0.0));
    float c = hash21(i + vec2(0.0, 1.0));
    float d = hash21(i + vec2(1.0, 1.0));
    return mix(mix(a, b, u.x), mix(c, d, u.x), u.y);
}

float fbm(vec2 p) {
    float value = 0.0;
    float amp = 0.5;
    mat2 rot = mat2(0.80, 0.60, -0.60, 0.80);
    for (int i = 0; i < 4; i++) {
        value += amp * value_noise(p);
        p = rot * p * 2.03 + vec2(13.7, 7.3);
        amp *= 0.5;
    }
    return value;
}

float ease_in_out_cubic(float t) {
    return t < 0.5
        ? 4.0 * t * t * t
        : 1.0 - pow(-2.0 * t + 2.0, 3.0) * 0.5;
}

vec2 map_crop(vec4 crop, vec2 uv) {
    return mix(crop.xy, crop.zw, clamp(uv, 0.0, 1.0));
}

void main() {
    // Crisp anti-aliased rounded-rectangle SDF matching egui's CornerRadius.
    vec2 local_px = (v_uv - 0.5) * u_size_px;
    vec2 half_size = 0.5 * u_size_px;
    float r = min(u_radius_px, min(half_size.x, half_size.y));
    vec2 q_sdf = abs(local_px) - (half_size - vec2(r));
    float dist = length(max(q_sdf, 0.0)) + min(max(q_sdf.x, q_sdf.y), 0.0) - r;
    float shape_alpha = 1.0 - smoothstep(-0.6, 0.6, dist);
    if (shape_alpha <= 0.001) {
        discard;
    }

    float p = clamp(u_progress, 0.0, 1.0);
    float t = ease_in_out_cubic(p);
    float bell = sin(p * 3.14159265);

    // Seeded brush-wash direction and noise origin so every track paints uniquely.
    float angle = u_seed * 6.2831853;
    vec2 wash_dir = vec2(cos(angle), sin(angle));
    vec2 seed_offset = vec2(u_seed * 17.3, fract(u_seed * 7.13) * 19.7);

    // Two-stage domain-warped FBM for swirling oil / watercolor paint eddies.
    vec2 np = v_uv * 2.6 + seed_offset;
    vec2 flow_q = vec2(
        fbm(np + vec2(0.0, 0.0)),
        fbm(np + vec2(5.2, 1.3))
    );
    vec2 warp_shift = vec2(0.38 * p, -0.26 * p);
    float fluid = fbm(np + 1.65 * flow_q + warp_shift);
    float fluid_ridge = fbm(np + 1.65 * flow_q + warp_shift + wash_dir * 0.14);
    float tooth = value_noise(v_uv * 18.0 + flow_q * 2.2 + seed_offset);

    // Combine organic directional sweep with warped fluid turbulence & paper tooth.
    float sweep = clamp(dot(v_uv - 0.5, wash_dir) * 0.72 + 0.5, 0.0, 1.0);
    float paint_field = clamp(sweep * 0.36 + fluid * 0.56 + tooth * 0.08, 0.0, 1.0);

    // Threshold sweeps cleanly past both [0, 1] ends so p=0 is 100% old, p=1 is 100% new.
    float feather = 0.13 + 0.04 * tooth;
    float threshold = mix(-0.20, 1.20, t);
    float reveal = 1.0 - smoothstep(threshold - feather, threshold + feather, paint_field);

    // Active wet-paint mixing front (peaks at 1.0 where reveal == 0.5).
    float front = 4.0 * reveal * (1.0 - reveal);

    // Curl-like fluid swirl vector for wet-paint UV advection.
    vec2 curl = vec2(flow_q.y - 0.5, -(flow_q.x - 0.5)) * 1.35 + wash_dir * 0.28;
    vec2 uv_from = v_uv + curl * (0.045 * reveal + 0.075 * front) * bell;
    vec2 uv_to = v_uv - curl * (0.045 * (1.0 - reveal) + 0.075 * front) * bell;

    // Subtle 2-tap painterly brush smear along the active wet boundary.
    vec2 smear = curl * (0.015 * front * bell);
    vec3 col_from = mix(
        texture2D(u_from, map_crop(u_uv_from, uv_from)).rgb,
        texture2D(u_from, map_crop(u_uv_from, uv_from + smear)).rgb,
        0.45 * front * bell
    );
    vec3 col_to = mix(
        texture2D(u_to, map_crop(u_uv_to, uv_to)).rgb,
        texture2D(u_to, map_crop(u_uv_to, uv_to - smear)).rgb,
        0.45 * front * bell
    );

    vec3 mixed = mix(col_from, col_to, reveal);

    // Wet watercolor pigment richness & gentle impasto specular ridge along the front.
    float wet = front * bell;
    float luma = dot(mixed, vec3(0.2126, 0.7152, 0.0722));
    mixed = mix(vec3(luma), mixed, 1.0 + 0.22 * wet);
    float ridge = clamp((fluid - fluid_ridge) * 3.0, -0.45, 0.45);
    mixed += vec3(0.065 * ridge * wet);
    mixed = clamp(mixed, 0.0, 1.0);

    float alpha = shape_alpha * u_opacity;
    gl_FragColor = vec4(mixed * alpha, alpha);
}
"#;

struct PaintProgram {
    program: glow::Program,
    vbo: glow::Buffer,
    vao: Option<glow::VertexArray>,
    a_pos: u32,
    u_from: Option<glow::UniformLocation>,
    u_to: Option<glow::UniformLocation>,
    u_uv_from: Option<glow::UniformLocation>,
    u_uv_to: Option<glow::UniformLocation>,
    u_progress: Option<glow::UniformLocation>,
    u_seed: Option<glow::UniformLocation>,
    u_size_px: Option<glow::UniformLocation>,
    u_radius_px: Option<glow::UniformLocation>,
    u_opacity: Option<glow::UniformLocation>,
}

// OpenGL handles are opaque IDs/pointers only touched on the GL thread inside
// egui_glow's paint callback or on_exit.
unsafe impl Send for PaintProgram {}

impl PaintProgram {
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
            return Err(format!("cover paint program link error: {log}"));
        }

        let a_pos = unsafe { gl.get_attrib_location(program, "a_pos") }.ok_or_else(|| {
            unsafe { gl.delete_program(program) };
            "cover paint shader missing a_pos".to_owned()
        })?;

        let quad: [f32; 8] = [-1.0, 1.0, 1.0, 1.0, -1.0, -1.0, 1.0, -1.0];
        let vbo = unsafe { gl.create_buffer()? };
        let vao = unsafe { gl.create_vertex_array().ok() };
        unsafe {
            if let Some(vao) = vao {
                gl.bind_vertex_array(Some(vao));
            }
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(vbo));
            gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, floats_as_bytes(&quad), glow::STATIC_DRAW);
            if vao.is_some() {
                gl.enable_vertex_attrib_array(a_pos);
                gl.vertex_attrib_pointer_f32(a_pos, 2, glow::FLOAT, false, 8, 0);
                gl.bind_vertex_array(None);
            }
            gl.bind_buffer(glow::ARRAY_BUFFER, None);
        }

        let u_from = unsafe { gl.get_uniform_location(program, "u_from") };
        let u_to = unsafe { gl.get_uniform_location(program, "u_to") };
        let u_uv_from = unsafe { gl.get_uniform_location(program, "u_uv_from") };
        let u_uv_to = unsafe { gl.get_uniform_location(program, "u_uv_to") };
        let u_progress = unsafe { gl.get_uniform_location(program, "u_progress") };
        let u_seed = unsafe { gl.get_uniform_location(program, "u_seed") };
        let u_size_px = unsafe { gl.get_uniform_location(program, "u_size_px") };
        let u_radius_px = unsafe { gl.get_uniform_location(program, "u_radius_px") };
        let u_opacity = unsafe { gl.get_uniform_location(program, "u_opacity") };

        Ok(Self {
            program,
            vbo,
            vao,
            a_pos,
            u_from,
            u_to,
            u_uv_from,
            u_uv_to,
            u_progress,
            u_seed,
            u_size_px,
            u_radius_px,
            u_opacity,
        })
    }

    #[expect(clippy::too_many_arguments)]
    unsafe fn draw(
        &self,
        gl: &glow::Context,
        from_tex: glow::Texture,
        to_tex: glow::Texture,
        uv_from: Rect,
        uv_to: Rect,
        progress: f32,
        seed: f32,
        size_px: [f32; 2],
        radius_px: f32,
        opacity: f32,
    ) {
        unsafe {
            gl.use_program(Some(self.program));

            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, Some(from_tex));
            gl.uniform_1_i32(self.u_from.as_ref(), 0);

            gl.active_texture(glow::TEXTURE1);
            gl.bind_texture(glow::TEXTURE_2D, Some(to_tex));
            gl.uniform_1_i32(self.u_to.as_ref(), 1);

            gl.uniform_4_f32(
                self.u_uv_from.as_ref(),
                uv_from.min.x,
                uv_from.min.y,
                uv_from.max.x,
                uv_from.max.y,
            );
            gl.uniform_4_f32(
                self.u_uv_to.as_ref(),
                uv_to.min.x,
                uv_to.min.y,
                uv_to.max.x,
                uv_to.max.y,
            );
            gl.uniform_1_f32(self.u_progress.as_ref(), progress);
            gl.uniform_1_f32(self.u_seed.as_ref(), seed);
            gl.uniform_2_f32(self.u_size_px.as_ref(), size_px[0], size_px[1]);
            gl.uniform_1_f32(self.u_radius_px.as_ref(), radius_px);
            gl.uniform_1_f32(self.u_opacity.as_ref(), opacity);

            if let Some(vao) = self.vao {
                gl.bind_vertex_array(Some(vao));
            } else {
                gl.bind_buffer(glow::ARRAY_BUFFER, Some(self.vbo));
                gl.enable_vertex_attrib_array(self.a_pos);
                gl.vertex_attrib_pointer_f32(self.a_pos, 2, glow::FLOAT, false, 8, 0);
            }

            gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);

            if self.vao.is_some() {
                gl.bind_vertex_array(None);
            } else {
                gl.disable_vertex_attrib_array(self.a_pos);
                gl.bind_buffer(glow::ARRAY_BUFFER, None);
            }
            gl.active_texture(glow::TEXTURE1);
            gl.bind_texture(glow::TEXTURE_2D, None);
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, None);
        }
    }

    unsafe fn destroy(&self, gl: &glow::Context) {
        unsafe {
            if let Some(vao) = self.vao {
                gl.delete_vertex_array(vao);
            }
            gl.delete_buffer(self.vbo);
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
        return Err(format!("cover paint shader compile error: {log}"));
    }
    Ok(shader)
}

fn floats_as_bytes(floats: &[f32]) -> &[u8] {
    unsafe { std::slice::from_raw_parts(floats.as_ptr().cast::<u8>(), std::mem::size_of_val(floats)) }
}

fn programs() -> &'static Mutex<HashMap<usize, Option<PaintProgram>>> {
    static PROGRAMS: OnceLock<Mutex<HashMap<usize, Option<PaintProgram>>>> = OnceLock::new();
    PROGRAMS.get_or_init(|| Mutex::new(HashMap::new()))
}

static SHADER_FAILED: AtomicBool = AtomicBool::new(false);

/// Whether the cover paint shader is available for use.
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

/// Deterministic seed in `[0.0, 1.0)` from two URLs so each transition chooses
/// its own organic paint sweep direction and noise field.
pub fn transition_seed(from: &str, to: &str) -> f32 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in from.bytes().chain([0xff]).chain(to.bytes()) {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    ((hash >> 40) as f32) / ((1u32 << 24) as f32)
}

/// Schedules the OpenGL paint-transition callback over `rect`.
#[expect(clippy::too_many_arguments)]
pub fn paint_transition(
    ui: &egui::Ui,
    rect: Rect,
    radius: f32,
    from_tex: TextureId,
    uv_from: Rect,
    to_tex: TextureId,
    uv_to: Rect,
    progress: f32,
    seed: f32,
) {
    let opacity = ui.opacity();
    let progress = progress.clamp(0.0, 1.0);
    let callback = egui_glow::CallbackFn::new(move |info, painter| {
        let gl = painter.gl();
        let Some(gl_from) = painter.texture(from_tex) else {
            return;
        };
        let Some(gl_to) = painter.texture(to_tex) else {
            return;
        };
        let viewport = info.viewport_in_pixels();
        let size_px = [
            (viewport.width_px as f32).max(1.0),
            (viewport.height_px as f32).max(1.0),
        ];
        let radius_px = radius * info.pixels_per_point;
        let key = Arc::as_ptr(gl) as usize;
        let mut cache = programs()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = cache.entry(key).or_insert_with(|| {
            match unsafe { PaintProgram::new(gl) } {
                Ok(program) => Some(program),
                Err(err) => {
                    log::warn!("cover paint shader unavailable: {err}");
                    SHADER_FAILED.store(true, Ordering::Relaxed);
                    None
                }
            }
        });
        if let Some(program) = entry.as_ref() {
            unsafe {
                program.draw(
                    gl,
                    gl_from,
                    gl_to,
                    uv_from,
                    uv_to,
                    progress,
                    seed,
                    size_px,
                    radius_px,
                    opacity,
                );
            }
        }
    });

    ui.painter().add(egui::PaintCallback {
        rect,
        callback: Arc::new(callback),
    });
}
