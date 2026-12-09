//! Dual-Kawase backdrop blur pipeline for translucent panes.
//!
//! Reads the already-composited `scene_tex` (containing lower z-order panes such as
//! games and external Wayland apps), builds a 1..=4 level Dual-Kawase downsample/upsample
//! pyramid, and composites the blurred backdrop back onto `scene_fbo` masked by the
//! target pane's own alpha channel right before `draw_pane_texture` draws the pane.

use glow::HasContext;

const GL_TEXTURE_EXTERNAL_OES: u32 = 0x8D65;

const KAWASE_VS: &str = crate::window::COMP_VS;

const KAWASE_DOWN_FS: &str = r#"
#version 330 core
in vec2 v_uv;
out vec4 f_color;

uniform sampler2D u_texture;
uniform vec2 u_halfpixel;
uniform float u_offset;

void main() {
    vec2 hp = u_halfpixel * u_offset;
    vec4 sum = texture(u_texture, v_uv) * 4.0;
    sum += texture(u_texture, v_uv - hp);
    sum += texture(u_texture, v_uv + hp);
    sum += texture(u_texture, v_uv + vec2(hp.x, -hp.y));
    sum += texture(u_texture, v_uv - vec2(hp.x, -hp.y));
    f_color = vec4((sum / 8.0).rgb, 1.0);
}
"#;

const KAWASE_UP_FS: &str = r#"
#version 330 core
in vec2 v_uv;
out vec4 f_color;

uniform sampler2D u_texture;
uniform vec2 u_halfpixel;
uniform float u_offset;

void main() {
    vec2 hp = u_halfpixel * u_offset;
    vec4 sum = texture(u_texture, v_uv + vec2(-hp.x * 2.0, 0.0));
    sum += texture(u_texture, v_uv + vec2(-hp.x, hp.y)) * 2.0;
    sum += texture(u_texture, v_uv + vec2(0.0, hp.y * 2.0));
    sum += texture(u_texture, v_uv + vec2(hp.x, hp.y)) * 2.0;
    sum += texture(u_texture, v_uv + vec2(hp.x * 2.0, 0.0));
    sum += texture(u_texture, v_uv + vec2(hp.x, -hp.y)) * 2.0;
    sum += texture(u_texture, v_uv + vec2(0.0, -hp.y * 2.0));
    sum += texture(u_texture, v_uv + vec2(-hp.x, -hp.y)) * 2.0;
    f_color = vec4((sum / 12.0).rgb, 1.0);
}
"#;

const KAWASE_COMPOSITE_FS: &str = r#"
#version 330 core
in vec2 v_uv;
out vec4 f_color;

uniform sampler2D u_blur_tex;
uniform sampler2D u_pane_tex;
uniform vec2 u_pane_origin;
uniform vec2 u_pane_size;
uniform vec2 u_scene_size;
uniform int u_flip_y;
uniform float u_brightness;
uniform float u_noise;

float ign(vec2 p) {
    return fract(52.9829189 * fract(dot(p, vec2(0.06711056, 0.00583715))));
}

void main() {
    vec2 pane_uv = (u_flip_y != 0) ? vec2(v_uv.x, 1.0 - v_uv.y) : v_uv;
    float pane_a = texture(u_pane_tex, pane_uv).a;
    float mask = smoothstep(0.01, 0.08, pane_a);
    if (mask <= 0.0) {
        discard;
    }
    vec2 scene_uv = (u_pane_origin + v_uv * u_pane_size) / u_scene_size;
    vec3 blurred = texture(u_blur_tex, scene_uv).rgb * u_brightness;
    if (u_noise > 0.0) {
        float n = (ign(gl_FragCoord.xy) + ign(gl_FragCoord.xy + vec2(17.0, 31.0))) - 1.0;
        blurred = clamp(blurred + vec3(n * u_noise), 0.0, 1.0);
    }
    f_color = vec4(blurred * mask, mask);
}
"#;

const KAWASE_COMPOSITE_FS_OES: &str = r#"
#version 330 core
#extension GL_OES_EGL_image_external_essl3 : enable
#extension GL_OES_EGL_image_external : require
in vec2 v_uv;
out vec4 f_color;

uniform sampler2D u_blur_tex;
uniform samplerExternalOES u_pane_tex;
uniform vec2 u_pane_origin;
uniform vec2 u_pane_size;
uniform vec2 u_scene_size;
uniform int u_flip_y;
uniform float u_brightness;
uniform float u_noise;

float ign(vec2 p) {
    return fract(52.9829189 * fract(dot(p, vec2(0.06711056, 0.00583715))));
}

void main() {
    vec2 pane_uv = (u_flip_y != 0) ? vec2(v_uv.x, 1.0 - v_uv.y) : v_uv;
    float pane_a = texture(u_pane_tex, pane_uv).a;
    float mask = smoothstep(0.01, 0.08, pane_a);
    if (mask <= 0.0) {
        discard;
    }
    vec2 scene_uv = (u_pane_origin + v_uv * u_pane_size) / u_scene_size;
    vec3 blurred = texture(u_blur_tex, scene_uv).rgb * u_brightness;
    if (u_noise > 0.0) {
        float n = (ign(gl_FragCoord.xy) + ign(gl_FragCoord.xy + vec2(17.0, 31.0))) - 1.0;
        blurred = clamp(blurred + vec3(n * u_noise), 0.0, 1.0);
    }
    f_color = vec4(blurred * mask, mask);
}
"#;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BackdropBlurConfig {
    pub passes: u32,
    pub offset: f32,
    pub brightness: f32,
    pub noise: f32,
}

impl Default for BackdropBlurConfig {
    fn default() -> Self {
        Self {
            passes: 3,
            offset: 2.0,
            brightness: 0.72,
            noise: 0.012,
        }
    }
}

struct KawaseLevel {
    fbo: glow::NativeFramebuffer,
    tex: glow::NativeTexture,
    w: u32,
    h: u32,
}

pub struct KawaseBlur {
    gl: std::sync::Arc<glow::Context>,
    down_program: glow::Program,
    down_tex_loc: Option<glow::UniformLocation>,
    down_halfpixel_loc: Option<glow::UniformLocation>,
    down_offset_loc: Option<glow::UniformLocation>,
    up_program: glow::Program,
    up_tex_loc: Option<glow::UniformLocation>,
    up_halfpixel_loc: Option<glow::UniformLocation>,
    up_offset_loc: Option<glow::UniformLocation>,
    composite_program: glow::Program,
    comp_blur_tex_loc: Option<glow::UniformLocation>,
    comp_pane_tex_loc: Option<glow::UniformLocation>,
    comp_pane_origin_loc: Option<glow::UniformLocation>,
    comp_pane_size_loc: Option<glow::UniformLocation>,
    comp_scene_size_loc: Option<glow::UniformLocation>,
    comp_flip_y_loc: Option<glow::UniformLocation>,
    comp_brightness_loc: Option<glow::UniformLocation>,
    comp_noise_loc: Option<glow::UniformLocation>,
    composite_program_oes: Option<glow::Program>,
    comp_oes_blur_tex_loc: Option<glow::UniformLocation>,
    comp_oes_pane_tex_loc: Option<glow::UniformLocation>,
    comp_oes_pane_origin_loc: Option<glow::UniformLocation>,
    comp_oes_pane_size_loc: Option<glow::UniformLocation>,
    comp_oes_scene_size_loc: Option<glow::UniformLocation>,
    comp_oes_flip_y_loc: Option<glow::UniformLocation>,
    comp_oes_brightness_loc: Option<glow::UniformLocation>,
    comp_oes_noise_loc: Option<glow::UniformLocation>,
    levels: Vec<KawaseLevel>,
    pyramid_scene_size: Option<(u32, u32)>,
}

unsafe fn compile_program(
    gl: &glow::Context,
    name: &str,
    vs: glow::Shader,
    fs_src: &str,
    optional: bool,
) -> Option<glow::Program> {
    let fs = gl.create_shader(glow::FRAGMENT_SHADER).ok()?;
    gl.shader_source(fs, fs_src);
    gl.compile_shader(fs);
    if !gl.get_shader_compile_status(fs) {
        let info = gl.get_shader_info_log(fs);
        if optional {
            log::debug!("[lotus-kawase] optional {} FS skipped: {}", name, info);
        } else {
            log::error!("[lotus-kawase] {} FS compile failed: {}", name, info);
        }
        gl.delete_shader(fs);
        return None;
    }

    let program = match gl.create_program() {
        Ok(p) => p,
        Err(e) => {
            log::error!("[lotus-kawase] {} create_program failed: {}", name, e);
            gl.delete_shader(fs);
            return None;
        }
    };
    gl.attach_shader(program, vs);
    gl.attach_shader(program, fs);
    gl.link_program(program);
    gl.detach_shader(program, vs);
    gl.detach_shader(program, fs);
    gl.delete_shader(fs);

    if !gl.get_program_link_status(program) {
        let info = gl.get_program_info_log(program);
        if optional {
            log::debug!("[lotus-kawase] optional {} link skipped: {}", name, info);
        } else {
            log::error!("[lotus-kawase] {} link failed: {}", name, info);
        }
        gl.delete_program(program);
        return None;
    }
    Some(program)
}

impl KawaseBlur {
    pub fn new(gl: std::sync::Arc<glow::Context>) -> Option<Self> {
        unsafe {
            let vs = gl.create_shader(glow::VERTEX_SHADER).ok()?;
            gl.shader_source(vs, KAWASE_VS);
            gl.compile_shader(vs);
            if !gl.get_shader_compile_status(vs) {
                log::error!(
                    "[lotus-kawase] VS compile failed: {}",
                    gl.get_shader_info_log(vs)
                );
                gl.delete_shader(vs);
                return None;
            }

            let down_program = match compile_program(&gl, "down", vs, KAWASE_DOWN_FS, false) {
                Some(p) => p,
                None => {
                    gl.delete_shader(vs);
                    return None;
                }
            };
            let up_program = match compile_program(&gl, "up", vs, KAWASE_UP_FS, false) {
                Some(p) => p,
                None => {
                    gl.delete_program(down_program);
                    gl.delete_shader(vs);
                    return None;
                }
            };
            let composite_program = match compile_program(&gl, "composite", vs, KAWASE_COMPOSITE_FS, false) {
                Some(p) => p,
                None => {
                    gl.delete_program(up_program);
                    gl.delete_program(down_program);
                    gl.delete_shader(vs);
                    return None;
                }
            };
            let exts = gl.supported_extensions();
            let supports_oes = exts.contains("GL_OES_EGL_image_external")
                || exts.contains("GL_OES_EGL_image_external_essl3");
            let composite_program_oes = if supports_oes {
                compile_program(&gl, "composite-oes", vs, KAWASE_COMPOSITE_FS_OES, true)
            } else {
                None
            };
            gl.delete_shader(vs);

            let down_tex_loc = gl.get_uniform_location(down_program, "u_texture");
            let down_halfpixel_loc = gl.get_uniform_location(down_program, "u_halfpixel");
            let down_offset_loc = gl.get_uniform_location(down_program, "u_offset");

            let up_tex_loc = gl.get_uniform_location(up_program, "u_texture");
            let up_halfpixel_loc = gl.get_uniform_location(up_program, "u_halfpixel");
            let up_offset_loc = gl.get_uniform_location(up_program, "u_offset");

            let comp_blur_tex_loc = gl.get_uniform_location(composite_program, "u_blur_tex");
            let comp_pane_tex_loc = gl.get_uniform_location(composite_program, "u_pane_tex");
            let comp_pane_origin_loc = gl.get_uniform_location(composite_program, "u_pane_origin");
            let comp_pane_size_loc = gl.get_uniform_location(composite_program, "u_pane_size");
            let comp_scene_size_loc = gl.get_uniform_location(composite_program, "u_scene_size");
            let comp_flip_y_loc = gl.get_uniform_location(composite_program, "u_flip_y");
            let comp_brightness_loc = gl.get_uniform_location(composite_program, "u_brightness");
            let comp_noise_loc = gl.get_uniform_location(composite_program, "u_noise");

            let (
                comp_oes_blur_tex_loc,
                comp_oes_pane_tex_loc,
                comp_oes_pane_origin_loc,
                comp_oes_pane_size_loc,
                comp_oes_scene_size_loc,
                comp_oes_flip_y_loc,
                comp_oes_brightness_loc,
                comp_oes_noise_loc,
            ) = if let Some(p) = composite_program_oes {
                (
                    gl.get_uniform_location(p, "u_blur_tex"),
                    gl.get_uniform_location(p, "u_pane_tex"),
                    gl.get_uniform_location(p, "u_pane_origin"),
                    gl.get_uniform_location(p, "u_pane_size"),
                    gl.get_uniform_location(p, "u_scene_size"),
                    gl.get_uniform_location(p, "u_flip_y"),
                    gl.get_uniform_location(p, "u_brightness"),
                    gl.get_uniform_location(p, "u_noise"),
                )
            } else {
                (None, None, None, None, None, None, None, None)
            };

            Some(Self {
                gl,
                down_program,
                down_tex_loc,
                down_halfpixel_loc,
                down_offset_loc,
                up_program,
                up_tex_loc,
                up_halfpixel_loc,
                up_offset_loc,
                composite_program,
                comp_blur_tex_loc,
                comp_pane_tex_loc,
                comp_pane_origin_loc,
                comp_pane_size_loc,
                comp_scene_size_loc,
                comp_flip_y_loc,
                comp_brightness_loc,
                comp_noise_loc,
                composite_program_oes,
                comp_oes_blur_tex_loc,
                comp_oes_pane_tex_loc,
                comp_oes_pane_origin_loc,
                comp_oes_pane_size_loc,
                comp_oes_scene_size_loc,
                comp_oes_flip_y_loc,
                comp_oes_brightness_loc,
                comp_oes_noise_loc,
                levels: Vec::new(),
                pyramid_scene_size: None,
            })
        }
    }

    unsafe fn ensure_pyramid(&mut self, active_w: u32, active_h: u32, passes: usize) -> bool {
        let passes = passes.clamp(1, 4);
        if self.pyramid_scene_size == Some((active_w, active_h)) && self.levels.len() >= passes {
            return true;
        }

        if self.pyramid_scene_size != Some((active_w, active_h)) {
            self.release_levels();
            self.pyramid_scene_size = Some((active_w, active_h));
        }

        while self.levels.len() < passes {
            let idx = self.levels.len();
            let (prev_w, prev_h) = if idx == 0 {
                (active_w, active_h)
            } else {
                (self.levels[idx - 1].w, self.levels[idx - 1].h)
            };
            let w = (prev_w / 2).max(1);
            let h = (prev_h / 2).max(1);

            let Ok(tex) = self.gl.create_texture() else {
                return false;
            };
            let Ok(fbo) = self.gl.create_framebuffer() else {
                self.gl.delete_texture(tex);
                return false;
            };

            self.gl.bind_texture(glow::TEXTURE_2D, Some(tex));
            self.gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::RGBA8 as i32,
                w as i32,
                h as i32,
                0,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(None),
            );
            self.gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_MIN_FILTER,
                glow::LINEAR as i32,
            );
            self.gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_MAG_FILTER,
                glow::LINEAR as i32,
            );
            self.gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_WRAP_S,
                glow::CLAMP_TO_EDGE as i32,
            );
            self.gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_WRAP_T,
                glow::CLAMP_TO_EDGE as i32,
            );

            self.gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
            self.gl.framebuffer_texture_2d(
                glow::FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                Some(tex),
                0,
            );
            self.gl.bind_texture(glow::TEXTURE_2D, None);

            self.levels.push(KawaseLevel { fbo, tex, w, h });
        }

        true
    }

    unsafe fn release_levels(&mut self) {
        for lvl in self.levels.drain(..) {
            self.gl.delete_framebuffer(lvl.fbo);
            self.gl.delete_texture(lvl.tex);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn draw_backdrop(
        &mut self,
        comp_vao: glow::VertexArray,
        scene_fbo: glow::NativeFramebuffer,
        scene_tex: glow::NativeTexture,
        active_w: u32,
        active_h: u32,
        pane_tex: glow::NativeTexture,
        layout_px: i32,
        layout_py: i32,
        layout_pw: i32,
        layout_ph: i32,
        flip_y: i32,
        cfg: BackdropBlurConfig,
    ) {
        self.draw_backdrop_ext(
            comp_vao,
            scene_fbo,
            scene_tex,
            active_w,
            active_h,
            pane_tex,
            glow::TEXTURE_2D,
            layout_px,
            layout_py,
            layout_pw,
            layout_ph,
            layout_px,
            layout_py,
            layout_pw,
            layout_ph,
            flip_y,
            cfg,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn draw_backdrop_ext(
        &mut self,
        comp_vao: glow::VertexArray,
        scene_fbo: glow::NativeFramebuffer,
        scene_tex: glow::NativeTexture,
        active_w: u32,
        active_h: u32,
        pane_tex: glow::NativeTexture,
        pane_target: u32,
        viewport_px: i32,
        viewport_py: i32,
        viewport_pw: i32,
        viewport_ph: i32,
        clip_px: i32,
        clip_py: i32,
        clip_pw: i32,
        clip_ph: i32,
        flip_y: i32,
        cfg: BackdropBlurConfig,
    ) {
        if viewport_pw <= 0
            || viewport_ph <= 0
            || clip_pw <= 0
            || clip_ph <= 0
            || active_w == 0
            || active_h == 0
        {
            return;
        }
        let passes = (cfg.passes as usize).clamp(1, 4);
        let offset = cfg.offset.clamp(0.25, 8.0);
        let brightness = cfg.brightness.clamp(0.05, 1.5);
        let noise = cfg.noise.clamp(0.0, 0.08);
        let use_oes = pane_target == GL_TEXTURE_EXTERNAL_OES;

        unsafe {
            if !self.ensure_pyramid(active_w, active_h, passes) {
                self.gl.bind_framebuffer(glow::FRAMEBUFFER, Some(scene_fbo));
                self.gl.viewport(0, 0, active_w as i32, active_h as i32);
                return;
            }

            self.gl.disable(glow::SCISSOR_TEST);
            self.gl.disable(glow::BLEND);
            self.gl.bind_vertex_array(Some(comp_vao));
            self.gl.active_texture(glow::TEXTURE0);

            // 1. Downsample chain: scene_tex -> levels[0] -> ... -> levels[passes - 1]
            self.gl.use_program(Some(self.down_program));
            self.gl.uniform_1_i32(self.down_tex_loc.as_ref(), 0);
            self.gl.uniform_1_f32(self.down_offset_loc.as_ref(), offset);

            for i in 0..passes {
                let src_tex = if i == 0 {
                    scene_tex
                } else {
                    self.levels[i - 1].tex
                };
                let dst = &self.levels[i];
                self.gl.bind_framebuffer(glow::FRAMEBUFFER, Some(dst.fbo));
                self.gl.viewport(0, 0, dst.w as i32, dst.h as i32);
                self.gl.bind_texture(glow::TEXTURE_2D, Some(src_tex));
                self.gl.uniform_2_f32(
                    self.down_halfpixel_loc.as_ref(),
                    0.5 / dst.w as f32,
                    0.5 / dst.h as f32,
                );
                self.gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
            }

            // 2. Upsample chain: levels[passes - 1] -> ... -> levels[0]
            if passes > 1 {
                self.gl.use_program(Some(self.up_program));
                self.gl.uniform_1_i32(self.up_tex_loc.as_ref(), 0);
                self.gl.uniform_1_f32(self.up_offset_loc.as_ref(), offset);

                for i in (1..passes).rev() {
                    let src_tex = self.levels[i].tex;
                    let dst = &self.levels[i - 1];
                    self.gl.bind_framebuffer(glow::FRAMEBUFFER, Some(dst.fbo));
                    self.gl.viewport(0, 0, dst.w as i32, dst.h as i32);
                    self.gl.bind_texture(glow::TEXTURE_2D, Some(src_tex));
                    self.gl.uniform_2_f32(
                        self.up_halfpixel_loc.as_ref(),
                        0.5 / dst.w as f32,
                        0.5 / dst.h as f32,
                    );
                    self.gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
                }
            }

            // 3. Composite blurred region back onto scene_fbo, masked by pane alpha
            self.gl.bind_framebuffer(glow::FRAMEBUFFER, Some(scene_fbo));
            self.gl
                .viewport(viewport_px, viewport_py, viewport_pw, viewport_ph);
            self.gl.enable(glow::SCISSOR_TEST);
            self.gl.scissor(clip_px, clip_py, clip_pw, clip_ph);
            self.gl.enable(glow::BLEND);
            self.gl.blend_func(glow::ONE, glow::ONE_MINUS_SRC_ALPHA);

            let (
                prog,
                blur_tex_loc,
                pane_tex_loc,
                pane_origin_loc,
                pane_size_loc,
                scene_size_loc,
                flip_y_loc,
                brightness_loc,
                noise_loc,
            ) = if use_oes {
                if let Some(oes_prog) = self.composite_program_oes {
                    (
                        oes_prog,
                        self.comp_oes_blur_tex_loc.as_ref(),
                        self.comp_oes_pane_tex_loc.as_ref(),
                        self.comp_oes_pane_origin_loc.as_ref(),
                        self.comp_oes_pane_size_loc.as_ref(),
                        self.comp_oes_scene_size_loc.as_ref(),
                        self.comp_oes_flip_y_loc.as_ref(),
                        self.comp_oes_brightness_loc.as_ref(),
                        self.comp_oes_noise_loc.as_ref(),
                    )
                } else {
                    (
                        self.composite_program,
                        self.comp_blur_tex_loc.as_ref(),
                        self.comp_pane_tex_loc.as_ref(),
                        self.comp_pane_origin_loc.as_ref(),
                        self.comp_pane_size_loc.as_ref(),
                        self.comp_scene_size_loc.as_ref(),
                        self.comp_flip_y_loc.as_ref(),
                        self.comp_brightness_loc.as_ref(),
                        self.comp_noise_loc.as_ref(),
                    )
                }
            } else {
                (
                    self.composite_program,
                    self.comp_blur_tex_loc.as_ref(),
                    self.comp_pane_tex_loc.as_ref(),
                    self.comp_pane_origin_loc.as_ref(),
                    self.comp_pane_size_loc.as_ref(),
                    self.comp_scene_size_loc.as_ref(),
                    self.comp_flip_y_loc.as_ref(),
                    self.comp_brightness_loc.as_ref(),
                    self.comp_noise_loc.as_ref(),
                )
            };

            self.gl.use_program(Some(prog));
            self.gl.active_texture(glow::TEXTURE0);
            self.gl
                .bind_texture(glow::TEXTURE_2D, Some(self.levels[0].tex));
            self.gl.active_texture(glow::TEXTURE1);
            self.gl.bind_texture(pane_target, Some(pane_tex));

            self.gl.uniform_1_i32(blur_tex_loc, 0);
            self.gl.uniform_1_i32(pane_tex_loc, 1);
            self.gl.uniform_2_f32(
                pane_origin_loc,
                viewport_px as f32,
                viewport_py as f32,
            );
            self.gl.uniform_2_f32(
                pane_size_loc,
                viewport_pw as f32,
                viewport_ph as f32,
            );
            self.gl.uniform_2_f32(
                scene_size_loc,
                active_w as f32,
                active_h as f32,
            );
            self.gl.uniform_1_i32(flip_y_loc, flip_y);
            self.gl.uniform_1_f32(brightness_loc, brightness);
            self.gl.uniform_1_f32(noise_loc, noise);

            self.gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);

            // 4. Restore clean GL state for subsequent pane draws
            self.gl.disable(glow::SCISSOR_TEST);
            self.gl.active_texture(glow::TEXTURE1);
            self.gl.bind_texture(pane_target, None);
            self.gl.active_texture(glow::TEXTURE0);
            self.gl.bind_texture(glow::TEXTURE_2D, None);
            self.gl.bind_vertex_array(None);
            self.gl.use_program(None);
            self.gl.viewport(0, 0, active_w as i32, active_h as i32);
        }
    }
}

impl Drop for KawaseBlur {
    fn drop(&mut self) {
        unsafe {
            self.release_levels();
            self.gl.delete_program(self.down_program);
            self.gl.delete_program(self.up_program);
            self.gl.delete_program(self.composite_program);
            if let Some(p) = self.composite_program_oes {
                self.gl.delete_program(p);
            }
        }
    }
}
