//! SGSR v1 and A-SGSR (Petal-SR) GLSL fragment shader generators.

/// Fragment adaptation of gamescope's `src/shaders/sgsr1.h`.
///
/// Copyright (c) Qualcomm Technologies, Inc. and/or its subsidiaries.
/// SPDX-License-Identifier: BSD-3-Clause
/// Gamescope adapts Qualcomm SGSR1 (`sgsr1_shader_mobile.frag`). On an edge it
/// *replaces* each channel with a 12-tap Lanczos gather, clamped to the local
/// 2x2. The previous port only added a ±23/255 luma nudge on top of bilinear,
/// which is why SGSR looked the same as linear.
///
/// `sampler2D` emulates `textureGather` with `texelFetch` — GL 3.3 does not
/// expose gather from `GL_ARB_texture_gather` alone (needs gpu_shader5 / 400),
/// and a failed link silently fell back to bilinear so Off/SGSR looked identical.
/// `samplerExternalOES` uses four point `texture()` taps. Source stays LINEAR
/// for the bilinear base sample. `u_edge_sharpness` 2 → gamescope kernel 0.8.
#[cfg(target_os = "linux")]
pub fn sgsr_fragment_source(external: bool) -> String {
    let extensions = if external {
        "#extension GL_OES_EGL_image_external_essl3 : enable\n\
         #extension GL_OES_EGL_image_external : require\n"
    } else {
        ""
    };
    let sampler = if external {
        "samplerExternalOES"
    } else {
        "sampler2D"
    };
    // GL textureGather order: .x=(0,1) .y=(1,1) .z=(1,0) .w=(0,0)
    let gather = if external {
        r#"
vec4 sgsrGatherComp(vec2 p, int comp) {
    vec2 base = floor(p * u_src_size - 0.5);
    float w = texture(u_texture, (base + vec2(0.5, 0.5)) * u_texel_size)[comp];
    float z = texture(u_texture, (base + vec2(1.5, 0.5)) * u_texel_size)[comp];
    float x = texture(u_texture, (base + vec2(0.5, 1.5)) * u_texel_size)[comp];
    float y = texture(u_texture, (base + vec2(1.5, 1.5)) * u_texel_size)[comp];
    return vec4(x, y, z, w);
}
vec4 sgsrGatherR(vec2 p) { return sgsrGatherComp(p, 0); }
vec4 sgsrGatherG(vec2 p) { return sgsrGatherComp(p, 1); }
vec4 sgsrGatherB(vec2 p) { return sgsrGatherComp(p, 2); }
"#
    } else {
        r#"
vec4 sgsrGatherComp(vec2 p, int comp) {
    ivec2 texSize = textureSize(u_texture, 0);
    ivec2 mx = texSize - ivec2(1);
    ivec2 base = ivec2(floor(p * vec2(texSize) - 0.5));
    return vec4(
        texelFetch(u_texture, clamp(base + ivec2(0, 1), ivec2(0), mx), 0)[comp],
        texelFetch(u_texture, clamp(base + ivec2(1, 1), ivec2(0), mx), 0)[comp],
        texelFetch(u_texture, clamp(base + ivec2(1, 0), ivec2(0), mx), 0)[comp],
        texelFetch(u_texture, clamp(base + ivec2(0, 0), ivec2(0), mx), 0)[comp]
    );
}
vec4 sgsrGatherR(vec2 p) { return sgsrGatherComp(p, 0); }
vec4 sgsrGatherG(vec2 p) { return sgsrGatherComp(p, 1); }
vec4 sgsrGatherB(vec2 p) { return sgsrGatherComp(p, 2); }
"#
    };
    format!(
        r#"#version 330 core
{extensions}in vec2 v_pos;
in vec2 v_uv;
out vec4 f_color;

uniform {sampler} u_texture;
uniform vec2 u_size;
uniform float u_radius;
uniform int u_flip_y;
uniform vec2 u_texel_size;
uniform vec2 u_src_size;
uniform float u_edge_sharpness;
uniform float u_edge_threshold;
uniform int u_use_edge_direction;

float sdRoundedBox(vec2 p, vec2 b, float r) {{
    vec2 q = abs(p) - b + r;
    return length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - r;
}}

{gather}
float sgsrFastLanczos2(float x) {{
    x = min(x, 4.0);
    float wA = x - 4.0;
    float wB = x * wA - wA;
    wA *= wA;
    return wB * wA;
}}

float sgsrWeight(float dx, float dy, float g, float std) {{
    float d2 = dx * dx + dy * dy;
    float outlier = clamp(abs(g) * std, 0.0, 1.0) * min(d2 * 0.5, 1.0);
    // sharpness 2 → gamescope's 0.8. Larger width drops far taps sooner.
    float kernel = clamp(u_edge_sharpness * 0.4, 0.2, 1.6);
    return sgsrFastLanczos2(d2 * kernel + outlier);
}}

float sgsrChannel(float w0, float w1, float w2, float w3, float w4, float w5,
                  float w6, float w7, float w8, float w9, float w10, float w11,
                  vec4 ud, vec4 l, vec4 r, float invSum) {{
    float acc = dot(vec4(w0, w1, w2, w3), ud)
              + dot(vec4(w4, w5, w6, w7), l)
              + dot(vec4(w8, w9, w10, w11), r);
    float lo = min(min(l.y, l.z), min(r.x, r.w));
    float hi = max(max(l.y, l.z), max(r.x, r.w));
    return clamp(acc * invSum, lo, hi);
}}

vec4 sampleSgsr1(vec2 uv) {{
    vec4 color = texture(u_texture, uv);
    if (u_use_edge_direction == 0) {{
        return color;
    }}
    vec4 viewport = vec4(1.0 / u_src_size, u_src_size);
    vec2 imgCoord = (uv * viewport.zw) + vec2(-0.5, 0.5);
    vec2 imgCoordPixel = floor(imgCoord);
    vec2 coord = imgCoordPixel * viewport.xy;
    vec2 pl = imgCoord - imgCoordPixel;
    vec4 leftG = sgsrGatherG(coord);
    float edgeVote = abs(leftG.z - leftG.y) + abs(color.g - leftG.y) + abs(color.g - leftG.z);
    if (edgeVote > u_edge_threshold) {{
        vec2 leftCoord = coord;
        coord.x += viewport.x;
        vec2 rightCoord = coord + vec2(viewport.x, 0.0);
        vec2 upCoord = coord + vec2(0.0, -viewport.y);
        vec2 downCoord = coord + vec2(0.0, viewport.y);
        vec4 rightG = sgsrGatherG(rightCoord);
        vec4 upDownG;
        upDownG.xy = sgsrGatherG(upCoord).wz;
        upDownG.zw = sgsrGatherG(downCoord).yx;

        float meanG = (leftG.y + leftG.z + rightG.x + rightG.w) * 0.25;
        leftG -= vec4(meanG);
        rightG -= vec4(meanG);
        upDownG -= vec4(meanG);

        float sum = dot(abs(leftG) + abs(rightG) + abs(upDownG), vec4(1.0));
        float std = 2.181818 / max(sum, 1e-5);

        float w0 = sgsrWeight(pl.x,       pl.y + 1.0, upDownG.x, std);
        float w1 = sgsrWeight(pl.x - 1.0, pl.y + 1.0, upDownG.y, std);
        float w2 = sgsrWeight(pl.x - 1.0, pl.y - 2.0, upDownG.z, std);
        float w3 = sgsrWeight(pl.x,       pl.y - 2.0, upDownG.w, std);
        float w4 = sgsrWeight(pl.x + 1.0, pl.y - 1.0, leftG.x,    std);
        float w5 = sgsrWeight(pl.x,       pl.y - 1.0, leftG.y,    std);
        float w6 = sgsrWeight(pl.x,       pl.y,       leftG.z,    std);
        float w7 = sgsrWeight(pl.x + 1.0, pl.y,       leftG.w,    std);
        float w8 = sgsrWeight(pl.x - 1.0, pl.y - 1.0, rightG.x,   std);
        float w9 = sgsrWeight(pl.x - 2.0, pl.y - 1.0, rightG.y,   std);
        float w10 = sgsrWeight(pl.x - 2.0, pl.y,      rightG.z,   std);
        float w11 = sgsrWeight(pl.x - 1.0, pl.y,      rightG.w,   std);
        float invSum = 1.0 / max((w0+w1)+(w2+w3)+(w4+w5)+(w6+w7)+(w8+w9)+(w10+w11), 1e-5);

        color.g = meanG + sgsrChannel(w0, w1, w2, w3, w4, w5, w6, w7, w8, w9, w10, w11,
                                       upDownG, leftG, rightG, invSum);
        vec4 l = sgsrGatherR(leftCoord);
        vec4 r = sgsrGatherR(rightCoord);
        vec4 ud;
        ud.xy = sgsrGatherR(upCoord).wz;
        ud.zw = sgsrGatherR(downCoord).yx;
        color.r = sgsrChannel(w0, w1, w2, w3, w4, w5, w6, w7, w8, w9, w10, w11,
                               ud, l, r, invSum);
        l = sgsrGatherB(leftCoord);
        r = sgsrGatherB(rightCoord);
        ud.xy = sgsrGatherB(upCoord).wz;
        ud.zw = sgsrGatherB(downCoord).yx;
        color.b = sgsrChannel(w0, w1, w2, w3, w4, w5, w6, w7, w8, w9, w10, w11,
                               ud, l, r, invSum);
    }}
    return color;
}}

void main() {{
    vec2 p = v_pos * u_size * 0.5;
    vec2 b = u_size * 0.5;
    float distance = sdRoundedBox(p, b, u_radius);
    float smoothing = fwidth(distance);
    float alpha_mask = 1.0 - smoothstep(-smoothing, smoothing, distance);

    vec2 uv = (u_flip_y != 0) ? vec2(v_uv.x, 1.0 - v_uv.y) : v_uv;
    vec4 color = sampleSgsr1(uv);
    f_color = vec4(color.rgb, color.a) * alpha_mask;
}}
"#
        ,
        extensions = extensions,
        sampler = sampler,
        gather = gather
    )
}

/// Atrium SGSR (A-SGSR): lighter perceptual upscaler.
///
/// Stock SGSR1 stays untouched. A-SGSR builds a luma edge frame, reconstructs
/// along the tangent with squared-alignment 3x3 weights + a symmetric tangent
/// bilinear line, applies tangent-preserving edge bite, optional perceptual
/// noise on flats, clamps to the 3x3 box, then IGN-dithers. Variance gate
/// falls back to hardware bilinear when noise is off. Taps use `texture()` +
/// `u_texel_size` (OES-safe; no `textureOffset`).
#[cfg(target_os = "linux")]
pub fn a_sgsr_fragment_source(external: bool) -> String {
    let extensions = if external {
        "#extension GL_OES_EGL_image_external_essl3 : enable\n\
         #extension GL_OES_EGL_image_external : require\n"
    } else {
        ""
    };
    let sampler = if external {
        "samplerExternalOES"
    } else {
        "sampler2D"
    };
    format!(
        r#"#version 330 core
{extensions}in vec2 v_pos;
in vec2 v_uv;
out vec4 f_color;

uniform {sampler} u_texture;
uniform vec2 u_size;
uniform float u_radius;
uniform int u_flip_y;
uniform vec2 u_texel_size;
uniform vec2 u_src_size;
uniform float u_variance_floor;
uniform float u_variance_ceil;
uniform float u_diag_weight;
uniform float u_dither_amp;
uniform float u_tangent_shift;
uniform float u_edge_sharpness;
uniform int u_perceptual_noise_enable;
uniform float u_perceptual_noise_amp;
uniform int u_frame_idx;

float sdRoundedBox(vec2 p, vec2 b, float r) {{
    vec2 q = abs(p) - b + r;
    return length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - r;
}}

float ign(vec2 pixelPos) {{
    vec3 magic = vec3(0.06711056, 0.00583715, 52.9829189);
    return fract(magic.z * fract(dot(pixelPos, magic.xy)));
}}

float asgsrLuma(vec3 c) {{
    return dot(c, vec3(0.299, 0.587, 0.114));
}}

// Squared tangent alignment × sub-pixel phase proximity.
float asgsrTapWeight(vec2 offsetDir, vec2 tangent, vec2 phaseOffset) {{
    vec2 d = normalize(offsetDir);
    float align = pow(abs(dot(d, tangent)), 2.0);
    float prox = max(0.0, 1.0 - length(phaseOffset - offsetDir * 0.5));
    return align * prox;
}}

vec4 sampleAsgsr(vec2 uv) {{
    vec4 bilinear = texture(u_texture, uv);
    vec2 dx = vec2(u_texel_size.x, 0.0);
    vec2 dy = vec2(0.0, u_texel_size.y);

    vec3 cC = bilinear.rgb;
    vec3 cN = texture(u_texture, uv - dy).rgb;
    vec3 cS = texture(u_texture, uv + dy).rgb;
    vec3 cE = texture(u_texture, uv + dx).rgb;
    vec3 cW = texture(u_texture, uv - dx).rgb;
    vec3 cNW = texture(u_texture, uv - dx - dy).rgb;
    vec3 cNE = texture(u_texture, uv + dx - dy).rgb;
    vec3 cSW = texture(u_texture, uv - dx + dy).rgb;
    vec3 cSE = texture(u_texture, uv + dx + dy).rgb;

    float lC = asgsrLuma(cC);
    float lN = asgsrLuma(cN);
    float lS = asgsrLuma(cS);
    float lE = asgsrLuma(cE);
    float lW = asgsrLuma(cW);
    float minLuma = min(lC, min(min(lN, lS), min(lE, lW)));
    float maxLuma = max(lC, max(max(lN, lS), max(lE, lW)));
    float lumaRange = maxLuma - minLuma;
    float varianceGate = smoothstep(u_variance_floor, u_variance_ceil, lumaRange);

    // Perceptual luma edge frame (N=+Y / E=+X matches sample offsets above).
    vec2 grad = vec2(lE - lW, lN - lS);
    float gradLen = length(grad) + 1e-5;
    vec2 normal = grad / gradLen;
    vec2 tangent = vec2(-normal.y, normal.x);

    vec2 phase = fract(uv * u_src_size);
    vec2 phaseOffset = phase - 0.5;

    // Symmetric hardware-filtered bilinear taps along the edge tangent.
    vec2 tStep = tangent * (u_tangent_shift * u_texel_size);
    vec3 tangentLine = 0.5 * (
        texture(u_texture, uv + tStep).rgb +
        texture(u_texture, uv - tStep).rgb
    );

    // Tangent-aligned 3x3 reconstruction (8 neighbors; exclude center).
    vec2 dirN  = vec2( 0.0,  1.0);
    vec2 dirS  = vec2( 0.0, -1.0);
    vec2 dirE  = vec2( 1.0,  0.0);
    vec2 dirW  = vec2(-1.0,  0.0);
    vec2 dirNW = vec2(-1.0,  1.0);
    vec2 dirNE = vec2( 1.0,  1.0);
    vec2 dirSW = vec2(-1.0, -1.0);
    vec2 dirSE = vec2( 1.0, -1.0);

    float wN  = asgsrTapWeight(dirN,  tangent, phaseOffset);
    float wS  = asgsrTapWeight(dirS,  tangent, phaseOffset);
    float wE  = asgsrTapWeight(dirE,  tangent, phaseOffset);
    float wW  = asgsrTapWeight(dirW,  tangent, phaseOffset);
    float wNW = asgsrTapWeight(dirNW, tangent, phaseOffset);
    float wNE = asgsrTapWeight(dirNE, tangent, phaseOffset);
    float wSW = asgsrTapWeight(dirSW, tangent, phaseOffset);
    float wSE = asgsrTapWeight(dirSE, tangent, phaseOffset);

    float wSum = wN + wS + wE + wW + wNW + wNE + wSW + wSE + 1e-5;
    vec3 directional = (
        cN  * wN  + cS  * wS  + cE  * wE  + cW  * wW +
        cNW * wNW + cNE * wNE + cSW * wSW + cSE * wSE
    ) / wSum;

    // u_diag_weight blends directional 3x3 → symmetric tangent line.
    float lineMix = clamp(gradLen * u_diag_weight, 0.0, 1.0);
    vec3 reconstructed = mix(directional, tangentLine, lineMix);

    // Tangent-preserving edge bite (not center − reconstructed).
    vec3 detail = tangentLine - reconstructed;
    vec3 sharpened = reconstructed + detail * (u_edge_sharpness * varianceGate);

    // ALU-only perceptual noise on flats (inverse varianceGate). Zero taps.
    float materialNoise = 0.0;
    if (u_perceptual_noise_enable != 0) {{
        vec2 noiseUV = uv * u_src_size + fract(float(u_frame_idx) * 0.618034);
        float hash = fract(sin(dot(noiseUV, vec2(12.9898, 78.233))) * 43758.5453);
        materialNoise = (hash - 0.5) * u_perceptual_noise_amp;
    }}
    float flatness = 1.0 - varianceGate;
    vec3 texturedBase = reconstructed + (materialNoise * flatness);
    vec3 combinedSignal = mix(texturedBase, sharpened, varianceGate);

    // 3x3 neighborhood clamp from already-fetched taps.
    vec3 minColor = min(cC, min(min(cN, cS), min(cE, cW)));
    minColor = min(minColor, min(min(cNW, cNE), min(cSW, cSE)));
    vec3 maxColor = max(cC, max(max(cN, cS), max(cE, cW)));
    maxColor = max(maxColor, max(max(cNW, cNE), max(cSW, cSE)));
    vec3 finalRgb = clamp(combinedSignal, minColor, maxColor);

    finalRgb += (ign(gl_FragCoord.xy) - 0.5) * (u_dither_amp * (1.0 / 255.0));

    // Noise-on: keep flat grain. Noise-off: soft gradients fall back to bilinear.
    vec3 outRgb = (u_perceptual_noise_enable != 0)
        ? finalRgb
        : mix(bilinear.rgb, finalRgb, varianceGate);
    return vec4(outRgb, bilinear.a);
}}

void main() {{
    vec2 p = v_pos * u_size * 0.5;
    vec2 b = u_size * 0.5;
    float distance = sdRoundedBox(p, b, u_radius);
    float smoothing = fwidth(distance);
    float alpha_mask = 1.0 - smoothstep(-smoothing, smoothing, distance);

    vec2 uv = (u_flip_y != 0) ? vec2(v_uv.x, 1.0 - v_uv.y) : v_uv;
    vec4 color = sampleAsgsr(uv);
    f_color = vec4(color.rgb, color.a) * alpha_mask;
}}
"#
        ,
        extensions = extensions,
        sampler = sampler
    )
}

