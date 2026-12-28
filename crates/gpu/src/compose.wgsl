// Photosplice GPU compositor kernels.
//
// Every pass renders one chunk of the canvas into a straight-alpha RGBA32F accumulator, reading
// its inputs with `textureLoad` at the same pixel. Effect-map kernels (`fs_m*`) render
// single-channel maps over a layer's effect region instead (`chunk` = the region). The functions mirror `photosplice-compose`
// (the CPU reference) operation for operation; keep them in sync.

struct Chunk {
    origin: vec2<i32>,
    size: vec2<i32>,
};

struct Op {
    mode: i32,
    kind: i32,
    flags: u32,
    _pad0: u32,
    opacity: f32,
    mask_density: f32,
    mask_default: f32,
    fill: f32,       // layer Fill for fs_blend (psblend::composite_fill); 1 elsewhere
    tex_origin: vec2<i32>,
    tex_size: vec2<i32>,
    mask_origin: vec2<i32>,
    mask_size: vec2<i32>,
    color: vec4<f32>,
    p0: vec4<f32>,
    p1: vec4<f32>,
    p2: vec4<f32>,
    p3: vec4<f32>,
    map_origin: vec2<i32>,
    map_size: vec2<i32>,
    p4: vec4<f32>,
};

const F_MASK: u32 = 1u;          // layer has an enabled mask
const F_MASK_TEX: u32 = 2u;      // mask pixels live in `mask_tex`
const F_TEX: u32 = 4u;           // layer pixels live in `layer_tex`
const F_GRADIENT: u32 = 8u;      // gradient fill (stops in `lut_tex`)
const F_KNOCKOUT: u32 = 16u;     // effect paint: the layer knocks out the coverage (drop shadow)
const F_NO_LAYER: u32 = 32u;    // effect merge: A already holds the layer (only the opacity mix)
const F_OUTLINE: u32 = 131072u;      // outside strokes: filled shape outline (effects::outline_share)
const F_VECTOR: u32 = 64u;       // effect paint: shape layer (outside stroke never inside)
const F_ATOP: u32 = 128u;        // effect merge: clipped layer over an opaque base
const F_GATE: u32 = 256u;        // effect paint: coverage only inside the layer's shape
const F_REL: u32 = 512u;         // effect paint: coverage relative to the layer's alpha
const F_STROKE_OUT: u32 = 1024u; // effect paint: outside stroke band
const F_FIRST: u32 = 2048u;      // outside strokes: nothing accumulated yet
const F_CHANNELS: u32 = 4096u;   // lerp: per-channel weights in p0 (channel restrictions)
const F_LAB: u32 = 65536u;      // Lab document: Normal mixes in CIELAB
const F_HDR: u32 = 262144u;     // 32-bit float document: HDR blends and Exposure retain values above 1
const F_QUANT: u32 = 32768u;    // lerp: A rounded to p0.x steps (adjustment results, integer docs)
const F_ADD_DIFF: u32 = 16384u;  // lerp: A + (B - C) premultiplied (clips on pass-through groups)
const F_BLEND_IF: u32 = 524288u; // lerp: B back towards A by the Blend If ranges in p0..p3
const F_TEXT_GAMMA: u32 = 8192u; // blend / atop / fx merge: type layer, mix coverage at gamma p4.w
const F_COVER_MIX: u32 = 2097152u; // lerp: A towards B by C's alpha (emboss halves, effects::mix_premul)
const F_ROUND8: u32 = 4194304u;  // layer result: opaque colour rounded to 8-bit levels (compose::quantize_opaque)
const F_ROUND16: u32 = 8388608u; // layer result: opaque colour rounded to 16-bit (32768) levels
const F_MAP_MIX: u32 = 16777216u; // lerp: an inside stroke part B over the layer A by its band (C: the shape)
const F_DEEP: u32 = 67108864u; // 16-bit document: Darker / Lighter Color in 32768 levels (psblend::pick_lum)
const F_SHARE_MIX: u32 = 33554432u; // lerp: A towards B by (1 - c) / (2 - c), c = C's alpha (compose::passthrough_fill_share)

@group(0) @binding(0) var<uniform> chunk: Chunk;
@group(0) @binding(1) var<uniform> op: Op;
@group(1) @binding(0) var tex_a: texture_2d<f32>;
@group(1) @binding(1) var tex_b: texture_2d<f32>;
@group(1) @binding(2) var layer_tex: texture_2d<f32>;
@group(1) @binding(3) var mask_tex: texture_2d<f32>;
@group(1) @binding(4) var lut_tex: texture_2d<f32>;
@group(1) @binding(5) var tex_c: texture_2d<f32>;
@group(1) @binding(6) var map_tex: texture_2d<f32>;
@group(1) @binding(7) var pat_tex: texture_2d<f32>;

struct VOut { @builtin(position) pos: vec4<f32> };

@vertex
fn vs(@builtin(vertex_index) vi: u32) -> VOut {
    let uv = vec2(f32((vi << 1u) & 2u), f32(vi & 2u));
    return VOut(vec4(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, 0.0, 1.0));
}

fn local(pos: vec4<f32>) -> vec2<i32> { return vec2<i32>(floor(pos.xy)); }
fn doc_px(p: vec2<i32>) -> vec2<i32> { return chunk.origin + p; }

fn inside(p: vec2<i32>, size: vec2<i32>) -> bool {
    return p.x >= 0 && p.y >= 0 && p.x < size.x && p.y < size.y;
}

// Rust's f32::round (half away from zero) for non-negative inputs.
fn round_half_up(x: f32) -> f32 { return floor(x + 0.5); }
fn rem_euclid(x: f32, m: f32) -> f32 { return x - floor(x / m) * m; }

fn mask_value(d: vec2<i32>) -> f32 {
    if ((op.flags & F_MASK) == 0u) {
        return 1.0;
    }
    var v = op.mask_default;
    if ((op.flags & F_MASK_TEX) != 0u) {
        let m = d - op.mask_origin;
        if (inside(m, op.mask_size)) {
            v = textureLoad(mask_tex, m, 0).r;
        }
    }
    return 1.0 - op.mask_density * (1.0 - v);
}

fn lut(row: i32, v: f32) -> f32 {
    let x = clamp(v, 0.0, 1.0) * 4095.0;
    let i = i32(floor(x));
    let j = min(i + 1, 4095);
    let f = x - f32(i);
    return textureLoad(lut_tex, vec2(i, row), 0).r * (1.0 - f) + textureLoad(lut_tex, vec2(j, row), 0).r * f;
}

// A gradient's colour and alpha at `t` (plan::ramp_rows): rows 0..3 of `lut_tex` sampled at
// `t · 4095`, or, when row 4 starts with 1, one entry per location read at `t · 4096` (entry 4096
// in row 4's texels 1..4), as the CPU interpolates a noise gradient's 4097 stops.
fn ramp_entry(i: i32) -> vec4<f32> {
    if (i >= 4096) {
        return vec4(textureLoad(lut_tex, vec2(1, 4), 0).r, textureLoad(lut_tex, vec2(2, 4), 0).r, textureLoad(lut_tex, vec2(3, 4), 0).r, textureLoad(lut_tex, vec2(4, 4), 0).r);
    }
    return vec4(textureLoad(lut_tex, vec2(i, 0), 0).r, textureLoad(lut_tex, vec2(i, 1), 0).r, textureLoad(lut_tex, vec2(i, 2), 0).r, textureLoad(lut_tex, vec2(i, 3), 0).r);
}

fn ramp(t: f32) -> vec4<f32> {
    if (textureLoad(lut_tex, vec2(0, 4), 0).r < 0.5) {
        return vec4(lut(0, t), lut(1, t), lut(2, t), lut(3, t));
    }
    let x = clamp(t, 0.0, 1.0) * 4096.0;
    let i = min(i32(floor(x)), 4096);
    return mix(ramp_entry(i), ramp_entry(min(i + 1, 4096)), x - f32(i));
}

fn gray(c: vec3<f32>) -> f32 { return 0.299 * c.r + 0.587 * c.g + 0.114 * c.b; }

// ---- blend modes (photosplice_color::blend + compose::psblend) ------------------------------

const M_NORMAL: i32 = 1;
const M_DISSOLVE: i32 = 2;

// Backdrop extremes within EDGE of 0 / 1 count as exact (psblend::EDGE): composited values that
// should be 1 come out a rounding step below it, which would flip Color Burn's corner case.
const EDGE: f32 = 1e-4;
fn color_burn(cb: f32, cs: f32) -> f32 {
    if (cb >= 1.0 - EDGE) { return 1.0; }
    if (cs <= 0.0) { return 0.0; }
    return 1.0 - min((1.0 - cb) / cs, 1.0);
}
fn color_dodge(cb: f32, cs: f32) -> f32 {
    if (cb <= EDGE) { return 0.0; }
    if (cs >= 1.0) { return 1.0; }
    return min(cb / (1.0 - cs), 1.0);
}
fn hard_light(cb: f32, cs: f32) -> f32 {
    if (cs <= 0.5) { return cb * 2.0 * cs; }
    let s = 2.0 * cs - 1.0;
    return cb + s - cb * s;
}
// The W3C curve, as Reference: D(cb) is the cubic below a quarter, sqrt above it.
fn soft_light_ps(cb: f32, cs: f32) -> f32 {
    if (cs <= 0.5) { return 2.0 * cb * cs + cb * cb * (1.0 - 2.0 * cs); }
    let b = max(cb, 0.0);
    var d = sqrt(b);
    if (b <= 0.25) { d = ((16.0 * b - 12.0) * b + 4.0) * b; }
    return 2.0 * cb * (1.0 - cs) + d * (2.0 * cs - 1.0);
}
fn vivid_light_ps(cb: f32, cs: f32) -> f32 {
    if (cs <= 0.5) {
        if (cs <= 0.0) { return 0.0; }
        return 1.0 - min((1.0 - cb) / (2.0 * cs), 1.0);
    }
    if (cs >= 1.0) { return 1.0; }
    return min(cb / (2.0 * (1.0 - cs)), 1.0);
}
fn vivid_light_generic(cb: f32, cs: f32) -> f32 {
    if (cs <= 0.5) {
        if (cb >= 1.0 - EDGE) { return 1.0; }
        if (cs <= 0.0) { return 0.0; }
        return 1.0 - min((1.0 - cb) / (2.0 * cs), 1.0);
    }
    if (cb <= EDGE) { return 0.0; }
    if (cs >= 1.0) { return 1.0; }
    return min(cb / (2.0 * (1.0 - cs)), 1.0);
}

// f32::MAX exactly. The decimal 3.40282347e38 is just above it: naga rounds it down, but browsers'
// WebGPU compiler rejects it, which left the web app without a GPU compositor.
const F32_MAX: f32 = 0x1.fffffep+127f;

fn blend_channel(mode: i32, cb: f32, cs: f32) -> f32 {
    // Linear Dodge / Divide clip at 1 at integer depths, at f32::MAX in 32-bit documents.
    let hi = select(1.0, F32_MAX, (op.flags & F_HDR) != 0u);
    switch mode {
        case 3: { return min(cb, cs); }                         // Darken
        case 4: { return cb * cs; }                             // Multiply
        case 5: { return color_burn(cb, cs); }                  // ColorBurn
        case 6: { return max(cb + cs - 1.0, 0.0); }             // LinearBurn
        case 8: { return max(cb, cs); }                         // Lighten
        case 9: { return cb + cs - cb * cs; }                   // Screen
        case 10: { return color_dodge(cb, cs); }                // ColorDodge
        case 11: { return min(cb + cs, hi); }                   // LinearDodge
        case 13: { return hard_light(cs, cb); }                 // Overlay
        case 14: { return soft_light_ps(cb, cs); }              // SoftLight
        case 15: { return hard_light(cb, cs); }                 // HardLight
        case 16: { return vivid_light_ps(cb, cs); }             // VividLight (Photoshop)
        case 17: { return clamp(cb + 2.0 * cs - 1.0, 0.0, 1.0); } // LinearLight
        case 18: {                                              // PinLight
            if (cs <= 0.5) { return min(cb, 2.0 * cs); }
            return max(cb, 2.0 * cs - 1.0);
        }
        case 19: {                                              // HardMix (Photoshop)
            // compose::psblend::hard_mix_ps: reaching the middle on the burn side, passing it on
            // the dodge side.
            let v = vivid_light_generic(cb, cs);
            return select(0.0, 1.0, (cs <= 0.5 && v >= 0.5 - 1e-6) || v > 0.5 + 1e-6);
        }
        case 20: { return abs(cb - cs); }                       // Difference
        case 21: { return cb + cs - 2.0 * cb * cs; }            // Exclusion
        case 22: { return max(cb - cs, 0.0); }                  // Subtract
        case 23: {                                              // Divide
            if (cs <= 0.0) { return select(1.0, 0.0, cb <= 0.0); }
            return min(cb / cs, hi);
        }
        case 28: {                                             // Reflect
            if (cs >= 1.0) { return 1.0; }
            return min(cb * cb / (1.0 - cs), 1.0);
        }
        case 29: {                                             // Glow
            if (cb >= 1.0) { return 1.0; }
            return min(cs * cs / (1.0 - cb), 1.0);
        }
        case 30: { return 1.0 - abs(1.0 - cb - cs); }            // Negation
        case 31: {                                             // XOR (8-bit channel operation)
            let b = u32(floor(clamp(cb, 0.0, 1.0) * 255.0 + 0.5));
            let s = u32(floor(clamp(cs, 0.0, 1.0) * 255.0 + 0.5));
            return f32(b ^ s) / 255.0;
        }
        case 32: {                                             // Paint.NET Color Burn
            if (cs <= 0.0) { return 0.0; }
            return max(1.0 - (1.0 - cb) / cs, 0.0);
        }
        case 33: {                                             // Paint.NET Color Dodge
            if (cs >= 1.0) { return 1.0; }
            return min(cb / (1.0 - cs), 1.0);
        }
        default: { return cs; }                                 // Normal, Dissolve, PassThrough
    }
}

// adjust::range_hue_depth: where a hue (turns) falls among Hue/Saturation's colour ranges.
fn range_hue(h: f32, eight_bit: bool) -> f32 {
    let deg = rem_euclid(h, 1.0) * 360.0;
    let k = min(floor(deg / 60.0), 5.0);
    let f = deg / 60.0 - k;
    // Steps behind per sextant: f, 1, 2, 2 + f, 3, 4 (8 bits: f, ½, 1½, 1½ + f, 2½, 3).
    var steps = k - select(0.0, 1.0, k >= 3.0);
    if (k < 1.0 || (k >= 3.0 && k < 4.0)) { steps = steps + f; }
    if (eight_bit) { steps = steps - select(0.0, 0.5, k >= 1.0) - select(0.0, 0.5, k >= 5.0); }
    return rem_euclid(deg - steps * 60.0 / 255.0, 360.0) / 360.0;
}

fn lum(c: vec3<f32>) -> f32 { return 0.3 * c.r + 0.59 * c.g + 0.11 * c.b; }

// photosplice_color::blend::clip_color: towards grey until within 0..top; a luminosity outside
// that range has no in-gamut colour (and max − lum is rounding noise), so it gives its grey.
fn clip_color(c: vec3<f32>, top: f32) -> vec3<f32> {
    let l = lum(c);
    let n = min(min(c.r, c.g), c.b);
    let x = max(max(c.r, c.g), c.b);
    var out = c;
    if (n < 0.0) {
        let d = l - n;
        if (l > 0.0 && d > 0.0) { out = l + (out - l) * l / d; } else { out = vec3(l); }
    }
    if (x > top) {
        let d = x - l;
        if (l < top && d > 0.0) { out = l + (out - l) * (top - l) / d; } else { out = vec3(l); }
    }
    return out;
}
fn set_lum(c: vec3<f32>, l: f32, top: f32) -> vec3<f32> { return clip_color(c + (l - lum(c)), top); }
// compose::adjust::preserve_luminosity_8bit: Photo Filter's Preserve Luminosity in whole levels.
fn preserve_luminosity_8bit(f: vec3<f32>, c: vec3<f32>) -> vec3<f32> {
    let f8 = floor(clamp(f, vec3(0.0), vec3(1.0)) * 255.0 + 0.5);
    let c8 = clamp(c, vec3(0.0), vec3(1.0)) * 255.0;
    let lum_target = floor(lum(c8) + 0.5 + 1e-3);
    var o = f8 + (lum_target - ceil(lum(f8) - 0.5 - 1e-3));
    let n = min(o.r, min(o.g, o.b));
    let x = max(o.r, max(o.g, o.b));
    if (n < 0.0) {
        var k = 0.0;
        if (lum_target - n > 0.0) { k = lum_target / (lum_target - n); }
        o = lum_target + (o - lum_target) * k;
    }
    if (x > 255.0) {
        var k = 0.0;
        if (x - lum_target > 0.0) { k = (255.0 - lum_target) / (x - lum_target); }
        o = lum_target + (o - lum_target) * k;
    }
    return o / 255.0;
}
// Darker / Lighter Color's luminance (psblend::pick_lum): the document's levels by 15-bit weights,
// rounded to a whole level, halves up. 8 bits: on-grid colours sum exactly (below 2^24 in f32), a
// colour between levels keeps its fraction. 16 bits: each channel rounded to 32768 levels, summed
// in integers (past f32's exact range).
fn pick_lum(c: vec3<f32>) -> f32 {
    if ((op.flags & F_DEEP) != 0u) {
        let q = vec3<u32>(round(clamp(c, vec3(0.0), vec3(1.0)) * 32768.0));
        return f32((q.x * 9830u + q.y * 19334u + q.z * 3604u + 16384u) >> 15u);
    }
    let l = clamp(c, vec3(0.0), vec3(1.0)) * 255.0;
    let r = round(l);
    let w = vec3(9830.0, 19334.0, 3604.0);
    if (all(abs(l - r) < vec3(1e-3))) { return floor((dot(r, w) + 16384.0) / 32768.0); }
    return floor(dot(l, w / 32768.0) + 0.5);
}
// pick_lum of a source (psblend::pick_source): on 8-bit documents, of the byte pixel nearest it;
// the backdrop keeps its fractions. floor plus the fraction's own test, as the CPU's round()
// (WGSL's round() takes halves to even).
fn source_pick_lum(c: vec3<f32>) -> f32 {
    if ((op.flags & F_DEEP) != 0u) { return pick_lum(c); }
    let s = clamp(c, vec3(0.0), vec3(1.0)) * 255.0;
    return pick_lum((floor(s) + select(vec3(0.0), vec3(1.0), fract(s) >= vec3(0.5))) / 255.0);
}
fn sat(c: vec3<f32>) -> f32 { return max(max(c.r, c.g), c.b) - min(min(c.r, c.g), c.b); }
fn set_sat(c: vec3<f32>, s: f32) -> vec3<f32> {
    let mx = max(max(c.r, c.g), c.b);
    let mn = min(min(c.r, c.g), c.b);
    if (mx > mn) { return (c - mn) * s / (mx - mn); }
    return vec3(0.0);
}

fn blend_rgb(mode: i32, cb: vec3<f32>, cs: vec3<f32>) -> vec3<f32> {
    // blend_rgb_within: 32-bit documents keep values above 1 (f32::MAX).
    let top = select(1.0, F32_MAX, (op.flags & F_HDR) != 0u);
    switch mode {
        case 24: { return set_lum(set_sat(cs, sat(cb)), lum(cb), top); } // Hue
        case 25: { return set_lum(set_sat(cb, sat(cs)), lum(cb), top); } // Saturation
        case 26: { return set_lum(cs, lum(cb), top); }                  // Color
        case 27: { return set_lum(cb, lum(cs), top); }                  // Luminosity
        case 7: { // DarkerColor
            if (top > 1.0) { return select(cb, cs, lum(cs) < lum(cb)); }
            return select(cb, cs, source_pick_lum(cs) < pick_lum(cb));
        }
        case 12: { // LighterColor
            if (top > 1.0) { return select(cb, cs, lum(cs) > lum(cb)); }
            return select(cb, cs, source_pick_lum(cs) > pick_lum(cb));
        }
        default: {
            return vec3(blend_channel(mode, cb.r, cs.r), blend_channel(mode, cb.g, cs.g), blend_channel(mode, cb.b, cs.b));
        }
    }
}

fn composite(mode: i32, b: vec4<f32>, s: vec4<f32>, opacity: f32) -> vec4<f32> {
    let ab = b.a;
    let as_ = s.a * opacity;
    if (as_ <= 0.0) { return b; }
    if ((op.flags & F_LAB) != 0u && mode == M_NORMAL && ab > 0.0) {
        // psblend::composite on Lab documents: Normal mixes in CIELAB.
        let ao = as_ + ab * (1.0 - as_);
        let m = srgb_to_lab(b.rgb) * (ab * (1.0 - as_) / ao) + srgb_to_lab(s.rgb) * (as_ / ao);
        return vec4(lab_to_srgb(m), ao);
    }
    var cb = b.rgb;
    var cs = s.rgb;
    if ((op.flags & F_LAB) != 0u && mode != M_NORMAL) {
        // A Lab document keeps colours outside sRGB; the other modes blend the screen colour.
        cb = clamp(cb, vec3(0.0), vec3(1.0));
        cs = clamp(cs, vec3(0.0), vec3(1.0));
    }
    let bl = blend_rgb(mode, cb, cs);
    let ao = as_ + ab * (1.0 - as_);
    if (ao <= 0.0) { return vec4(0.0); }
    let rgb = ((1.0 - as_) * ab * cb + (1.0 - ab) * as_ * cs + as_ * ab * bl) / ao;
    return vec4(rgb, ao);
}

// `psblend::text_encode` / `text_decode`: linear light raised to 1 / gamma.
fn text_enc(c: vec3<f32>, g: f32) -> vec3<f32> {
    let l = vec3(srgb_to_linear(max(c.r, 0.0)), srgb_to_linear(max(c.g, 0.0)), srgb_to_linear(max(c.b, 0.0)));
    return pow(l, vec3(1.0 / g));
}
fn text_dec(v: vec3<f32>, g: f32) -> vec3<f32> {
    let l = pow(max(v, vec3(0.0)), vec3(g));
    return vec3(linear_to_srgb(l.r), linear_to_srgb(l.g), linear_to_srgb(l.b));
}

// `psblend::composite_gamma`: coverage mixed in the text blending space (type layers, 1.45).
fn composite_g(mode: i32, b: vec4<f32>, s: vec4<f32>, opacity: f32, gamma_on: bool) -> vec4<f32> {
    if (!gamma_on) { return composite(mode, b, s, opacity); }
    let ab = b.a;
    let as_ = s.a * opacity;
    if (as_ <= 0.0) { return b; }
    let bl = blend_rgb(mode, b.rgb, s.rgb);
    let ao = as_ + ab * (1.0 - as_);
    if (ao <= 0.0) { return vec4(0.0); }
    let g = op.p4.w; // psblend::text_gamma
    let pw = (1.0 - as_) * ab * text_enc(b.rgb, g) + (1.0 - ab) * as_ * text_enc(s.rgb, g) + as_ * ab * text_enc(bl, g);
    return vec4(text_dec(pw / ao, g), ao);
}

// psblend::fill_is_special: Color Burn, Linear Burn, Color Dodge, Linear Dodge, Vivid Light,
// Linear Light, Hard Mix, Difference (mode_index 5, 6, 10, 11, 16, 17, 19, 20).
fn fill_is_special(mode: i32) -> bool {
    return mode == 5 || mode == 6 || mode == 10 || mode == 11 || mode == 16 || mode == 17 || mode == 19 || mode == 20;
}

// psblend::composite_fill, with a single blend_rgb call (fs_blend's only composite: every
// inlined blend_rgb copy grows the shader, and WARP compiles it slowly). Normal modes take Fill
// as coverage; below 100% Fill the special eight blend a source pulled toward the mode's neutral
// colour (Hard Mix: (cb - f(1 - cs)) / (1 - f)) at `opacity`, Fill staying coverage over
// transparency. Lab documents mix Normal in CIELAB; type layers mix in the text gamma space.
fn composite_fill(mode: i32, b: vec4<f32>, s: vec4<f32>, opacity: f32, fill: f32, gamma_on: bool) -> vec4<f32> {
    let f = clamp(fill, 0.0, 1.0);
    let special = f < 1.0 && fill_is_special(mode);
    let ab = b.a;
    var over = s.a * opacity;
    var alone = over * f;
    if (!special) { over = alone; }
    if (over <= 0.0) { return b; }
    let ao = ab + (1.0 - ab) * alone;
    if (ao <= 0.0) { return vec4(0.0); }
    if (!special && !gamma_on && (op.flags & F_LAB) != 0u && mode == M_NORMAL && ab > 0.0) {
        let m = srgb_to_lab(b.rgb) * (ab * (1.0 - over) / ao) + srgb_to_lab(s.rgb) * (over / ao);
        return vec4(lab_to_srgb(m), ao);
    }
    var cb = b.rgb;
    var sr = s.rgb;
    if (!special && !gamma_on && (op.flags & F_LAB) != 0u && mode != M_NORMAL) {
        // A Lab document keeps colours outside sRGB; the other modes blend the screen colour
        // (psblend::composite).
        cb = clamp(cb, vec3(0.0), vec3(1.0));
        sr = clamp(sr, vec3(0.0), vec3(1.0));
    }
    var neutral = 0.0;
    if (mode == 5 || mode == 6) { neutral = 1.0; }
    if (mode == 16 || mode == 17) { neutral = 0.5; }
    var cs = sr;
    if (special) { cs = vec3(neutral) + (sr - vec3(neutral)) * f; }
    var bl = blend_rgb(mode, cb, cs);
    if (special && mode == 19) { bl = clamp((cb - f * (vec3(1.0) - sr)) / (1.0 - f), vec3(0.0), vec3(1.0)); }
    let wb = ab * (1.0 - over) / ao;
    let wbs = ab * over / ao;
    let ws = (1.0 - ab) * alone / ao;
    if (!gamma_on) { return vec4(wb * cb + wbs * bl + ws * sr, ao); }
    let g = op.p4.w;
    return vec4(text_dec(wb * text_enc(cb, g) + wbs * text_enc(bl, g) + ws * text_enc(sr, g), g), ao);
}

// photosplice_color::convert::{srgb_to_lab, lab_to_srgb_unclamped} (D50, Bradford to sRGB).
const D50: vec3<f32> = vec3(0.96422, 1.0, 0.82521);
fn lab_f(t: f32) -> f32 {
    if (t > 0.008856452) { return pow(t, 1.0 / 3.0); }   // (6/29)^3
    return t / 0.12841855 + 0.13793103;                    // 3 (6/29)^2, 4/29
}
fn lab_finv(t: f32) -> f32 {
    if (t > 0.20689656) { return t * t * t; }             // 6/29
    return 0.12841855 * (t - 0.13793103);
}
fn srgb_to_lab(c: vec3<f32>) -> vec3<f32> {
    let lin = vec3(srgb_to_linear(c.r), srgb_to_linear(c.g), srgb_to_linear(c.b));
    let x = (0.436074 * lin.r + 0.385064 * lin.g + 0.143080 * lin.b) / D50.x;
    let y = (0.222504 * lin.r + 0.716878 * lin.g + 0.060618 * lin.b) / D50.y;
    let z = (0.013932 * lin.r + 0.097104 * lin.g + 0.714173 * lin.b) / D50.z;
    let fx = lab_f(x);
    let fy = lab_f(y);
    let fz = lab_f(z);
    return vec3(116.0 * fy - 16.0, 500.0 * (fx - fy), 200.0 * (fy - fz));
}
fn lab_to_srgb(lab: vec3<f32>) -> vec3<f32> {
    let fy = (lab.x + 16.0) / 116.0;
    let fx = fy + lab.y / 500.0;
    let fz = fy - lab.z / 200.0;
    let xyz = vec3(lab_finv(fx) * D50.x, lab_finv(fy) * D50.y, lab_finv(fz) * D50.z);
    let r = 3.133856 * xyz.x - 1.616867 * xyz.y - 0.490615 * xyz.z;
    let g = -0.978768 * xyz.x + 1.916142 * xyz.y + 0.033454 * xyz.z;
    let b = 0.071945 * xyz.x - 0.228991 * xyz.y + 1.405243 * xyz.z;
    // Unclipped, as `lab_to_srgb_unclamped` (a Lab document keeps colours outside sRGB).
    return vec3(linear_to_srgb(r), linear_to_srgb(g), linear_to_srgb(b));
}

fn dissolve_noise(d: vec2<i32>) -> f32 {
    var h = (bitcast<u32>(d.x) * 0x8da6b343u) ^ (bitcast<u32>(d.y) * 0xd8163841u) ^ 0x9e3779b9u;
    h = h ^ (h >> 15u);
    h = h * 0x2c1b3c6du;
    h = h ^ (h >> 12u);
    return f32(h & 0xffffu) / 65536.0;
}

// ---- adjustments (compose::adjust) ----------------------------------------------------------

fn srgb_to_linear(v: f32) -> f32 {
    if (v <= 0.04045) { return v / 12.92; }
    return pow((v + 0.055) / 1.055, 2.4);
}
fn linear_to_srgb(v: f32) -> f32 {
    if (v <= 0.0031308) { return v * 12.92; }
    return 1.055 * pow(v, 1.0 / 2.4) - 0.055;
}
fn t_decode(v: f32, g: f32) -> f32 {
    if (g <= 0.0) { return srgb_to_linear(max(v, 0.0)); }
    return pow(max(v, 0.0), g);
}
fn t_encode(v: f32, g: f32) -> f32 {
    if (g <= 0.0) { return linear_to_srgb(max(v, 0.0)); }
    return pow(max(v, 0.0), 1.0 / g);
}

// compose::adjust::vib_cell: bilinear (gain, share) of the resolved Vibrance table whose gains
// start at `og` and shares at `os` in LUT row 0 (77 each, rows every 32 levels from 64, the last
// 31; columns 0.95, then every 0.1 from 0.9 down to 0).
fn vib_at(i: i32) -> f32 { return textureLoad(lut_tex, vec2(i, 0), 0).r; }
fn vib_cell(og: i32, os: i32, b: f32, keep0: f32) -> vec2<f32> {
    let bi = min(i32(max(floor((b - 64.0) / 32.0), 0.0)), 5);
    let b0 = 64.0 + 32.0 * f32(bi);
    let b1 = select(b0 + 32.0, 255.0, bi == 5);
    let tb = clamp((b - b0) / (b1 - b0), 0.0, 1.0);
    let keep = clamp(keep0, 0.0, 0.95);
    var ki = 0;
    if (keep < 0.9) { ki = min(i32(max(ceil((0.9 - keep) / 0.1 - 1e-4), 1.0)), 9); }
    let k0 = select(0.9 - 0.1 * f32(ki - 1), 0.95, ki == 0);
    let k1 = 0.9 - 0.1 * f32(ki);
    let tk = clamp((k0 - keep) / (k0 - k1), 0.0, 1.0);
    let a = bi * 11 + ki;
    let c = (bi + 1) * 11 + ki;
    let g = mix(mix(vib_at(og + a), vib_at(og + a + 1), tk), mix(vib_at(og + c), vib_at(og + c + 1), tk), tb);
    let s = mix(mix(vib_at(os + a), vib_at(os + a + 1), tk), mix(vib_at(os + c), vib_at(os + c + 1), tk), tb);
    return vec2(g, s);
}

fn rgb_to_hsl(c: vec3<f32>) -> vec3<f32> {
    let mx = max(max(c.r, c.g), c.b);
    let mn = min(min(c.r, c.g), c.b);
    let l = (mx + mn) / 2.0;
    if (abs(mx - mn) < 1e-7) { return vec3(0.0, 0.0, l); }
    let d = mx - mn;
    var s: f32;
    if (l > 0.5) { s = d / (2.0 - mx - mn); } else { s = d / (mx + mn); }
    var h: f32;
    if (mx == c.r) {
        h = rem_euclid((c.g - c.b) / d, 6.0);
    } else if (mx == c.g) {
        h = (c.b - c.r) / d + 2.0;
    } else {
        h = (c.r - c.g) / d + 4.0;
    }
    return vec3(h / 6.0, s, l);
}
fn hue_ch(p: f32, q: f32, t0: f32) -> f32 {
    let t = rem_euclid(t0, 1.0);
    if (t < 1.0 / 6.0) { return p + (q - p) * 6.0 * t; }
    if (t < 0.5) { return q; }
    if (t < 2.0 / 3.0) { return p + (q - p) * (2.0 / 3.0 - t) * 6.0; }
    return p;
}
fn hsl_to_rgb(h: f32, s: f32, l: f32) -> vec3<f32> {
    if (s <= 0.0) { return vec3(l); }
    var q: f32;
    if (l < 0.5) { q = l * (1.0 + s); } else { q = l + s - l * s; }
    let p = 2.0 * l - q;
    return vec3(hue_ch(p, q, h + 1.0 / 3.0), hue_ch(p, q, h), hue_ch(p, q, h - 1.0 / 3.0));
}

fn posterize(v: f32, n: f32) -> f32 {
    let x = round_half_up(clamp(v, 0.0, 1.0) * 255.0);
    let bin = min(floor(x * n / 256.0), n - 1.0);
    return floor(bin * 255.0 / (n - 1.0)) / 255.0;
}

// compose::adjust::posterize_in at 16 bits: bins of the 16-bit sample, landing on 8-bit levels
// through a 16-bit step. Every product and sum here is a whole number below 2^24, exact in f32;
// 16-bit layers reach the GPU as half floats, though, so a sample within their precision of a
// bin's edge can land in the neighbouring bin (the CPU, which exports, is exact).
fn posterize16(v: f32, n: f32) -> f32 {
    let x = floor(clamp(v, 0.0, 1.0) * 32768.0 + 0.5);
    let bin = min(floor(x * n / 32768.0), n - 1.0);
    let step = floor(bin * 32768.0 / (n - 1.0));
    return floor((step * 255.0 + 16384.0) / 32768.0) / 255.0;
}

// Document pixel being adjusted (for ordered dither).
var<private> adj_px: vec2<i32>;

fn lut_at(i: i32) -> f32 {
    return textureLoad(lut_tex, vec2(i % 4096, i / 4096), 0).r;
}

fn lut3(n: i32, r: i32, g: i32, b: i32) -> vec3<f32> {
    let i = ((b * n + g) * n + r) * 3;
    return vec3(lut_at(i), lut_at(i + 1), lut_at(i + 2));
}

fn bayer4(p: vec2<i32>) -> f32 {
    var m = array<f32, 16>(0.0, 8.0, 2.0, 10.0, 12.0, 4.0, 14.0, 6.0, 3.0, 11.0, 1.0, 9.0, 15.0, 7.0, 13.0, 5.0);
    return (m[(p.y & 3) * 4 + (p.x & 3)] + 0.5) / 16.0 - 0.5;
}

// compose::adjust::lut3d_sample
fn color_lookup(c: vec3<f32>, n: i32, tetra: bool) -> vec3<f32> {
    let m = f32(n - 1);
    let pos = clamp(c, vec3(0.0), vec3(1.0)) * m;
    let i0 = min(vec3<i32>(floor(pos)), vec3(n - 2));
    let f = pos - vec3<f32>(i0);
    let r = i0.x;
    let g = i0.y;
    let b = i0.z;
    if (tetra) {
        let c000 = lut3(n, r, g, b);
        let c111 = lut3(n, r + 1, g + 1, b + 1);
        if (f.x > f.y) {
            if (f.y > f.z) {
                return (1.0 - f.x) * c000 + (f.x - f.y) * lut3(n, r + 1, g, b) + (f.y - f.z) * lut3(n, r + 1, g + 1, b) + f.z * c111;
            } else if (f.x > f.z) {
                return (1.0 - f.x) * c000 + (f.x - f.z) * lut3(n, r + 1, g, b) + (f.z - f.y) * lut3(n, r + 1, g, b + 1) + f.y * c111;
            }
            return (1.0 - f.z) * c000 + (f.z - f.x) * lut3(n, r, g, b + 1) + (f.x - f.y) * lut3(n, r + 1, g, b + 1) + f.y * c111;
        }
        if (f.z > f.y) {
            return (1.0 - f.z) * c000 + (f.z - f.y) * lut3(n, r, g, b + 1) + (f.y - f.x) * lut3(n, r, g + 1, b + 1) + f.x * c111;
        } else if (f.z > f.x) {
            return (1.0 - f.y) * c000 + (f.y - f.z) * lut3(n, r, g + 1, b) + (f.z - f.x) * lut3(n, r, g + 1, b + 1) + f.x * c111;
        }
        return (1.0 - f.y) * c000 + (f.y - f.x) * lut3(n, r, g + 1, b) + (f.x - f.z) * lut3(n, r + 1, g + 1, b) + f.z * c111;
    }
    let c00 = mix(lut3(n, r, g, b), lut3(n, r + 1, g, b), f.x);
    let c10 = mix(lut3(n, r, g + 1, b), lut3(n, r + 1, g + 1, b), f.x);
    let c01 = mix(lut3(n, r, g, b + 1), lut3(n, r + 1, g, b + 1), f.x);
    let c11 = mix(lut3(n, r, g + 1, b + 1), lut3(n, r + 1, g + 1, b + 1), f.x);
    return mix(mix(c00, c10, f.y), mix(c01, c11, f.y), f.z);
}

// One Selective Color range: its CMYK percentages (LUT row 0, 4 per range) weighted by `w`.
// The ink moves towards a target clamped to 0..1 (mirrors compose::adjust::selective_color).
fn selective_row(r: i32, w: f32, c: vec3<f32>, relative: bool) -> vec3<f32> {
    let k = lut_at(r * 4 + 3) / 100.0;
    let a = vec3(lut_at(r * 4), lut_at(r * 4 + 1), lut_at(r * 4 + 2)) / 100.0;
    if (relative) {
        let ink = 1.0 - c;
        let t = ink * (1.0 + a) * (1.0 + k);
        return select(vec3(0.0), (clamp(t, vec3(0.0), vec3(1.0)) - ink) * w, w > 0.0);
    }
    // Absolute: the percentage and the black one as factors, held so the ink stays in 0..1.
    let ink = 1.0 - c;
    let d = clamp((1.0 + a) * (1.0 + k) - vec3(1.0), -ink, vec3(1.0) - ink);
    return select(vec3(0.0), d * w, w > 0.0);
}

// compose::adjust::sc_hdr_encode, one channel: sRGB up to 1, above it the inverse of
// v = 1 + 15 (bˣ − 1) / (b − 1), b = SC_HDR_BASE; negative values read as 0.
fn sc_hdr_encode(v0: f32) -> f32 {
    let v = max(v0, 0.0);
    if (v <= 1.0) {
        if (v <= 0.0031308) { return v * 12.92; }
        return 1.055 * pow(v, 1.0 / 2.4) - 0.055;
    }
    let b = 21.108936;
    return 1.0 + log(1.0 + (v - 1.0) * (b - 1.0) / 15.0) / log(b);
}

// compose::adjust::sc_hdr_decode, one channel.
fn sc_hdr_decode(e: f32) -> f32 {
    if (e <= 1.0) {
        if (e <= 0.04045) { return e / 12.92; }
        return pow((e + 0.055) / 1.055, 2.4);
    }
    let b = 21.108936;
    return 1.0 + 15.0 * (pow(b, e - 1.0) - 1.0) / (b - 1.0);
}

// compose::adjust::selective_color (ranges × CMYK percentages in LUT row 0); in a 32-bit document
// (F_HDR) on values encoded with headroom and not clipped (compose::adjust::selective_color_hdr).
fn selective_color(c: vec3<f32>, relative: bool) -> vec3<f32> {
    if ((op.flags & F_HDR) != 0u) {
        let e = vec3(sc_hdr_encode(c.r), sc_hdr_encode(c.g), sc_hdr_encode(c.b)) * 0.5;
        let o = (e - selective_delta(e, relative)) * 2.0;
        return vec3(sc_hdr_decode(o.r), sc_hdr_decode(o.g), sc_hdr_decode(o.b));
    }
    return clamp(c - selective_delta(c, relative), vec3(0.0), vec3(1.0));
}

// The ink moves of every range (compose::adjust::selective_color_unclamped). Written without
// loops: FXC (D3D12) aborts compiling loops with dynamic indexing inside `adjust`'s switch.
fn selective_delta(c: vec3<f32>, relative: bool) -> vec3<f32> {
    let mx = max(max(c.r, c.g), c.b);
    let mn = min(min(c.r, c.g), c.b);
    let md = c.r + c.g + c.b - mx - mn;
    var delta = selective_row(0, select(0.0, mx - md, c.r >= mx), c, relative);
    delta += selective_row(1, select(0.0, md - mn, c.b <= mn), c, relative);
    delta += selective_row(2, select(0.0, mx - md, c.g >= mx), c, relative);
    delta += selective_row(3, select(0.0, md - mn, c.r <= mn), c, relative);
    delta += selective_row(4, select(0.0, mx - md, c.b >= mx), c, relative);
    delta += selective_row(5, select(0.0, md - mn, c.g <= mn), c, relative);
    delta += selective_row(6, max((mn - 0.5) * 2.0, 0.0), c, relative);
    delta += selective_row(7, clamp(1.0 - abs(mx - 0.5) - abs(mn - 0.5), 0.0, 1.0), c, relative);
    delta += selective_row(8, max((0.5 - mx) * 2.0, 0.0), c, relative);
    return delta;
}

// Exposure on one channel (p = exposure scale, offset, gamma, transfer gamma). Per channel, not a
// loop over `c[i]`: FXC aborts on that inside `adjust`'s switch.
fn exposure(v: f32, p: vec4<f32>) -> f32 {
    if ((op.flags & F_HDR) != 0u) {
        let lin = v * p.x + p.y;
        if (p.z == 1.0) { return lin; }
        return sign(lin) * pow(abs(lin), 1.0 / p.z);
    }
    if (p.x == 1.0 && p.y == 0.0 && p.z == 1.0) { return v; }
    let lin = pow(max(t_decode(v, p.w) * p.x + p.y, 0.0), 1.0 / p.z);
    if (p.w == 2.2) { return clamp(exposure_encode(lin), 0.0, 1.0); }
    return clamp(t_encode(lin, p.w), 0.0, 1.0);
}

// compose::adjust::exposure_encode: an RGB document's 2.2 power with a linear toe near black.
fn exposure_encode(v: f32) -> f32 {
    if (v < 2.44e-4) { return max(v, 0.0) * 93.4; }
    return pow(v, 1.0 / 2.2);
}

// Mirrors compose::adjust::levels_float; coefficients are master, R, G, B in LUT row 0.
fn levels_float(record: i32, v: f32) -> f32 {
    let base = record * 5;
    let t = (v - lut_at(base)) / max(lut_at(base + 1) - lut_at(base), 0.000001);
    let mapped = sign(t) * pow(abs(t), 1.0 / lut_at(base + 2));
    return lut_at(base + 3) + mapped * (lut_at(base + 4) - lut_at(base + 3));
}

fn tone_channel(row: i32, v: f32, identity: f32, extrapolate: f32) -> f32 {
    if (identity > 0.5) { return v; }
    // Mirrors compose::adjust::lut_extended: past 0..1 along the end segments' slopes, measured
    // over TONE_SLOPE_SPAN (16) table steps.
    if (extrapolate > 0.5 && abs(v) <= 3.0e38) {
        if (v < 0.0) {
            let a = textureLoad(lut_tex, vec2(0, row), 0).r;
            let b = textureLoad(lut_tex, vec2(16, row), 0).r;
            return a + v * (b - a) * (4095.0 / 16.0);
        }
        if (v > 1.0) {
            let a = textureLoad(lut_tex, vec2(4079, row), 0).r;
            let b = textureLoad(lut_tex, vec2(4095, row), 0).r;
            return b + (v - 1.0) * (b - a) * (4095.0 / 16.0);
        }
    }
    return lut(row, v);
}

fn adjust(c: vec3<f32>) -> vec3<f32> {
    let hdr = (op.flags & F_HDR) != 0u;
    let p0 = op.p0;
    let p1 = op.p1;
    let p2 = op.p2;
    let p3 = op.p3;
    switch op.kind {
        case 1: { return 1.0 - c; }                                            // Invert
        case 2: {                                                              // Threshold (compose::adjust::threshold_white)
            // p0.x = 8-bit level; p0.y = 1: 8-bit levels, 2: 16-bit samples against p0.z, 0: float.
            // Sums of 30 R + 59 G + 11 B over whole samples are exact in f32.
            var white = lum(c) * 255.0 >= p0.x;
            if p0.y > 0.5 {
                let q = select(32768.0, 255.0, p0.y < 1.5);
                let v = floor(clamp(c, vec3(0.0), vec3(1.0)) * q + 0.5);
                let s = 30.0 * v.r + 59.0 * v.g + 11.0 * v.b;
                white = select(s >= 100.0 * p0.z, s > 100.0 * p0.x - 50.0, p0.y < 1.5);
            }
            return vec3(select(0.0, 1.0, white));
        }
        case 3: {                                                              // Posterize (p0.x levels; p0.y = 1: 16-bit)
            if p0.y > 0.5 { return vec3(posterize16(c.r, p0.x), posterize16(c.g, p0.x), posterize16(c.b, p0.x)); }
            return vec3(posterize(c.r, p0.x), posterize(c.g, p0.x), posterize(c.b, p0.x));
        }
        case 4: {                                                              // B/C legacy: brightness before (p0.x) or after (p0.w) contrast around the pivot (p0.z); 32-bit unclipped
            let v = (c + p0.x - p0.z) * p0.y + p0.z + p0.w;
            if (hdr) { return v; }
            return clamp(v, vec3(0.0), vec3(1.0));
        }
        case 6: { return vec3(exposure(c.r, p0), exposure(c.g, p0), exposure(c.b, p0)); }  // Exposure
        case 7: { return vec3(tone_channel(0, c.r, p0.x, p0.w), tone_channel(1, c.g, p0.y, p0.w), tone_channel(2, c.b, p0.z, p0.w)); } // Levels / Curves / B/C / Color balance
        case 17: { return vec3(levels_float(0, levels_float(1, c.r)), levels_float(0, levels_float(2, c.g)), levels_float(0, levels_float(3, c.b))); }
        case 8: {                                                              // Hue/Saturation
            let hsl = rgb_to_hsl(c);
            var hh: f32;
            var ss: f32;
            // Range edits (LUT rows indexed by the original hue), in full however dull the
            // colour (adjust.rs, Hue/Saturation).
            var dh = 0.0;
            var ds = 0.0;
            var dl = 0.0;
            if (p1.x > 0.5) {
                let rh = range_hue(hsl.x, p1.z > 0.5);
                dh = lut(0, rh);
                // Row 1 holds the ranges' saturation factor excess.
                ds = lut(1, rh);
                dl = lut(2, rh);
            }
            // adjust::master_and_range_saturation: the master's factor times the ranges'.
            let ms = clamp(p0.y, -1.0, 0.999);
            let mk = select(1.0 + ms, 1.0 / (1.0 - ms), ms > 0.0);
            let ke = mk * (1.0 + max(ds, -1.0)) - 1.0;
            var sat = select(max(ke, -1.0), 1.0 - 1.0 / (1.0 + ke), ke > 0.0);
            if (p0.w > 0.5) { sat = clamp(p0.y, -1.0, 1.0); }
            // 32-bit: the master alone reaches its own steps (compose::adjust, Hue/Saturation).
            if (p1.y > 0.5 && ds == 0.0) { sat = clamp(p0.y, -1.0, 1.0); }
            let light = clamp(p0.z + dl, -1.0, 1.0);
            var rgb: vec3<f32>;
            if (p0.w > 0.5) {
                // Colorize: lightness moves the HSL lightness (mirrors compose::adjust::hue_saturation).
                hh = rem_euclid(p0.x, 360.0) / 360.0;
                ss = min(abs(sat), 1.0);
                var ll = hsl.z;
                if (light > 0.0) { ll = ll + (1.0 - ll) * light; } else { ll = ll * (1.0 + light); }
                if (p1.z > 0.5) {
                    // 8 bits: whole levels (compose::adjust::colorize_lightness_8bit).
                    let q = round(clamp(c, vec3(0.0), vec3(1.0)) * 255.0);
                    let l0 = floor((max(q.r, max(q.g, q.b)) + min(q.r, min(q.g, q.b))) / 2.0);
                    let k = abs(p1.w);
                    var v = l0 * (255.0 - k) / 255.0;
                    if (p1.w > 0.0) { v = l0 + (255.0 - l0) * k / 255.0; }
                    ll = floor(v + 0.5) / 255.0;
                }
                if (hdr && light > 0.0) {
                    // 32-bit: the chroma also shrinks by 1 - light about the moved lightness.
                    return clamp(vec3(ll) + (hsl_to_rgb(hh, ss, ll) - vec3(ll)) * (1.0 - light), vec3(0.0), vec3(1.0));
                }
                return clamp(hsl_to_rgb(hh, ss, ll), vec3(0.0), vec3(1.0));
            } else {
                // Saturation scales about the HSL lightness, held where the smallest channel would
                // go below 0 (mirrors compose::adjust::hue_saturation).
                var ml = clamp(p0.z, -1.0, 1.0);
                var src = hsl;
                if (p1.z > 0.5 && ml != 0.0) {
                    // 8 bits: the Lightness first, in whole levels (compose::adjust::lightness_8bit).
                    let q = round(clamp(c, vec3(0.0), vec3(1.0)) * 255.0);
                    let k8 = abs(p1.w);
                    var v = q * (255.0 - k8) / 255.0;
                    if (p1.w > 0.0) { v = q + (255.0 - q) * k8 / 255.0; }
                    src = rgb_to_hsl(floor(v + 0.5) / 255.0);
                    ml = 0.0;
                }
                hh = rem_euclid(src.x + (p0.x + dh) / 360.0, 1.0);
                if (p1.y > 0.5) {
                    // 32-bit: the chroma about the lightness, not the HSL saturation, which
                    // divides by zero at lightness 1 (compose::adjust::hue_saturation_ranged).
                    let d = max(max(c.r, c.g), c.b) - min(min(c.r, c.g), c.b);
                    rgb = c;
                    if (d > 0.0 && d <= 3.0e38) {
                        let lo = hsl.z - d / 2.0;
                        let hi = hsl.z + d / 2.0;
                        rgb = vec3(hue_ch(lo, hi, hh + 1.0 / 3.0), hue_ch(lo, hi, hh), hue_ch(lo, hi, hh - 1.0 / 3.0));
                    }
                } else {
                    rgb = hsl_to_rgb(hh, src.y, src.z);
                }
                // A range's lightness comes before the saturation step: a raise towards the
                // brightest channel, a cut towards the darkest (adjust::hue_saturation_ranged).
                let rl = clamp(dl, -1.0, 1.0);
                let hi = max(rgb.r, max(rgb.g, rgb.b));
                let lo = min(rgb.r, min(rgb.g, rgb.b));
                if (rl > 0.0) {
                    rgb = rgb + (hi - rgb) * rl;
                } else if (rl < 0.0) {
                    rgb = rgb + (lo - rgb) * -rl;
                }
                // The master lightness towards white or black: before the saturation step when
                // set (but for 32-bit without ranges; adjust::hue_saturation_ranged).
                let first = ml != 0.0 && !(p1.y > 0.5 && p1.x < 0.5);
                if (first) {
                    if (ml > 0.0) { rgb = rgb + (1.0 - rgb) * ml; } else if (ml < 0.0) { rgb = rgb * (1.0 + ml); }
                }
                let mx = max(rgb.r, max(rgb.g, rgb.b));
                let mn = min(rgb.r, min(rgb.g, rgb.b));
                let mid = (mx + mn) * 0.5;
                var k = 1.0 + sat;
                if (p1.y > 0.5) {
                    // 32-bit: Reference's stepped factor in whole numbers (adjust::hdr_saturation_factor).
                    if (sat <= 0.0) {
                        k = 1.0 - floor(min(-sat, 1.0) * 256.0 + 1e-4) / 256.0;
                    } else {
                        let steps = min(u32(floor(min(sat, 1.0) * 254.0 + 1e-4)), 254u);
                        k = f32(min(65280u / (255u - steps), 32767u)) / 256.0;
                    }
                } else if (sat > 0.0) {
                    // +100 % scales by 128 at most (adjust::SATURATION_FACTOR_MAX).
                    k = min(1.0 / max(1.0 - sat, 1e-6), 128.0);
                    if (p1.y < 0.5 && mn < mid) { k = min(k, mid / (mid - mn)); }
                    // Nor the largest above 1 (adjust::hue_saturation_scale).
                    if (p1.y < 0.5 && mx > mid) { k = min(max(k, 1.0), max((1.0 - mid) / (mx - mid), 1.0)); }
                }
                rgb = mid + (rgb - mid) * k;
                if (!first) {
                    if (ml > 0.0) { rgb = rgb + (1.0 - rgb) * ml; } else if (ml < 0.0) { rgb = rgb * (1.0 + ml); }
                }
            }
            // 32-bit documents keep channels outside 0..1 (adjust::hue_saturation_ranged).
            if (p1.y > 0.5) { return rgb; }
            return clamp(rgb, vec3(0.0), vec3(1.0));
        }
        case 9: {                                                              // Vibrance
            // compose::adjust::vibrance_measured: from the slider's resolved tables (LUT row 0),
            // the brightest channel's gain and the distances' strength in linear light, skin hues
            // blended in by weight; then Saturation by p0.x about 0.287 R + 0.713 G.
            let g = p0.y;
            var l = vec3(t_decode(c.r, g), t_decode(c.g, g), t_decode(c.b, g));
            let emax = max(c.r, max(c.g, c.b));
            let emin = min(c.r, min(c.g, c.b));
            if (p0.z > 0.5 && emax > 0.0) {
                let b = emax * 255.0;
                let keep = emin / emax;
                let f = rgb_to_hsl(c).x * 36.0;
                let wi = i32(floor(max(f, 0.0))) % 36;
                let w = mix(vib_at(308 + wi), vib_at(308 + (wi + 1) % 36), f - floor(f));
                var gk = vib_cell(0, 77, b, keep);
                if (w > 0.0) { gk = mix(gk, vib_cell(154, 231, b, keep), w); }
                let lmax = max(l.r, max(l.g, l.b));
                let omax = clamp(emax * gk.x, 0.0, 1.0);
                let omin = clamp(omax * gk.y, 0.0, omax);
                let lo_max = t_decode(omax, g);
                let lo_min = t_decode(omin, g);
                let share = min(keep, 0.95);
                let in_max = t_decode(emax, g);
                let in_min = t_decode(emax * share, g);
                var k = 1.0;
                if (in_max - in_min > 1e-9) { k = (lo_max - lo_min) / (in_max - in_min); }
                var gain = lo_max / max(in_max, 1e-9);
                if (keep > 0.95) {
                    // Nearer grey than the tables reach: blended to the identity at grey.
                    let u = clamp((keep - 0.95) / 0.05, 0.0, 1.0);
                    gain = mix(gain, 1.0, u);
                    k = mix(k, 1.0, u);
                }
                l = max(gain * lmax - k * (lmax - l), vec3(0.0));
            }
            let y = 0.287 * l.r + 0.713 * l.g;
            l = y + (l - y) * p0.x;
            return clamp(vec3(t_encode(l.r, g), t_encode(l.g, g), t_encode(l.b, g)), vec3(0.0), vec3(1.0));
        }
        case 10: {                                                             // Channel mixer (32-bit unclipped)
            let lo = select(0.0, -F32_MAX, hdr);
            let hi = select(1.0, F32_MAX, hdr);
            let r = clamp(dot(p0.xyz, c) + p0.w, lo, hi);
            if (p3.x > 0.5) { return vec3(r); }
            return vec3(r, clamp(dot(p1.xyz, c) + p1.w, lo, hi), clamp(dot(p2.xyz, c) + p2.w, lo, hi));
        }
        case 11: {                                                             // Photo filter
            // compose::adjust::photo_filter_matrix (rows p0..p2) in linear light, then SetLum.
            // 32-bit samples are linear already and stay unclipped.
            if (hdr) { return vec3(dot(p0.xyz, c), dot(p1.xyz, c), dot(p2.xyz, c)); }
            let g = p3.y;
            let lin = vec3(t_decode(c.r, g), t_decode(c.g, g), t_decode(c.b, g));
            var f = vec3(t_encode(dot(p0.xyz, lin), g), t_encode(dot(p1.xyz, lin), g), t_encode(dot(p2.xyz, lin), g));
            if (p3.x > 0.5 && p3.z > 0.5) { return preserve_luminosity_8bit(f, c); }
            if (p3.x > 0.5) { f = set_lum(f, lum(c), 1.0); }
            return clamp(f, vec3(0.0), vec3(1.0));
        }
        case 12: {                                                             // Black & White
            // compose::adjust::black_white_gray: grey + secondary + primary parts, weighted.
            var w = array<f32, 6>(p0.x, p0.y, p0.z, p0.w, p1.x, p1.y);
            let mx = max(c.r, max(c.g, c.b));
            let mn = min(c.r, min(c.g, c.b));
            let mid = c.r + c.g + c.b - mx - mn;
            var primary = 4;
            if (c.r >= c.g && c.r >= c.b) { primary = 0; } else if (c.g >= c.b) { primary = 2; }
            var secondary = 5;
            if (c.b <= c.r && c.b <= c.g) { secondary = 1; } else if (c.r <= c.g) { secondary = 3; }
            // 32-bit: superwhites stay, up to Reference's 16
            let g = clamp(mn + (mid - mn) * w[secondary] / 100.0 + (mx - mid) * w[primary] / 100.0, 0.0, select(1.0, 16.0, hdr));
            if (p1.z > 0.5) {
                if (hdr) { return set_lum(p2.rgb, g, F32_MAX); }                // 32-bit: nothing clips at 1
                return clamp(set_lum(p2.rgb, g + p2.w, 1.0), vec3(0.0), vec3(1.0)); // Color blend of the tint
            }
            return vec3(g);
        }
        case 13: {                                                             // Gradient map (driven by the W3C luminosity)
            var t = lum(c);
            if (p0.x > 0.5) { t = 1.0 - t; }
            var o = vec3(lut(0, t), lut(1, t), lut(2, t));
            if (p0.y > 0.5) { o = clamp(o + bayer4(adj_px) / 255.0, vec3(0.0), vec3(1.0)); }
            return o;
        }
        case 15: { return selective_color(c, p0.x > 0.5); }                       // Selective color
        case 16: {                                                             // Color lookup (3D LUT)
            var o = color_lookup(c, i32(p0.x), p0.y > 0.5);
            if (p0.z > 0.5) { o = clamp(o + bayer4(adj_px) / 255.0, vec3(0.0), vec3(1.0)); }
            return o;
        }
        default: { return c; }
    }
}

// ---- fills ----------------------------------------------------------------------------------

fn gradient_t(d: vec2<i32>) -> f32 {
    // p0 = (angle°, scale, reverse, style), p1 = frame (x0, y0, w, h)
    let w = max(op.p1.z, 1.0);
    let h = max(op.p1.w, 1.0);
    // p2.xy: centre offset as a fraction of the bounds (gradient overlays; 0 for fills).
    let cx = op.p1.x + w / 2.0 + op.p2.x * w;
    let cy = op.p1.y + h / 2.0 + op.p2.y * h;
    let a = radians(op.p0.x);
    let s = sin(a);
    let c = cos(a);
    let dx = f32(d.x) + 0.5 - cx;
    let dy = f32(d.y) + 0.5 - cy;
    let along = dx * c - dy * s;
    let across = dx * s + dy * c;
    let len = max(sqrt((c * w) * (c * w) + (s * h) * (s * h)), 1.0) * max(op.p0.y, 1e-3);
    // effects::gradient_t: Linear / Reflected span the bounds' chord along the angle.
    let chord = max(min(w / max(abs(c), 1e-6), h / max(abs(s), 1e-6)), 1.0) * max(op.p0.y, 1e-3);
    // Linear / Reflected sample the pixel's top-left corner (effects::gradient_t).
    let corner = 0.5 * (c - s);
    var t: f32;
    switch i32(op.p0.w) {
        case 1: { t = sqrt(dx * dx + dy * dy) / (len / 2.0); }                  // Radial
        case 2: { t = rem_euclid((a - atan2(-dy, dx)) / 6.28318530718, 1.0); }   // Angle
        case 3: { t = abs((along - corner) / (chord / 2.0)); }                  // Reflected
        case 4: { t = (abs(along) + abs(across)) / (len / 2.0); }               // Diamond
        default: { t = (along - corner) / chord + 0.5; }                        // Linear
    }
    t = clamp(t, 0.0, 1.0);
    if (op.p0.z > 0.5) { t = 1.0 - t; }
    return t;
}

// photosplice_color::dither_noise: the gradient dither's position hash, in [0, 1).
fn dither_noise(d: vec2<i32>) -> f32 {
    var h = (bitcast<u32>(d.x) * 0x9E3779B1u) ^ (bitcast<u32>(d.y) * 0x85EBCA77u);
    h = h ^ (h >> 15u);
    h = h * 0x2C1B3C6Du;
    h = h ^ (h >> 12u);
    return f32(h & 0xFFFFu) / 65535.0;
}

fn layer_texel(d: vec2<i32>) -> vec4<f32> {
    if ((op.flags & F_GRADIENT) != 0u) {
        let t = gradient_t(d);
        var c = ramp(t);
        // p2.w: dither (gradient fills), rounded to p2.z levels on integer documents.
        if (op.p2.w > 0.5) {
            var rgb = clamp(c.rgb + (dither_noise(d) - 0.5) / 255.0, vec3(0.0), vec3(1.0));
            if (op.p2.z > 0.0) { rgb = floor(rgb * op.p2.z + 0.5) / op.p2.z; }
            c = vec4(rgb, c.a);
        }
        return c;
    }
    if ((op.flags & F_TEX) != 0u) {
        let q = d - op.tex_origin;
        if (inside(q, op.tex_size)) {
            return textureLoad(layer_tex, q, 0);
        }
    }
    return op.color;
}

// ---- passes ---------------------------------------------------------------------------------

// A layer's own pixels (raster / fill), times its mask.
@fragment
fn fs_content(in: VOut) -> @location(0) vec4<f32> {
    let d = doc_px(local(in.pos));
    var c = layer_texel(d);
    c.a = c.a * mask_value(d);
    return c;
}

// Multiply alpha of A by the mask (isolated group content).
@fragment
fn fs_mask(in: VOut) -> @location(0) vec4<f32> {
    let p = local(in.pos);
    var c = textureLoad(tex_a, p, 0);
    c.a = c.a * mask_value(doc_px(p));
    return c;
}

// blend_into(backdrop = A, src = B, mode, opacity), including Dissolve.
// compose::quantize_opaque: an integer document stores each layer's result at its depth where
// it is opaque; the plan sets F_ROUND8 / F_ROUND16 on the pass that finishes a layer.
fn round_out(v: vec4<f32>) -> vec4<f32> {
    var q = 0.0;
    if ((op.flags & F_ROUND8) != 0u) { q = 255.0; } else if ((op.flags & F_ROUND16) != 0u) { q = 32768.0; }
    if (q <= 0.0 || v.a < 1.0) { return v; }
    return vec4(floor(v.rgb * q + 0.5) / q, v.a);
}

@fragment
fn fs_blend(in: VOut) -> @location(0) vec4<f32> { return round_out(fs_blend_body(in)); }

fn fs_blend_body(in: VOut) -> vec4<f32> {
    let p = local(in.pos);
    let b = textureLoad(tex_a, p, 0);
    var s = textureLoad(tex_b, p, 0);
    if (s.a <= 0.0) { return b; }
    if (op.mode == M_DISSOLVE) {
        s.a = select(0.0, 1.0, dissolve_noise(doc_px(p)) < s.a * op.opacity * op.fill);
        return composite(M_NORMAL, b, s, 1.0);
    }
    return composite_fill(op.mode, b, s, op.opacity, op.fill, (op.flags & F_TEXT_GAMMA) != 0u);
}

// composite_atop(base = A, src = B): blend as if the base were opaque, keep its alpha.
@fragment
fn fs_atop(in: VOut) -> @location(0) vec4<f32> { return round_out(fs_atop_body(in)); }

fn fs_atop_body(in: VOut) -> vec4<f32> {
    let p = local(in.pos);
    let base = textureLoad(tex_a, p, 0);
    if (base.a <= 0.0) { return base; }
    let s = textureLoad(tex_b, p, 0);
    // A clipped Dissolve layer picks the source or the base (compose::composite_atop_any).
    if (op.mode == M_DISSOLVE) {
        return select(base, vec4(s.rgb, base.a), dissolve_noise(doc_px(p)) < s.a * op.opacity);
    }
    // Below 100% Fill the special eight take Fill inside the blend (compose::composite_atop_any,
    // psblend::composite_fill); other modes get Fill 1 with it in the opacity. Zero Fill is the
    // base, exactly.
    if (op.fill <= 0.0 && fill_is_special(op.mode)) { return base; }
    let r = composite_fill(op.mode, vec4(base.rgb, 1.0), s, op.opacity, op.fill, (op.flags & F_TEXT_GAMMA) != 0u);
    return vec4(r.rgb, base.a);
}

// Adjustment applied to A (transparent pixels untouched).
@fragment
fn fs_adjust(in: VOut) -> @location(0) vec4<f32> {
    let p = local(in.pos);
    let c = textureLoad(tex_a, p, 0);
    if (c.a <= 0.0) { return c; }
    adj_px = doc_px(p);
    return vec4(adjust(c.rgb), c.a);
}

// Mix an adjusted result B back over the original A with blend mode, opacity and mask.
@fragment
fn fs_adjmix(in: VOut) -> @location(0) vec4<f32> { return round_out(fs_adjmix_body(in)); }

fn fs_adjmix_body(in: VOut) -> vec4<f32> {
    let p = local(in.pos);
    let b = textureLoad(tex_a, p, 0);
    let k = op.opacity * mask_value(doc_px(p));
    if (k <= 0.0) { return b; }
    let a = textureLoad(tex_b, p, 0);
    // Dissolve keeps the adjusted colour or the backdrop (compose's adjustment branch).
    if (op.mode == M_DISSOLVE) {
        return select(b, vec4(a.rgb, b.a), dissolve_noise(doc_px(p)) < k);
    }
    // Fill below 100% in one of the special eight (compose::adjustment_fill,
    // psblend::blend_rgb_fill): the result pulled toward the mode's neutral colour; Hard Mix
    // (cb - f(1 - cs)) / (1 - f).
    let f = clamp(op.fill, 0.0, 1.0);
    let special = f < 1.0 && fill_is_special(op.mode);
    var cs = a.rgb;
    if (special) {
        var neutral = 0.0;
        if (op.mode == 5 || op.mode == 6) { neutral = 1.0; }
        if (op.mode == 16 || op.mode == 17) { neutral = 0.5; }
        cs = vec3(neutral) + (a.rgb - vec3(neutral)) * f;
    }
    var bl = blend_rgb(op.mode, b.rgb, cs);
    if (special && op.mode == 19) { bl = clamp((b.rgb - f * (vec3(1.0) - a.rgb)) / (1.0 - f), vec3(0.0), vec3(1.0)); }
    return vec4(b.rgb + (bl - b.rgb) * k, b.a);
}

// Pass-through group coverage mixes premultiplied colour, then returns straight alpha.
@fragment
fn fs_lerp(in: VOut) -> @location(0) vec4<f32> { return round_out(fs_lerp_body(in)); }

fn fs_lerp_body(in: VOut) -> vec4<f32> {
    let p = local(in.pos);
    let a = textureLoad(tex_a, p, 0);
    let b = textureLoad(tex_b, p, 0);
    if ((op.flags & F_QUANT) != 0u) {
        // p0.y: only the colour of opaque pixels (compose::quantize_opaque).
        if (op.p0.y > 0.5) {
            if (a.a < 1.0) { return a; }
            return vec4(floor(a.rgb * op.p0.x + 0.5) / op.p0.x, a.a);
        }
        return floor(a * op.p0.x + 0.5) / op.p0.x;
    }
    if ((op.flags & F_MAP_MIX) != 0u) {
        // An inside stroke part (effects::composite_with_effects): B, the stroke blended over the
        // result beneath the layer, takes its band (the effect map; p2.w beyond it) of the layer
        // A at the stroke's opacity, inside the layer's shape (C's alpha).
        if (textureLoad(tex_c, p, 0).a <= INSIDE_EPS) { return a; }
        let k = map_value(doc_px(p), op.p2.w);
        if (k <= 0.0) { return a; }
        return mix_premul(a, vec4(b.rgb, b.a * op.opacity), k);
    }
    if ((op.flags & F_SHARE_MIX) != 0u) {
        // A pass-through group's child below 100% Fill: its blend (A) towards it laid Normal (B)
        // by the share of the group's isolated alpha with it (C).
        let c = clamp(textureLoad(tex_c, p, 0).a, 0.0, 1.0);
        return mix_premul(a, b, (1.0 - c) / (2.0 - c));
    }
    if ((op.flags & F_COVER_MIX) != 0u) {
        let k = min(textureLoad(tex_c, p, 0).a, 1.0);
        if (k <= INSIDE_EPS) { return a; }
        let alpha = a.a + (b.a - a.a) * k;
        if (alpha <= 0.0) { return vec4(0.0); }
        return vec4((a.rgb * a.a + (b.rgb * b.a - a.rgb * a.a) * k) / alpha, alpha);
    }
    if ((op.flags & F_CHANNELS) != 0u) {
        return a + (b - a) * op.p0;
    }
    if ((op.flags & F_ADD_DIFF) != 0u) {
        // compose: pass-through group + (with clipped − without), premultiplied.
        let c = textureLoad(tex_c, p, 0);
        var pm = vec4(a.rgb * a.a, a.a) + vec4(b.rgb * b.a, b.a) - vec4(c.rgb * c.a, c.a);
        let al = clamp(pm.a, 0.0, 1.0);
        if (al <= 0.0) { return vec4(0.0); }
        return vec4(clamp(pm.rgb / al, vec3(0.0), vec3(1.0)), al);
    }
    if ((op.flags & F_BLEND_IF) != 0u) {
        // compose::apply_blend_if: "This Layer" is C (the layer's own content with its masks, or an
        // adjustment's result before Opacity), B when p4.y is set; "Underlying Layer" is A.
        var this_px = b;
        if (op.p4.y < 0.5) {
            this_px = textureLoad(tex_c, p, 0);
        }
        let k = blend_if_weight(this_px, a);
        if (k >= 1.0) {
            return b;
        }
        let alpha = a.a + (b.a - a.a) * k;
        if (alpha <= 0.0) { return vec4(0.0); }
        if (op.p4.x > 1.5) {
            // A Lab document mixes in CIELAB, unclipped (compose::apply_blend_if).
            let m = srgb_to_lab(a.rgb) * (a.a * (1.0 - k) / alpha) + srgb_to_lab(b.rgb) * (b.a * k / alpha);
            return vec4(lab_to_srgb(m), alpha);
        }
        return vec4(clamp((a.rgb * a.a + (b.rgb * b.a - a.rgb * a.a) * k) / alpha, vec3(0.0), vec3(1.0)), alpha);
    }
    let k = op.opacity * mask_value(doc_px(p));
    let wa = a.a * (1.0 - k);
    let wb = b.a * k;
    let alpha = wa + wb;
    if (alpha <= 0.0) { return vec4(0.0); }
    return vec4((a.rgb * wa + b.rgb * wb) / alpha, alpha);
}

// ---- Blend If (photosplice_doc::BlendRange, compose::blend_if_weight) ---------------------------

// 0 at or below `lo`, 1 at or above `hi`; a hard step at `lo` when unsplit.
fn bi_ramp(lo: f32, hi: f32, x: f32) -> f32 {
    if (hi <= lo) {
        return select(0.0, 1.0, x >= lo);
    }
    return clamp((x - lo) / (hi - lo), 0.0, 1.0);
}

// How much of value `v` (0..255) shows through range `e` (0 = Gray, then the channels) on side
// `s` (0 = this layer, 1 = underlying). The ranges are packed by `plan::blend_if_params`.
fn bi_weight(e: u32, s: u32, v: f32) -> f32 {
    var f = array<vec4<f32>, 4>(op.p0, op.p1, op.p2, op.p3);
    let i = (e * 2u + s) * 2u;
    let black = f[i / 4u][i % 4u];
    let white = f[(i + 1u) / 4u][(i + 1u) % 4u];
    let b_a = floor(black / 256.0);
    let b_b = black - b_a * 256.0;
    let w_a = floor(white / 256.0);
    let w_b = white - w_a * 256.0;
    // BlendRange::weight_at: each pair read in order, each ramp widened by the document's step
    // (`p4.z`), meeting by their minimum, or their maximum when the black point lies wholly above
    // the white point.
    let b_lo = min(b_a, b_b);
    let b_hi = max(b_a, b_b);
    let w_lo = min(w_a, w_b);
    let w_hi = max(w_a, w_b);
    let step = op.p4.z;
    let lo = bi_ramp(min(max(b_lo - step, 0.0), b_lo), b_hi, v);
    let hi = bi_ramp(255.0 - max(min(w_hi + step, 255.0), w_hi), 255.0 - w_lo, 255.0 - v);
    return select(min(lo, hi), max(lo, hi), b_lo > w_hi);
}

// The product of every range over the layer's own colour and the colour beneath it (a side
// without content, alpha 0, doesn't count). `p4.x`: 0 RGB, 1 one channel, 2 Lab.
fn blend_if_weight(this_px: vec4<f32>, under: vec4<f32>) -> f32 {
    var k = 1.0;
    for (var s = 0u; s < 2u; s = s + 1u) {
        let px = select(this_px, under, s == 1u);
        if (px.a <= 0.0) {
            continue;
        }
        // compose::blend_if_level: a value on a level's 16-bit step (Reference's 0..32768,
        // round(c × 32768 / 255)) is that level, as Reference compares Blend If; every 8-bit
        // level is on its own step, a few millionths of GPU drift included.
        let x = clamp(px.rgb, vec3(0.0), vec3(1.0));
        let raw = x * 255.0;
        let level = round(raw);
        var v = select(raw, level, round(x * 32768.0) == round(level * 32768.0 / 255.0));
        if (op.p4.x > 1.5) {
            // compose::blend_if_weight on Lab: the stored L, a, b, whole levels in 8 bits.
            let lab = srgb_to_lab(px.rgb);
            let n = clamp(vec3(lab.x / 100.0 * 255.0, lab.y + 128.0, lab.z + 128.0), vec3(0.0), vec3(255.0));
            v = select(n, round(n), op.p4.z == 1.0);
        }
        if (op.p4.x > 0.5 && op.p4.x < 1.5) {
            k = k * bi_weight(0u, s, v.r) * bi_weight(1u, s, v.r);
        } else {
            // compose::blend_if_gray: 9830 R + 19334 G + 3604 B on the 16-bit scale, rounded to a
            // whole level on whole levels.
            let wsum = 9830.0 * v.r + 19334.0 * v.g + 3604.0 * v.b;
            let ui = vec3<u32>(round(v));
            let whole = f32((9830u * ui.r + 19334u * ui.g + 3604u * ui.b + 16384u) >> 15u);
            let gray = select(wsum / 32768.0, whole, all(v == round(v)));
            k = k * bi_weight(0u, s, gray) * bi_weight(1u, s, v.r) * bi_weight(2u, s, v.g) * bi_weight(3u, s, v.b);
        }
        if (k <= 0.0) {
            return 0.0;
        }
    }
    return k;
}

// ---- layer effects (compose::effects::composite_with_effects) -------------------------------

const INSIDE_EPS: f32 = 0.5 / 255.0;

// Effect map value at document pixel `d` (`outside` beyond the map's region, like
// `FxMaps::crop`).
fn map_value(d: vec2<i32>, outside: f32) -> f32 {
    let q = d - op.map_origin;
    if (inside(q, op.map_size)) {
        return textureLoad(map_tex, q, 0).r;
    }
    return outside;
}

fn wrap(i: i32, n: i32) -> i32 {
    return ((i % n) + n) % n;
}

// One bilinear, wrapping, premultiplied tap at tile coordinates (u, v), tile pixel i at i
// (compose::pattern::Tile::sample_premul).
fn pattern_tap(u: f32, v: f32) -> vec4<f32> {
    let x0 = floor(u);
    let y0 = floor(v);
    let fx = u - x0;
    let fy = v - y0;
    let tw = i32(op.p4.y);
    let th = i32(op.p4.z);
    let ix = i32(x0);
    let iy = i32(y0);
    var acc = vec4(0.0);
    let wy = array<f32, 2>(1.0 - fy, fy);
    let wx = array<f32, 2>(1.0 - fx, fx);
    for (var j = 0; j < 2; j++) {
        if (wy[j] == 0.0) { continue; }
        for (var i = 0; i < 2; i++) {
            if (wx[i] == 0.0) { continue; }
            acc += textureLoad(pat_tex, vec2(wrap(ix + i, tw), wrap(iy + j, th)), 0) * (wx[i] * wy[j]);
        }
    }
    return acc;
}

// compose::pattern::Tile::sample_area through Placement::map. p3 = (origin, cos, sin),
// p4 = (1 / scale, tile w, tile h); `pat_tex` holds premultiplied RGBA. The pixel's corner maps
// into the tile (compose::pattern::render); below 100 % a pixel averages n x n taps from its
// corner, 1 / n apart (n = floor(1 / scale), at most 8: compose::pattern::pixel_taps), like the CPU.
fn pattern_sample(d: vec2<i32>) -> vec4<f32> {
    var n = 1;
    if (op.p4.x > 1.0) { n = i32(clamp(floor(op.p4.x + 1e-4), 1.0, 8.0)); }
    let c = op.p3.z;
    let s = op.p3.w;
    var acc = vec4(0.0);
    for (var j = 0; j < n; j++) {
        for (var i = 0; i < n; i++) {
            var ox = 0.0;
            var oy = 0.0;
            if (n > 1) {
                ox = f32(i) / f32(n);
                oy = f32(j) / f32(n);
            }
            let dx = f32(d.x) + ox - op.p3.x;
            let dy = f32(d.y) + oy - op.p3.y;
            acc += pattern_tap((dx * c - dy * s) * op.p4.x, (dx * s + dy * c) * op.p4.x);
        }
    }
    acc = acc / f32(n * n);
    if (acc.a <= 0.0) { return vec4(0.0); }
    return vec4(acc.rgb / acc.a, min(acc.a, 1.0));
}

// Effect paint colour at `d`: p2.z = 0 solid (`color`), 1 gradient (stops in `lut_tex`),
// 2 pattern (4, a glow's gradient, is resolved in `fs_fxpaint`).
fn fx_color(d: vec2<i32>) -> vec4<f32> {
    let kind = i32(op.p2.z);
    if (kind == 1) {
        let t = gradient_t(d);
        return ramp(t);
    }
    if (kind == 2) {
        return pattern_sample(d);
    }
    return op.color;
}

// Effect chain steps (`kind`): 0 A at `opacity` × alpha; 1 an opaque copy of A (a clipping base
// for clipped layers' effects); 2 A's colour with alpha `opacity` inside B's shape (the layer
// before its interior effects); 3 A with its alpha × B's alpha (the shape's own alpha); 4 the
// vector stroke C over A, relative to the shape B, at `opacity`; 5 A's colour with alpha
// `opacity` × A's alpha relative to B's (the layer within a filled shape's outline); 6 the
// outside-stroke coverage seed (0, A's alpha); 7 A with alpha joined with the effect shape (map).
@fragment
fn fs_fxinit(in: VOut) -> @location(0) vec4<f32> {
    let p = local(in.pos);
    let c = textureLoad(tex_a, p, 0);
    switch op.kind {
        case 1: { return vec4(c.rgb, 1.0); }
        case 2: { return vec4(c.rgb, select(0.0, op.opacity, c.a > INSIDE_EPS)); }
        case 3: { return vec4(c.rgb, c.a * min(textureLoad(tex_b, p, 0).a, 1.0)); }
        case 4: {
            let a = textureLoad(tex_b, p, 0).a;
            let s = textureLoad(tex_c, p, 0);
            if (s.a <= 0.0 || a <= INSIDE_EPS) { return c; }
            return composite(op.mode, c, vec4(s.rgb, op.opacity * min(s.a / a, 1.0)), 1.0);
        }
        case 5: {
            let a = textureLoad(tex_b, p, 0).a;
            if (a <= INSIDE_EPS) { return vec4(c.rgb, 0.0); }
            return vec4(c.rgb, op.opacity * min(c.a / a, 1.0));
        }
        case 6: { return vec4(0.0, c.a, 0.0, 0.0); }
        case 7: { return vec4(c.rgb, max(c.a, map_value(doc_px(p), 0.0))); }
        case 8: {
            // effects.rs, the deferred exterior effects' share (r: knocked-out drop shadows,
            // g: outer glows): 1 − the shape, and beneath an outside stroke what it leaves. A is
            // the effect shape, B the strokes' bands joined (alpha, `p4.x` set), C their
            // coverage so far (`.r`, `p4.y` set).
            let a = c.a;
            var band = 0.0;
            if (op.p4.x > 0.5) { band = clamp(textureLoad(tex_b, p, 0).a, 0.0, 1.0); }
            if (a > INSIDE_EPS) {
                let k = (1.0 - min(a, 1.0)) * (1.0 - band);
                return vec4(k, k, 0.0, 1.0);
            }
            var cover = 0.0;
            if (op.p4.y > 0.5) { cover = min(textureLoad(tex_c, p, 0).r, 1.0); }
            return vec4(1.0 - band, 1.0 - cover, 0.0, 1.0);
        }
        default: { return vec4(c.rgb, c.a * op.opacity); }
    }
}

// effects::outline_share: an outside stroke's share of an edge pixel the outline covers `cov` of,
// beneath a layer of alpha `l` (disjoint areas).
fn outline_share(cov: f32, l: f32) -> f32 {
    let outside = max(1.0 - clamp(cov, 0.0, 1.0), 0.0);
    if (outside <= 1e-6) { return 0.0; }
    let rest = 1.0 - clamp(l, 0.0, 1.0);
    if (rest <= 1e-6) { return 1.0; }
    return min(outside / rest, 1.0);
}

// effects::paint: composite `colour × coverage × opacity` into A. B is the layer (its alpha `a`
// is the effect shape). Coverage `kind`: 0 the effect map, 1 full; then F_KNOCKOUT m × (1 − a k)
// (k = `p4.w`),
// F_GATE inside ? m : 0, F_REL inside ? min(m / a, 1) : 0, F_STROKE_OUT inside ? (vector ? 0 : 1)
// : m.
@fragment
fn fs_fxpaint(in: VOut) -> @location(0) vec4<f32> {
    let p = local(in.pos);
    let d = doc_px(p);
    let dst = textureLoad(tex_a, p, 0);
    let a = textureLoad(tex_b, p, 0).a;
    let inside_shape = a > INSIDE_EPS;
    var m = 1.0;
    if (op.kind == 0) { m = map_value(d, op.p2.w); }
    // A gradient glow keeps its place along the gradient where the layer knocks it out.
    let raw = m;
    if ((op.flags & F_KNOCKOUT) != 0u) { m = m * (1.0 - a * op.p4.w); }
    if ((op.flags & F_GATE) != 0u && !inside_shape) { m = 0.0; }
    if ((op.flags & F_REL) != 0u) {
        if (inside_shape) { m = min(m / a, 1.0); } else { m = 0.0; }
    }
    if ((op.flags & F_STROKE_OUT) != 0u && inside_shape) {
        m = select(1.0, 0.0, (op.flags & F_VECTOR) != 0u);
    }
    // The strength `k` acts as Fill does (composite_fill: the special eight pull the colour toward
    // neutral and blend it at full coverage); one call keeps a single blend_rgb copy inlined.
    if (i32(op.p2.z) == 4) {
        // effects::paint_glow: the gradient at 1 - strength, its alpha strength × gain (p0.x) up
        // to the gradient's own (effects::glow_gradient_strength).
        // compose::effects::paint_glow: the gain on the map before the knock-out (relative to the
        // layer's alpha for inner glows), then what the knock-out leaves.
        let base = select(raw, m, (op.flags & F_REL) != 0u);
        var keep = 1.0;
        if ((op.flags & F_KNOCKOUT) != 0u) { keep = 1.0 - a * op.p4.w; }
        let t = 1.0 - clamp(base, 0.0, 1.0);
        let c = ramp(t);
        if (c.a <= 0.0) { return dst; }
        let k = min(base * op.p0.x / c.a, 1.0) * keep * op.opacity;
        if (k <= 0.0) { return dst; }
        return fx_composite(d, dst, c, k);
    }
    let k = m * op.opacity;
    if (k <= 0.0) { return dst; }
    return fx_composite(d, dst, fx_color(d), k);
}

// effects::paint: blend an effect's colour `s` into `dst` at strength `k` (composite_fill) at
// document pixel `d`. Dissolve takes the effect fully or not at all (effects::dissolves_in).
fn fx_composite(d: vec2<i32>, dst: vec4<f32>, s: vec4<f32>, k: f32) -> vec4<f32> {
    if (op.mode == M_DISSOLVE) {
        if (dissolve_noise(d) < s.a * k) { return composite(M_NORMAL, dst, vec4(s.rgb, 1.0), 1.0); }
        return dst;
    }
    return composite_fill(op.mode, dst, s, 1.0, k, false);
}

// Outside strokes (A = the exterior result before them, B = the layer, C = coverage so far in
// `.r` and, along a filled shape's outline (F_OUTLINE), the layer's alpha in `.g`, D
// (`layer_tex`) = accumulated premultiplied colour). Each stroke takes its band × opacity not yet
// covered above it; `kind` 0 accumulates that share of the stroke blended over A at full
// coverage, `kind` 1 the coverage.
@fragment
fn fs_fxstroke(in: VOut) -> @location(0) vec4<f32> {
    let p = local(in.pos);
    let d = doc_px(p);
    let a = textureLoad(tex_b, p, 0).a;
    let outline = (op.flags & F_OUTLINE) != 0u;
    let first = (op.flags & F_FIRST) != 0u;
    // C: r = coverage taken so far, g = the layer's alpha, b = what the strokes above take as
    // they stack among themselves (their whole band).
    var cover = 0.0;
    var lay_a = 0.0;
    var stacked = 0.0;
    let vector = (op.flags & F_VECTOR) != 0u;
    if (!first || outline || !vector) {
        let cv = textureLoad(tex_c, p, 0);
        cover = cv.r;
        lay_a = cv.g;
        stacked = cv.b;
    }
    var k = map_value(d, 0.0);
    var whole = k;
    if (a > INSIDE_EPS) {
        // The stroke shows beneath the layer only through the part the shape leaves
        // (`effects.rs`, outline_share): none beneath a fully covered pixel; never inside an
        // unoutlined vector shape.
        if (vector && !outline) {
            k = 0.0;
            whole = 0.0;
        } else {
            k = k * outline_share(a, lay_a);
        }
    }
    var cov = k * op.opacity;
    var wcov = whole * op.opacity;
    if (op.mode == M_DISSOLVE) {
        // effects.rs: a Dissolve stroke covers each pixel fully or not at all.
        cov = select(0.0, 1.0, cov > 0.0 && dissolve_noise(d) < cov);
        wcov = cov;
    }
    // The strokes stack among themselves first, then show where the shape leaves room
    // (`effects.rs`: a lower stroke takes nothing under the top one's band at an edge pixel).
    let free = 1.0 - stacked;
    let share = cov * free;
    if (op.kind == 1) { return vec4(cover + share, lay_a, stacked + wcov * free, 0.0); }
    var acc = vec4(0.0);
    if (!first) { acc = textureLoad(layer_tex, p, 0); }
    if (share > 0.0) {
        let base = textureLoad(tex_a, p, 0);
        var bl = base;
        if (i32(op.p2.z) != 3) {
            let c = fx_color(d);
            // The share already carries a Dissolve stroke's choice: its colour composites as Normal.
            var mode = op.mode;
            if (mode == M_DISSOLVE) { mode = M_NORMAL; }
            bl = composite(mode, base, vec4(c.rgb, c.a), 1.0);
        }
        acc += share * vec4(bl.rgb * bl.a, bl.a);
    }
    return acc;
}

// Resolve outside strokes: A = exterior result, B = accumulated colour, C = coverage.
@fragment
fn fs_fxstrokeend(in: VOut) -> @location(0) vec4<f32> { return round_out(fs_fxstrokeend_body(in)); }

fn fs_fxstrokeend_body(in: VOut) -> vec4<f32> {
    let p = local(in.pos);
    let w = textureLoad(tex_a, p, 0);
    let cover = textureLoad(tex_c, p, 0).r;
    if (cover <= 0.0) { return w; }
    let acc = textureLoad(tex_b, p, 0);
    let k = 1.0 - min(cover, 1.0);
    let alpha = w.a * k + acc.a;
    if (alpha <= 0.0) { return w; }
    return vec4((w.rgb * w.a * k + acc.rgb) / alpha, min(alpha, 1.0));
}

// effects.rs, deferred exterior effects: A (the result over the backdrop without them) plus
// their change B − C (premultiplied, in the text blending space when `p4.w` ≠ 1) by the share in
// D (`layer_tex`, channel `p4.x`: 0 shadows, 1 glows).
@fragment
fn fs_fxaddback(in: VOut) -> @location(0) vec4<f32> {
    let p = local(in.pos);
    let w = textureLoad(tex_a, p, 0);
    let kk = textureLoad(layer_tex, p, 0);
    let keep = select(kk.r, kk.g, op.p4.x > 0.5);
    if (keep <= 0.0) { return w; }
    let after = textureLoad(tex_b, p, 0);
    let before = textureLoad(tex_c, p, 0);
    let g = op.p4.w;
    let gamma = g != 1.0;
    var ea = after.rgb;
    var eb = before.rgb;
    var ew = w.rgb;
    if (gamma) {
        ea = text_enc(ea, g);
        eb = text_enc(eb, g);
        ew = text_enc(ew, g);
    }
    let d = vec4(ea * after.a - eb * before.a, after.a - before.a);
    if (all(d == vec4(0.0))) { return w; }
    let alpha = clamp(w.a + d.a * keep, 0.0, 1.0);
    if (alpha <= 0.0) { return vec4(0.0); }
    var rgb = clamp((ew * w.a + d.rgb * keep) / alpha, vec3(0.0), vec3(1.0));
    if (gamma) { rgb = text_dec(rgb, g); }
    return vec4(rgb, alpha);
}

fn mix_premul(a: vec4<f32>, b: vec4<f32>, k: f32) -> vec4<f32> {
    let alpha = a.a + (b.a - a.a) * k;
    if (alpha <= 0.0) { return vec4(0.0); }
    return vec4((a.rgb * a.a + (b.rgb * b.a - a.rgb * a.a) * k) / alpha, alpha);
}

// The layer with its interior effects (B) over the exterior result (A) in the layer's mode, then
// layer opacity against the backdrop C. F_ATOP: C is a clipping base: effects were painted over
// it as if opaque and the base keeps its alpha.
@fragment
fn fs_fxmerge(in: VOut) -> @location(0) vec4<f32> { return round_out(fs_fxmerge_body(in)); }

fn fs_fxmerge_body(in: VOut) -> vec4<f32> {
    let p = local(in.pos);
    var w = textureLoad(tex_a, p, 0);
    let l = textureLoad(tex_b, p, 0);
    let c = textureLoad(tex_c, p, 0);
    if (l.a > 0.0 && (op.flags & F_NO_LAYER) == 0u) { w = composite_g(op.mode, w, l, 1.0, (op.flags & F_TEXT_GAMMA) != 0u); }
    let atop = (op.flags & F_ATOP) != 0u;
    var before = c;
    if (atop) { before = vec4(c.rgb, 1.0); }
    // Dissolve chooses the finished layer or the backdrop (effects.rs: mixing by opacity grays it).
    var o: vec4<f32>;
    if (op.mode == M_DISSOLVE) {
        o = select(before, w, dissolve_noise(doc_px(p)) < op.opacity);
    } else {
        o = mix_premul(before, w, op.opacity);
    }
    if (atop) {
        if (c.a > 0.0) { return vec4(o.rgb, c.a); }
        return c;
    }
    return o;
}

// ---- effect maps (compose::effects::build_maps) ----------------------------------------------
//
// Targets cover the effect region (`chunk` = region origin and size); reads outside it return 0,
// like `Map::get`. Each kernel mirrors one step of the CPU map builders. The shape and its
// distance fields come from the CPU (`compose::layer_shape`, `compose::effects::distance_field`).

fn ra(p: vec2<i32>) -> f32 {
    if (inside(p, chunk.size)) { return textureLoad(tex_a, p, 0).r; }
    return 0.0;
}
fn mout(v: f32) -> vec4<f32> { return vec4(v, 0.0, 0.0, 1.0); }

// One tap of fs_mshift's source: `outside` past the region, else A (1 - A when inverted).
fn mshift_tap(s: vec2<i32>) -> f32 {
    if (!inside(s, chunk.size)) { return op.p0.z; }
    let v = textureLoad(tex_a, s, 0).r;
    return select(v, 1.0 - v, op.p0.w > 0.5);
}

// Map::shifted: p0 = (dx, dy, outside, invert (1 - a before shifting)). A fractional shift (an
// anti-aliased contour's ⅓ px, effects::CONTOUR_AA_SHIFT) blends the four taps as the CPU does.
@fragment
fn fs_mshift(in: VOut) -> @location(0) vec4<f32> {
    let f = floor(op.p0.xy);
    let w = op.p0.xy - f;
    let s = local(in.pos) - vec2<i32>(f);
    let v00 = mshift_tap(s);
    if (w.x == 0.0 && w.y == 0.0) { return mout(v00); }
    let top = v00 * (1.0 - w.x) + mshift_tap(s - vec2(1, 0)) * w.x;
    let bot = mshift_tap(s - vec2(0, 1)) * (1.0 - w.x) + mshift_tap(s - vec2(1, 1)) * w.x;
    return mout(top * (1.0 - w.y) + bot * w.y);
}

// effects::dilate: inside (distance < 0) min(A + r, 1), else max(A, clamp(r + 0.5 - dist_outside));
// B = distances, p0.x = r.
@fragment
fn fs_mdilate(in: VOut) -> @location(0) vec4<f32> {
    let p = local(in.pos);
    let a = textureLoad(tex_a, p, 0).r;
    let d = textureLoad(tex_b, p, 0).r;
    if (d < 0.0) { return mout(min(a + op.p0.x, 1.0)); }
    return mout(max(a, clamp(op.p0.x + 0.5 - d, 0.0, 1.0)));
}

// effects::blur, one separable pass: p0 = (vertical, radius); weights in LUT row 0; zero outside
// the region.
@fragment
fn fs_mblur(in: VOut) -> @location(0) vec4<f32> {
    let p = local(in.pos);
    let r = i32(op.p0.y);
    var step = vec2(1, 0);
    var n = chunk.size.x;
    var c = p.x;
    if (op.p0.x > 0.5) {
        step = vec2(0, 1);
        n = chunk.size.y;
        c = p.y;
    }
    var acc = 0.0;
    for (var k = 0; k <= 2 * r; k++) {
        let i = c + k - r;
        if (i >= 0 && i < n) {
            acc += textureLoad(tex_a, p + step * (k - r), 0).r * textureLoad(lut_tex, vec2(k, 0), 0).r;
        }
    }
    return mout(acc);
}

// Precise glow from a distance map (`effects::glow_map`): p0 = (solid, soft, -, distance offset).
@fragment
fn fs_mglow(in: VOut) -> @location(0) vec4<f32> {
    let d = textureLoad(tex_a, local(in.pos), 0).r + op.p0.w;
    var m = clamp(1.0 - (d - op.p0.x) / op.p0.y, 0.0, 1.0);
    if (d <= op.p0.x) { m = 1.0; }
    return mout(m);
}

// Last step of a coverage map: p0 = (|A - B| (satin), 1 - v (1: before the contour, 2: after it,
// as a centre-source inner glow), contour (LUT row 0), × shape (`layer_tex`)).
@fragment
fn fs_mfinish(in: VOut) -> @location(0) vec4<f32> {
    let p = local(in.pos);
    var v = textureLoad(tex_a, p, 0).r;
    if (op.p0.x > 0.5) { v = abs(v - textureLoad(tex_b, p, 0).r); }
    if (op.p0.y > 0.5 && op.p0.y < 1.5) { v = 1.0 - v; }
    if (op.p0.z > 0.5) { v = lut(0, v); }
    if (op.p0.y > 1.5) { v = 1.0 - v; }
    if (op.p0.w > 0.5) { v = v * textureLoad(layer_tex, p, 0).r; }
    return mout(v);
}

// Chiselled bevel height from A = dist_inside, B = dist_outside (`effects::bevel_chisel_h`)
// over shape S (`layer_tex`): p0 = (paint (0 outer, 1 both / emboss, 2 inner), inside ramp,
// outside ramp, Chisel Soft); the distances per pixel as `effects::chisel_distances_at`.
@fragment
fn fs_mbevelh(in: VOut) -> @location(0) vec4<f32> {
    let p = local(in.pos);
    var din = textureLoad(tex_a, p, 0).r;
    var dout = textureLoad(tex_b, p, 0).r;
    let a = textureLoad(layer_tex, p, 0).r;
    if (op.p0.w > 0.5) {
        if (a < 0.5) { din = -dout; }
    } else if (a > INSIDE_EPS && a < 1.0 - INSIDE_EPS) {
        din = a - 0.5;
        dout = 0.5 - a;
    } else if (a <= INSIDE_EPS) {
        // Uncovered pixels lie their outside distance beyond the edge.
        din = -dout;
    }
    let rin = max(op.p0.y, 1e-3);
    let rout = max(op.p0.z, 1e-3);
    var h: f32;
    switch i32(op.p0.x) {
        // An outer bevel's ramp runs on inside the shape by the inside distance.
        case 0: { h = select(max(1.0 - dout / rout, 0.0), 1.0 + din / rout, din > 0.0); }
        case 1: {
            if (din > 0.0) {
                h = (rout + min(din, rin)) / (rin + rout);
            } else {
                h = (rout - min(dout, rout)) / (rin + rout);
            }
        }
        default: { h = min(din / rin, 1.0); }
    }
    return mout(h);
}

// Bevel shading of the blurred height map A over shape S (`layer_tex`): p0 = light vector,
// sin(altitude); p1 = (depth, region, shadow (else highlight), contour (LUT row 0)). Regions
// (`bevel_maps`' shade_into): 0 inside × alpha, 1 under the edge and outside, 4 inside at full
// strength (emboss styles). Softened bevels (Soften blurs the shading before the region) take
// two steps, by p3.y: 1 the gloss's output as highlight less shadow (`2 c − 1`), 2 the region
// over B, that blurred.
@fragment
fn fs_mbevelshade(in: VOut) -> @location(0) vec4<f32> {
    let p = local(in.pos);
    let s = textureLoad(layer_tex, p, 0).r;
    let mode = i32(op.p3.y + 0.5);
    if (mode == 1) { return mout(2.0 * bevel_gloss(p, op.p1.x) - 1.0); }
    // effects::bevel_maps' on_bevel: the height above p3.z (effects::bevel_region_eps), or (p3.x:
    // emboss styles and outer bevels, effects::outer_reaches_past) an 8-neighbour's.
    var hmax = ra(p);
    if (op.p3.x > 0.5) {
        for (var dy = -1; dy <= 1; dy++) {
            for (var dx = -1; dx <= 1; dx++) {
                hmax = max(hmax, ra(p + vec2(dx, dy)));
            }
        }
    }
    var region = s;
    if (op.p1.y > 3.5) {
        region = select(0.0, 1.0, s > INSIDE_EPS);
    } else if (op.p1.y > 0.5) {
        region = select(0.0, 1.0, s < 1.0 - INSIDE_EPS && hmax > op.p3.z);
    }
    if (mode == 2) {
        let d = textureLoad(tex_b, p, 0).r;
        return mout(select(max(d, 0.0), max(-d, 0.0), op.p1.z > 0.5) * region);
    }
    return mout(bevel_part(p, op.p1.x, region));
}

// One bevel shading value (`bevel_maps`' shade_into): highlight (p1.z = 0) or shadow amount for
// height-gradient scale `depth`, times `region`, through the gloss contour.
// Height read clamped to the chunk (`bevel_maps`' `hc`): past the edge it continues the edge's.
fn ra_clamped(p: vec2<i32>) -> f32 {
    return textureLoad(tex_a, clamp(p, vec2(0), vec2<i32>(chunk.size) - vec2(1)), 0).r;
}

fn bevel_part(p: vec2<i32>, depth: f32, region: f32) -> f32 {
    let s = bevel_gloss(p, depth);
    if (op.p1.z > 0.5) { return max(1.0 - 2.0 * s, 0.0) * region; }
    return max(2.0 * s - 1.0, 0.0) * region;
}

// The gloss contour's output (`bevel_maps`): 0 full shadow .. ½ flat .. 1 full highlight.
fn bevel_gloss(p: vec2<i32>, depth: f32) -> f32 {
    // Prewitt over the 3 × 3 neighbourhood, as `shade_into`.
    let gx = (ra_clamped(p + vec2(1, -1)) + ra_clamped(p + vec2(1, 0)) + ra_clamped(p + vec2(1, 1))
        - ra_clamped(p + vec2(-1, -1)) - ra_clamped(p + vec2(-1, 0)) - ra_clamped(p + vec2(-1, 1))) / 6.0 * depth;
    let gy = (ra_clamped(p + vec2(-1, 1)) + ra_clamped(p + vec2(0, 1)) + ra_clamped(p + vec2(1, 1))
        - ra_clamped(p + vec2(-1, -1)) - ra_clamped(p + vec2(0, -1)) - ra_clamped(p + vec2(1, -1))) / 6.0 * depth;
    let n = vec3(-gx, -gy, 1.0);
    let len = sqrt(n.x * n.x + n.y * n.y + 1.0);
    let shade = (n.x * op.p0.x + n.y * op.p0.y + n.z * op.p0.z) / len;
    let se = op.p0.w;
    let k = shade - se;
    // `effects::gloss`: shading 0 .. ½ (flat) .. 1 through the gloss contour; above ½ is
    // highlight, below shadow.
    var s = 0.5 - 0.5 * clamp(-k / max(se, 1e-3), 0.0, 1.0);
    if (k > 0.0) { s = 0.5 + 0.5 * clamp(k / max(1.0 - se, 1e-3), 0.0, 1.0); }
    if (op.p1.w > 0.5) { s = lut(0, s); }
    return s;
}

// Bevel texture (`effects::bevel_height`): A + k × luminance of the pattern (× its alpha; 1 −
// that when inverted); p0 = (k, invert), placement in p3 / p4 as for pattern paints.
@fragment
fn fs_mbeveltex(in: VOut) -> @location(0) vec4<f32> {
    let p = local(in.pos);
    let c = pattern_sample(doc_px(p));
    var l = (0.299 * c.r + 0.587 * c.g + 0.114 * c.b) * c.a;
    if (op.p0.y > 0.5) { l = 1.0 - l; }
    return mout(textureLoad(tex_a, p, 0).r + op.p0.x * l);
}

// Stroke band from a distance map (`effects::stroke_band`): clamp(width + 0.5 - d), p0.x = width,
// p0.y = 1 for the inside part, 0 the outside one, −1 the plain band (Stroke Emboss's ring), p0.z
// the other part's width. On a partly covered edge pixel of the shape S (`layer_tex`): with both
// parts, the share of the pixel the band across the edge covers; one part, at most its width of
// the part of the pixel on its side.
@fragment
fn fs_mstroke(in: VOut) -> @location(0) vec4<f32> {
    let p = local(in.pos);
    let d = textureLoad(tex_a, p, 0).r;
    let band = clamp(op.p0.x + 0.5 - d, 0.0, 1.0);
    if (op.p0.y < -0.5) { return mout(band); }
    let a = textureLoad(layer_tex, p, 0).r;
    if (a <= INSIDE_EPS || a >= 1.0 - INSIDE_EPS) { return mout(band); }
    let inside = op.p0.y > 0.5;
    let in_w = select(op.p0.z, op.p0.x, inside);
    let out_w = select(op.p0.x, op.p0.z, inside);
    if (in_w > 0.0 && out_w > 0.0) { return mout(clamp(min(a, in_w) + min(1.0 - a, out_w), 0.0, 1.0)); }
    let part = select(1.0 - a, a, inside);
    return mout(min(band, op.p0.x / part));
}

// Stroke Emboss's strokes (`effects::build_maps`): p0.x = 0: max(A, B), their union; 1: A inside
// the shape S (`layer_tex`), else B (0 when p0.y = 0: no stroke reaches outside); 2: A where the
// ring B is above 1e-6, else 0.
@fragment
fn fs_mring(in: VOut) -> @location(0) vec4<f32> {
    let p = local(in.pos);
    let a = textureLoad(tex_a, p, 0).r;
    let mode = i32(op.p0.x);
    if (mode == 0) { return mout(max(a, textureLoad(tex_b, p, 0).r)); }
    if (mode == 1) {
        if (textureLoad(layer_tex, p, 0).r > INSIDE_EPS) { return mout(a); }
        if (op.p0.y > 0.5) { return mout(textureLoad(tex_b, p, 0).r); }
        return mout(0.0);
    }
    if (textureLoad(tex_b, p, 0).r > 1e-6) { return mout(a); }
    return mout(0.0);
}
