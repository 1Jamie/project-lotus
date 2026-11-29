use std::time::{Duration, Instant};

use glow::HasContext;
use serde::Serialize;

pub const PROBE_W: usize = 32;
pub const PROBE_H: usize = 18;
pub const PROBE_PIXELS: usize = PROBE_W * PROBE_H;
pub const PROBE_BYTES: usize = PROBE_PIXELS * 4;

const GL_TEXTURE_EXTERNAL_OES: u32 = 0x8D65;
const NOISE_FLOOR: f32 = 0.012;
const ACTIVE_CELL_THRESHOLD: f32 = 0.035;
const DEFAULT_INTERVAL_MS: u32 = 250;
const MIN_INTERVAL_MS: u32 = 100;
const MAX_INTERVAL_MS: u32 = 2000;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GameActivitySignals {
    pub mean_delta: f32,
    pub delta_variance: f32,
    pub concentration: f32,
    pub peak_delta: f32,
    pub active_ratio: f32,
    pub brightness: f32,
    pub brightness_change: f32,
    pub centroid_x: f32,
    pub centroid_y: f32,
    pub centroid_confidence: f32,
    pub persistence: f32,
    pub static_frame: bool,
    pub sample_seq: u64,
}

#[derive(Debug, Clone)]
pub struct SignalExtractor {
    prev_rgba: Option<[u8; PROBE_BYTES]>,
    prev_brightness: f32,
    persistence: f32,
    last_centroid: (f32, f32),
    sample_seq: u64,
}

impl Default for SignalExtractor {
    fn default() -> Self {
        Self::new()
    }
}

impl SignalExtractor {
    pub fn new() -> Self {
        Self {
            prev_rgba: None,
            prev_brightness: 0.0,
            persistence: 0.0,
            last_centroid: (0.5, 0.5),
            sample_seq: 0,
        }
    }

    pub fn reset(&mut self) {
        self.prev_rgba = None;
        self.prev_brightness = 0.0;
        self.persistence = 0.0;
        self.last_centroid = (0.5, 0.5);
        self.sample_seq = 0;
    }

    #[inline]
    fn cell_luma(r: u8, g: u8, b: u8) -> f32 {
        (0.2126 * r as f32 + 0.7152 * g as f32 + 0.0722 * b as f32) / 255.0
    }

    pub fn ingest_rgba(&mut self, rgba: &[u8; PROBE_BYTES], dt_secs: f32) -> GameActivitySignals {
        self.sample_seq = self.sample_seq.wrapping_add(1);

        let mut luma_sum = 0.0f32;
        for i in 0..PROBE_PIXELS {
            let off = i * 4;
            luma_sum += Self::cell_luma(rgba[off], rgba[off + 1], rgba[off + 2]);
        }
        let brightness = (luma_sum / PROBE_PIXELS as f32).clamp(0.0, 1.0);

        let Some(prev) = self.prev_rgba.as_ref() else {
            self.prev_rgba = Some(*rgba);
            self.prev_brightness = brightness;
            return GameActivitySignals {
                mean_delta: 0.0,
                delta_variance: 0.0,
                concentration: 0.0,
                peak_delta: 0.0,
                active_ratio: 0.0,
                brightness,
                brightness_change: 0.0,
                centroid_x: self.last_centroid.0,
                centroid_y: self.last_centroid.1,
                centroid_confidence: 0.0,
                persistence: self.persistence,
                static_frame: false,
                sample_seq: self.sample_seq,
            };
        };

        let mut sum_eff = 0.0f32;
        let mut sum_eff_sq = 0.0f32;
        let mut max_eff = 0.0f32;
        let mut active_cells: usize = 0;
        let mut w_sum = 0.0f32;
        let mut wx = 0.0f32;
        let mut wy = 0.0f32;

        for y in 0..PROBE_H {
            let cy = (y as f32 + 0.5) / PROBE_H as f32;
            for x in 0..PROBE_W {
                let idx = y * PROBE_W + x;
                let off = idx * 4;
                let dr = (rgba[off] as f32 - prev[off] as f32).abs() / 255.0;
                let dg = (rgba[off + 1] as f32 - prev[off + 1] as f32).abs() / 255.0;
                let db = (rgba[off + 2] as f32 - prev[off + 2] as f32).abs() / 255.0;
                let delta = 0.2126 * dr + 0.7152 * dg + 0.0722 * db;
                let eff = (delta - NOISE_FLOOR).max(0.0);

                sum_eff += eff;
                sum_eff_sq += eff * eff;
                if eff > max_eff {
                    max_eff = eff;
                }
                if eff > ACTIVE_CELL_THRESHOLD {
                    active_cells += 1;
                }
                if eff > 0.0 {
                    let w = eff * eff;
                    let cx = (x as f32 + 0.5) / PROBE_W as f32;
                    w_sum += w;
                    wx += w * cx;
                    wy += w * cy;
                }
            }
        }

        let mean_delta = (sum_eff / PROBE_PIXELS as f32).clamp(0.0, 1.0);
        let mean_sq = sum_eff_sq / PROBE_PIXELS as f32;
        let delta_variance = (mean_sq - mean_delta * mean_delta).max(0.0);
        let std_dev = delta_variance.sqrt();
        let active_ratio = (active_cells as f32 / PROBE_PIXELS as f32).clamp(0.0, 1.0);
        let concentration = if mean_delta > 0.001 {
            (std_dev / (mean_delta + 0.015) / 3.5).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let brightness_change = (brightness - self.prev_brightness).clamp(-1.0, 1.0);

        let blinker = active_cells < 2 && mean_delta < 0.004 && brightness_change.abs() < 0.04;
        let (centroid_x, centroid_y, centroid_confidence) = if !blinker && w_sum > 1e-6 {
            let cx = (wx / w_sum).clamp(0.0, 1.0);
            let cy = (wy / w_sum).clamp(0.0, 1.0);
            self.last_centroid = (cx, cy);
            let conf = (w_sum * 20.0).clamp(0.0, 1.0);
            (cx, cy, conf)
        } else {
            (self.last_centroid.0, self.last_centroid.1, 0.0)
        };

        let inst_active = if blinker {
            0.0
        } else {
            ((mean_delta - 0.008).max(0.0) * 9.0 + (brightness_change.abs() - 0.04).max(0.0) * 1.5)
                .clamp(0.0, 1.0)
        };
        let dt = dt_secs.clamp(0.001, 2.0);
        let tau = if inst_active > self.persistence { 2.2 } else { 3.5 };
        let alpha = 1.0 - (-dt / tau).exp();
        self.persistence = (self.persistence + (inst_active - self.persistence) * alpha).clamp(0.0, 1.0);

        self.prev_rgba = Some(*rgba);
        self.prev_brightness = brightness;

        GameActivitySignals {
            mean_delta,
            delta_variance,
            concentration,
            peak_delta: max_eff.clamp(0.0, 1.0),
            active_ratio,
            brightness,
            brightness_change,
            centroid_x,
            centroid_y,
            centroid_confidence,
            persistence: self.persistence,
            static_frame: false,
            sample_seq: self.sample_seq,
        }
    }

    pub fn ingest_static(&mut self, dt_secs: f32) -> GameActivitySignals {
        self.sample_seq = self.sample_seq.wrapping_add(1);
        let dt = dt_secs.clamp(0.001, 2.0);
        let alpha = 1.0 - (-dt / 3.5).exp();
        self.persistence = (self.persistence * (1.0 - alpha)).clamp(0.0, 1.0);

        GameActivitySignals {
            mean_delta: 0.0,
            delta_variance: 0.0,
            concentration: 0.0,
            peak_delta: 0.0,
            active_ratio: 0.0,
            brightness: self.prev_brightness,
            brightness_change: 0.0,
            centroid_x: self.last_centroid.0,
            centroid_y: self.last_centroid.1,
            centroid_confidence: 0.0,
            persistence: self.persistence,
            static_frame: true,
            sample_seq: self.sample_seq,
        }
    }
}

const PROBE_FS_2D: &str = r#"#version 330 core
in vec2 v_uv;
out vec4 f_color;

uniform sampler2D u_texture;
uniform int u_flip_y;

void main() {
    vec2 base_uv = (u_flip_y != 0) ? vec2(v_uv.x, 1.0 - v_uv.y) : v_uv;
    vec2 cell = vec2(1.0 / 32.0, 1.0 / 18.0);
    vec2 origin = floor(base_uv / cell) * cell;
    vec3 sum = vec3(0.0);
    for (int iy = 0; iy < 4; iy++) {
        for (int ix = 0; ix < 4; ix++) {
            vec2 off = (vec2(float(ix), float(iy)) + 0.5) * 0.25 * cell;
            sum += texture(u_texture, clamp(origin + off, vec2(0.0005), vec2(0.9995))).rgb;
        }
    }
    f_color = vec4(sum * (1.0 / 16.0), 1.0);
}
"#;

const PROBE_FS_OES: &str = r#"#version 330 core
#extension GL_OES_EGL_image_external_essl3 : enable
#extension GL_OES_EGL_image_external : require
in vec2 v_uv;
out vec4 f_color;

uniform samplerExternalOES u_texture;
uniform int u_flip_y;

void main() {
    vec2 base_uv = (u_flip_y != 0) ? vec2(v_uv.x, 1.0 - v_uv.y) : v_uv;
    vec2 cell = vec2(1.0 / 32.0, 1.0 / 18.0);
    vec2 origin = floor(base_uv / cell) * cell;
    vec3 sum = vec3(0.0);
    for (int iy = 0; iy < 4; iy++) {
        for (int ix = 0; ix < 4; ix++) {
            vec2 off = (vec2(float(ix), float(iy)) + 0.5) * 0.25 * cell;
            sum += texture(u_texture, clamp(origin + off, vec2(0.0005), vec2(0.9995))).rgb;
        }
    }
    f_color = vec4(sum * (1.0 / 16.0), 1.0);
}
"#;

struct PendingReadback {
    fence: glow::Fence,
}

struct ProbeGlResources {
    fbo: glow::NativeFramebuffer,
    tex: glow::NativeTexture,
    pbos: [glow::NativeBuffer; 2],
    prog_2d: glow::Program,
    u_flip_2d: Option<glow::UniformLocation>,
    prog_oes: Option<glow::Program>,
    u_flip_oes: Option<glow::UniformLocation>,
}

pub struct GameActivityProbe {
    enabled: bool,
    interval: Duration,
    gl_res: Option<ProbeGlResources>,
    gl_init_failed: bool,
    pending: [Option<PendingReadback>; 2],
    next_write: usize,
    next_read: usize,
    last_capture_at: Option<Instant>,
    last_emit_at: Option<Instant>,
    last_captured_frame_counter: Option<u64>,
    extractor: SignalExtractor,
}

impl Default for GameActivityProbe {
    fn default() -> Self {
        Self::new()
    }
}

impl GameActivityProbe {
    pub fn new() -> Self {
        Self {
            enabled: false,
            interval: Duration::from_millis(DEFAULT_INTERVAL_MS as u64),
            gl_res: None,
            gl_init_failed: false,
            pending: [None, None],
            next_write: 0,
            next_read: 0,
            last_capture_at: None,
            last_emit_at: None,
            last_captured_frame_counter: None,
            extractor: SignalExtractor::new(),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn enable(&mut self, interval_ms: Option<u32>) {
        let clamped = interval_ms
            .unwrap_or(DEFAULT_INTERVAL_MS)
            .clamp(MIN_INTERVAL_MS, MAX_INTERVAL_MS);
        self.interval = Duration::from_millis(clamped as u64);
        if !self.enabled {
            self.enabled = true;
            self.extractor.reset();
            self.last_capture_at = None;
            self.last_emit_at = None;
            self.last_captured_frame_counter = None;
        }
    }

    pub fn disable(&mut self, gl: &glow::Context) {
        self.enabled = false;
        self.clear_pending(gl);
        self.extractor.reset();
        self.last_capture_at = None;
        self.last_emit_at = None;
        self.last_captured_frame_counter = None;
    }

    pub fn destroy(&mut self, gl: &glow::Context) {
        self.disable(gl);
        if let Some(res) = self.gl_res.take() {
            unsafe {
                gl.delete_framebuffer(res.fbo);
                gl.delete_texture(res.tex);
                gl.delete_buffer(res.pbos[0]);
                gl.delete_buffer(res.pbos[1]);
                gl.delete_program(res.prog_2d);
                if let Some(prog) = res.prog_oes {
                    gl.delete_program(prog);
                }
            }
        }
        self.gl_init_failed = false;
    }

    fn clear_pending(&mut self, gl: &glow::Context) {
        for slot in &mut self.pending {
            if let Some(p) = slot.take() {
                unsafe { gl.delete_sync(p.fence) };
            }
        }
        self.next_write = 0;
        self.next_read = 0;
    }

    fn ensure_gl(&mut self, gl: &glow::Context, comp_vs: Option<glow::Shader>) -> bool {
        if self.gl_res.is_some() {
            return true;
        }
        if self.gl_init_failed {
            return false;
        }
        let Some(vs) = comp_vs else {
            return false;
        };

        unsafe {
            let Some(prog_2d) = link_probe_program(gl, vs, PROBE_FS_2D, "2D") else {
                self.gl_init_failed = true;
                return false;
            };
            let u_flip_2d = gl.get_uniform_location(prog_2d, "u_flip_y");
            if let Some(u_tex) = gl.get_uniform_location(prog_2d, "u_texture") {
                gl.use_program(Some(prog_2d));
                gl.uniform_1_i32(Some(&u_tex), 0);
                gl.use_program(None);
            }

            let prog_oes = link_probe_program(gl, vs, PROBE_FS_OES, "OES");
            let u_flip_oes = prog_oes.and_then(|p| {
                let loc = gl.get_uniform_location(p, "u_flip_y");
                if let Some(u_tex) = gl.get_uniform_location(p, "u_texture") {
                    gl.use_program(Some(p));
                    gl.uniform_1_i32(Some(&u_tex), 0);
                    gl.use_program(None);
                }
                loc
            });

            let Ok(tex) = gl.create_texture() else {
                gl.delete_program(prog_2d);
                if let Some(p) = prog_oes {
                    gl.delete_program(p);
                }
                self.gl_init_failed = true;
                return false;
            };
            gl.bind_texture(glow::TEXTURE_2D, Some(tex));
            gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::RGBA8 as i32,
                PROBE_W as i32,
                PROBE_H as i32,
                0,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(None),
            );
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MIN_FILTER, glow::NEAREST as i32);
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAG_FILTER, glow::NEAREST as i32);
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE as i32);
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE as i32);
            gl.bind_texture(glow::TEXTURE_2D, None);

            let Ok(fbo) = gl.create_framebuffer() else {
                gl.delete_texture(tex);
                gl.delete_program(prog_2d);
                if let Some(p) = prog_oes {
                    gl.delete_program(p);
                }
                self.gl_init_failed = true;
                return false;
            };
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
            gl.framebuffer_texture_2d(
                glow::FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                Some(tex),
                0,
            );
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);

            let (Ok(pbo0), Ok(pbo1)) = (gl.create_buffer(), gl.create_buffer()) else {
                gl.delete_framebuffer(fbo);
                gl.delete_texture(tex);
                gl.delete_program(prog_2d);
                if let Some(p) = prog_oes {
                    gl.delete_program(p);
                }
                self.gl_init_failed = true;
                return false;
            };
            for pbo in [pbo0, pbo1] {
                gl.bind_buffer(glow::PIXEL_PACK_BUFFER, Some(pbo));
                gl.buffer_data_size(glow::PIXEL_PACK_BUFFER, PROBE_BYTES as i32, glow::STREAM_READ);
            }
            gl.bind_buffer(glow::PIXEL_PACK_BUFFER, None);

            self.gl_res = Some(ProbeGlResources {
                fbo,
                tex,
                pbos: [pbo0, pbo1],
                prog_2d,
                u_flip_2d,
                prog_oes,
                u_flip_oes,
            });
            true
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn maybe_capture(
        &mut self,
        gl: &glow::Context,
        comp_vs: Option<glow::Shader>,
        comp_vao: Option<glow::VertexArray>,
        restore_fbo: Option<glow::NativeFramebuffer>,
        tex: glow::NativeTexture,
        target: u32,
        y_inverted: bool,
        frame_counter: u64,
    ) {
        if !self.enabled {
            return;
        }
        let now = Instant::now();
        if let Some(last) = self.last_capture_at {
            if now.duration_since(last) < self.interval {
                return;
            }
        }
        if self.last_captured_frame_counter == Some(frame_counter) {
            return;
        }
        if self.pending[self.next_write].is_some() {
            return;
        }
        let Some(vao) = comp_vao else {
            return;
        };
        if !self.ensure_gl(gl, comp_vs) {
            return;
        }
        let Some(res) = self.gl_res.as_ref() else {
            return;
        };

        let use_oes = target == GL_TEXTURE_EXTERNAL_OES;
        let (prog, flip_loc) = if use_oes {
            let Some(p) = res.prog_oes else {
                return;
            };
            (p, res.u_flip_oes.as_ref())
        } else {
            (res.prog_2d, res.u_flip_2d.as_ref())
        };

        // glReadPixels reads FBO row 0 (bottom) first, so invert flip_y relative to
        // screen blit: top-down Wayland buffers (y_inverted=false) use flip_y=0 so
        // row 0 in CPU memory corresponds to top-of-screen (y=0).
        let flip_y = if y_inverted { 1 } else { 0 };
        let pbo = res.pbos[self.next_write];

        unsafe {
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(res.fbo));
            gl.viewport(0, 0, PROBE_W as i32, PROBE_H as i32);
            gl.disable(glow::SCISSOR_TEST);
            gl.disable(glow::BLEND);

            gl.use_program(Some(prog));
            gl.bind_vertex_array(Some(vao));
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(target, Some(tex));
            gl.uniform_1_i32(flip_loc, flip_y);
            gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);

            gl.pixel_store_i32(glow::PACK_ALIGNMENT, 1);
            gl.pixel_store_i32(glow::PACK_ROW_LENGTH, 0);
            gl.bind_buffer(glow::PIXEL_PACK_BUFFER, Some(pbo));
            gl.read_pixels(
                0,
                0,
                PROBE_W as i32,
                PROBE_H as i32,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelPackData::BufferOffset(0),
            );
            let fence = gl.fence_sync(glow::SYNC_GPU_COMMANDS_COMPLETE, 0).ok();

            gl.bind_buffer(glow::PIXEL_PACK_BUFFER, None);
            gl.pixel_store_i32(glow::PACK_ALIGNMENT, 4);
            gl.bind_texture(target, None);
            gl.bind_vertex_array(None);
            gl.use_program(None);
            gl.bind_framebuffer(glow::FRAMEBUFFER, restore_fbo);

            if let Some(fence) = fence.filter(|f| !f.0.is_null()) {
                self.pending[self.next_write] = Some(PendingReadback { fence });
                self.next_write = (self.next_write + 1) % 2;
                self.last_capture_at = Some(now);
                self.last_captured_frame_counter = Some(frame_counter);
            }
        }
    }

    pub fn poll_or_decay(
        &mut self,
        gl: &glow::Context,
        current_frame_counter: Option<u64>,
    ) -> Option<GameActivitySignals> {
        if !self.enabled {
            return None;
        }
        let now = Instant::now();

        if let Some(pending) = self.pending[self.next_read].take() {
            let status = unsafe { gl.client_wait_sync(pending.fence, 0, 0) };
            if status == glow::WAIT_FAILED {
                unsafe { gl.delete_sync(pending.fence) };
                self.next_read = (self.next_read + 1) % 2;
                return None;
            }
            let ready = status == glow::ALREADY_SIGNALED || status == glow::CONDITION_SATISFIED;
            if !ready {
                self.pending[self.next_read] = Some(pending);
                return None;
            }
            unsafe { gl.delete_sync(pending.fence) };

            let Some(res) = self.gl_res.as_ref() else {
                self.next_read = (self.next_read + 1) % 2;
                return None;
            };
            let pbo = res.pbos[self.next_read];
            self.next_read = (self.next_read + 1) % 2;

            let mut raw = [0u8; PROBE_BYTES];
            unsafe {
                gl.bind_buffer(glow::PIXEL_PACK_BUFFER, Some(pbo));
                gl.get_buffer_sub_data(glow::PIXEL_PACK_BUFFER, 0, &mut raw);
                gl.bind_buffer(glow::PIXEL_PACK_BUFFER, None);
            }

            let dt = self
                .last_emit_at
                .map(|t| now.duration_since(t).as_secs_f32())
                .unwrap_or_else(|| self.interval.as_secs_f32());
            self.last_emit_at = Some(now);
            return Some(self.extractor.ingest_rgba(&raw, dt));
        }

        // No pending GPU readback: if game hasn't committed a new frame within interval,
        // emit a static decay tick so quiet timers advance smoothly.
        let both_empty = self.pending[0].is_none() && self.pending[1].is_none();
        if !both_empty {
            return None;
        }
        let elapsed_ok = self
            .last_emit_at
            .map(|t| now.duration_since(t) >= self.interval)
            .unwrap_or_else(|| {
                self.last_capture_at
                    .map(|t| now.duration_since(t) >= self.interval)
                    .unwrap_or(false)
            });
        if !elapsed_ok {
            return None;
        }
        let frame_unchanged = match (current_frame_counter, self.last_captured_frame_counter) {
            (Some(cur), Some(cap)) => cur == cap,
            (None, _) => true,
            _ => false,
        };
        if !frame_unchanged {
            return None;
        }

        let dt = self
            .last_emit_at
            .map(|t| now.duration_since(t).as_secs_f32())
            .unwrap_or_else(|| self.interval.as_secs_f32());
        self.last_emit_at = Some(now);
        Some(self.extractor.ingest_static(dt))
    }
}

unsafe fn link_probe_program(
    gl: &glow::Context,
    vs: glow::Shader,
    fs_src: &str,
    label: &str,
) -> Option<glow::Program> {
    let program = gl.create_program().ok()?;
    let fs = match gl.create_shader(glow::FRAGMENT_SHADER) {
        Ok(s) => s,
        Err(_) => {
            gl.delete_program(program);
            return None;
        }
    };
    gl.shader_source(fs, fs_src);
    gl.compile_shader(fs);
    if !gl.get_shader_compile_status(fs) {
        log::warn!(
            "[lotus-activity] probe FS ({label}) compile failed: {}",
            gl.get_shader_info_log(fs)
        );
        gl.delete_shader(fs);
        gl.delete_program(program);
        return None;
    }
    gl.attach_shader(program, vs);
    gl.attach_shader(program, fs);
    gl.link_program(program);
    gl.detach_shader(program, vs);
    gl.detach_shader(program, fs);
    gl.delete_shader(fs);
    if !gl.get_program_link_status(program) {
        log::warn!(
            "[lotus-activity] probe program ({label}) link failed: {}",
            gl.get_program_info_log(program)
        );
        gl.delete_program(program);
        return None;
    }
    Some(program)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fill_rgba(r: u8, g: u8, b: u8) -> [u8; PROBE_BYTES] {
        let mut buf = [0u8; PROBE_BYTES];
        for i in 0..PROBE_PIXELS {
            let off = i * 4;
            buf[off] = r;
            buf[off + 1] = g;
            buf[off + 2] = b;
            buf[off + 3] = 255;
        }
        buf
    }

    fn set_cell(buf: &mut [u8; PROBE_BYTES], x: usize, y: usize, r: u8, g: u8, b: u8) {
        let off = (y * PROBE_W + x) * 4;
        buf[off] = r;
        buf[off + 1] = g;
        buf[off + 2] = b;
        buf[off + 3] = 255;
    }

    #[test]
    fn baseline_frame_has_zero_delta() {
        let mut ex = SignalExtractor::new();
        let f0 = fill_rgba(64, 64, 64);
        let s = ex.ingest_rgba(&f0, 0.2);
        assert_eq!(s.mean_delta, 0.0);
        assert_eq!(s.delta_variance, 0.0);
        assert_eq!(s.persistence, 0.0);
        assert!(!s.static_frame);
        assert_eq!(s.sample_seq, 1);
    }

    #[test]
    fn blinking_cursor_single_cell_is_ignored_for_persistence() {
        let mut ex = SignalExtractor::new();
        let bg = fill_rgba(20, 20, 20);
        ex.ingest_rgba(&bg, 0.2);

        for i in 0..20 {
            let mut f = fill_rgba(20, 20, 20);
            if i % 2 == 0 {
                set_cell(&mut f, 5, 5, 255, 255, 255);
            }
            let s = ex.ingest_rgba(&f, 0.2);
            assert_eq!(s.persistence, 0.0, "single cell blink should not build persistence");
            assert_eq!(s.centroid_confidence, 0.0);
        }
    }

    #[test]
    fn localized_motion_tracks_centroid_and_high_concentration() {
        let mut ex = SignalExtractor::new();
        let bg = fill_rgba(30, 30, 30);
        ex.ingest_rgba(&bg, 0.2);

        // Top-left 2x2 block change
        let mut tl = fill_rgba(30, 30, 30);
        for y in 1..=2 {
            for x in 2..=3 {
                set_cell(&mut tl, x, y, 240, 240, 240);
            }
        }
        let s1 = ex.ingest_rgba(&tl, 0.2);
        assert!(s1.centroid_x < 0.2, "expected left centroid, got {}", s1.centroid_x);
        assert!(s1.centroid_y < 0.25, "expected top centroid, got {}", s1.centroid_y);
        assert!(s1.centroid_confidence > 0.1);
        assert!(s1.concentration > 0.35, "expected concentrated delta, got {}", s1.concentration);

        // Bottom-right 2x2 block change
        let mut br = tl;
        for y in 14..=15 {
            for x in 27..=28 {
                set_cell(&mut br, x, y, 240, 240, 240);
            }
        }
        let s2 = ex.ingest_rgba(&br, 0.2);
        assert!(s2.centroid_x > 0.8, "expected right centroid, got {}", s2.centroid_x);
        assert!(s2.centroid_y > 0.75, "expected bottom centroid, got {}", s2.centroid_y);
    }

    #[test]
    fn uniform_brightness_jump_has_low_concentration_and_high_brightness_delta() {
        let mut ex = SignalExtractor::new();
        ex.ingest_rgba(&fill_rgba(20, 20, 20), 0.2);
        let s = ex.ingest_rgba(&fill_rgba(220, 220, 220), 0.2);
        assert!(s.brightness_change > 0.7);
        assert!(s.mean_delta > 0.7);
        assert!(s.concentration < 0.1, "uniform jump should have near-zero concentration, got {}", s.concentration);
    }

    #[test]
    fn persistence_rises_with_sustained_motion_and_decays_on_static() {
        let mut ex = SignalExtractor::new();
        ex.ingest_rgba(&fill_rgba(10, 10, 10), 0.2);

        let mut peak_p = 0.0f32;
        for i in 0..25 {
            let v = if i % 2 == 0 { 220 } else { 20 };
            let s = ex.ingest_rgba(&fill_rgba(v, v, v), 0.2);
            peak_p = s.persistence;
        }
        assert!(peak_p > 0.7, "expected high persistence, got {peak_p}");

        let mut decayed = peak_p;
        for _ in 0..40 {
            let s = ex.ingest_static(0.2);
            assert!(s.static_frame);
            decayed = s.persistence;
        }
        assert!(decayed < 0.15, "expected persistence decay, got {decayed}");
    }

    #[test]
    fn subtle_ambient_title_bobbing_stays_low_persistence() {
        let mut ex = SignalExtractor::new();
        ex.ingest_rgba(&fill_rgba(24, 24, 30), 0.2);

        // Simulate ~12% of cells (e.g. a bobbing title-screen avatar) oscillating gently by ~30/255.
        let mut max_p = 0.0f32;
        for i in 0..40 {
            let mut f = fill_rgba(24, 24, 30);
            let delta = if i % 2 == 0 { 54 } else { 24 };
            for y in 4..12 {
                for x in 12..20 {
                    set_cell(&mut f, x, y, delta, delta, delta + 6);
                }
            }
            let s = ex.ingest_rgba(&f, 0.2);
            if s.persistence > max_p {
                max_p = s.persistence;
            }
        }
        assert!(
            max_p < 0.2,
            "subtle ambient title bobbing should keep persistence < 0.2, got {max_p}"
        );
    }
}
