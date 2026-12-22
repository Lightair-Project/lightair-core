//! The compositor (docs/plans/screen-studio.md, 4.2): one result frame from the screen's frame,
//! the camera view (zoom), the pointer and its clicks, on the backdrop. `wgpu` (Metal on macOS,
//! Direct3D 12 on Windows), headless; the frame comes back as RGBA bytes.
//!
//! The backdrop and shadow use the same maths as the live `lightair_backdrop` source, and the
//! pointer the same shapes (`shapes`), so Live and the Editor look alike.

use std::collections::HashMap;

use crate::edit::Look;
use crate::shapes::{self, Bitmap, RES};
use crate::zoom::View;

/// Floats in the shader's uniform block (`U`).
const U_LEN: usize = 124;

/// The blend number of a layer mixed in linear light (past the blend modes').
const LINEAR_MIX: f32 = 14.0;

/// One draw: its uniforms, the texture it samples, its mask (by [`crate::mask::MaskImage::id`])
/// and its curves (by [`crate::grade::CurveTable::id`]).
type Draw = ([f32; U_LEN], Tex, Option<u64>, Option<u64>);

const SHADER: &str = r#"
struct U {
    out_size: vec4<f32>,
    rect: vec4<f32>,
    uv: vec4<f32>,
    mode: vec4<f32>,
    pivot: vec4<f32>,
    c0: vec4<f32>,
    c1: vec4<f32>,
    c2: vec4<f32>,
    dir_shadow: vec4<f32>,
    shadow_rect: vec4<f32>,
    // x: masks in use, y: a mask's block size (texture pixels), z: sharpening (0..1)
    mask_info: vec4<f32>,
    masks: array<vec4<f32>, 4>,
    // picture layers: x: kept inside a box around the centre (turned with the layer), yz: its
    // half size (output pixels)
    clip: vec4<f32>,
    // x: the blend mode (0 normal: laid over), y: there's a mask
    blend: vec4<f32>,
    // the key: x 1 chroma, 2 luma; yzw the key colour. key_b: chroma: similarity, smoothness,
    // spill; luma: low, high, softness
    key_a: vec4<f32>,
    key_b: vec4<f32>,
    // x: the picture comes premultiplied (1 as encoded, 2 as light); yz: its size in pixels (what a cut-out is measured
    // in, whatever the texture's own size)
    spare: vec4<f32>,
    // the grade's wheels (each channel's amount) and x: graded, y: through curves
    g_lift: vec4<f32>,
    g_gamma: vec4<f32>,
    g_gain: vec4<f32>,
    // x: graded, y: through curves; z: temperature, w: tint
    g_info: vec4<f32>,
    // the offset wheel (each channel's amount) and w: contrast
    g_offset: vec4<f32>,
    // chroma key: y light wrap, z clip black, w clip white
    key_c: vec4<f32>,
    // x: what the stage shows instead: 1 a chroma key's matte, 3 the picture as it was
    view: vec4<f32>,
    // the grade's colour curves: x hue against hue, y hue against saturation, z brightness against
    // saturation (each in use), w the brightness curves (master, red, green, blue) in use
    g_hsl: vec4<f32>,
    // what the grade touches: x 1 a colour range, 3 a mask's matte shown (a mask limit otherwise
    // is drawn as a layer of its own); y inverted, z softness
    lim_a: vec4<f32>,
    // the range: hue low and high (a turn), saturation low and high
    lim_hue: vec4<f32>,
    // brightness low and high
    lim_lum: vec4<f32>,
};
@group(0) @binding(0) var<uniform> u: U;
@group(0) @binding(1) var tex: texture_2d<f32>;
@group(0) @binding(2) var samp: sampler;
// what's been drawn so far (a layer with a blend mode reads it), and the layer's mask
@group(0) @binding(3) var backdrop: texture_2d<f32>;
@group(0) @binding(4) var mask: texture_2d<f32>;
// the grade's curves: 256 steps in two rows, the first each channel's (row 0), the second the
// colour curves (hue shift and saturation by hue, saturation by brightness)
@group(0) @binding(5) var curves: texture_2d<f32>;

struct V { @builtin(position) pos: vec4<f32>, @location(0) local: vec2<f32>, @location(1) px: vec2<f32> };

@vertex
fn vs(@builtin(vertex_index) i: u32) -> V {
    var corners = array<vec2<f32>, 6>(vec2(0.0, 0.0), vec2(1.0, 0.0), vec2(0.0, 1.0), vec2(1.0, 0.0), vec2(1.0, 1.0), vec2(0.0, 1.0));
    let local = corners[i];
    var p = u.rect.xy + local * u.rect.zw;
    // turned around the pivot
    let a = u.mode.w;
    let d = p - u.pivot.xy;
    p = u.pivot.xy + vec2(d.x * cos(a) - d.y * sin(a), d.x * sin(a) + d.y * cos(a));
    var out: V;
    out.pos = vec4(p.x / u.out_size.x * 2.0 - 1.0, 1.0 - p.y / u.out_size.y * 2.0, 0.0, 1.0);
    out.local = local;
    out.px = p;
    // a picture or made layer tilted in 3D, with perspective: around the horizontal axis, then
    // the vertical, the eye two picture-sizes away
    let tilt = u.dir_shadow.xy;
    if (u.mode.x > 1.5 && u.mode.x < 4.5 && abs(tilt.x) + abs(tilt.y) > 0.0001) {
        let q = (local - vec2(0.5, 0.5)) * u.rect.zw;
        let y1 = q.y * cos(tilt.x);
        let z1 = q.y * sin(tilt.x);
        let x2 = q.x * cos(tilt.y) + z1 * sin(tilt.y);
        let z2 = -q.x * sin(tilt.y) + z1 * cos(tilt.y);
        let w = 1.0 + z2 / (max(u.rect.z, u.rect.w) * 2.0);
        let f = vec2(x2, y1) / w;
        let c = u.pivot.xy;
        let t = c + vec2(f.x * cos(a) - f.y * sin(a), f.x * sin(a) + f.y * cos(a));
        out.pos = vec4((t.x / u.out_size.x * 2.0 - 1.0) * w, (1.0 - t.y / u.out_size.y * 2.0) * w, 0.0, w);
        out.px = t;
    }
    return out;
}

// sRGB-encoded colour to linear light (a compositor that blends in linear light, into an sRGB
// target that encodes again)
fn to_linear(c: vec3<f32>) -> vec3<f32> {
    let lo = c / 12.92;
    let hi = pow((max(c, vec3(0.0)) + vec3(0.055)) / 1.055, vec3(2.4));
    return select(hi, lo, c <= vec3(0.04045));
}

// the same, for an HDR compositor's pictures: values past 1 (brighter than SDR white) and below
// 0 (colours outside BT.709's primaries) kept, the curve mirrored below 0
fn to_linear_extended(c: vec3<f32>) -> vec3<f32> {
    let a = abs(c);
    let lo = a / 12.92;
    let hi = pow((a + vec3(0.055)) / 1.055, vec3(2.4));
    return sign(c) * select(hi, lo, a <= vec3(0.04045));
}

fn to_srgb(c: vec3<f32>) -> vec3<f32> {
    let x = clamp(c, vec3(0.0), vec3(1.0));
    let lo = x * 12.92;
    let hi = 1.055 * pow(x, vec3(1.0 / 2.4)) - vec3(0.055);
    return select(hi, lo, x <= vec3(0.0031308));
}

const LUMA: vec3<f32> = vec3<f32>(0.299, 0.587, 0.114);

// BT.601 chroma (Cb, Cr): a keyer measures colour apart from brightness
fn chroma(c: vec3<f32>) -> vec2<f32> {
    let y = dot(c, LUMA);
    return vec2<f32>((c.b - y) * 0.565, (c.r - y) * 0.713);
}

// how much of a picture colour a chroma key keeps: its distance from the key colour in chroma,
// then clipped between the matte's black and white points
fn chroma_alpha(rgb: vec3<f32>) -> f32 {
    let key = chroma(u.key_a.yzw);
    let dist = distance(chroma(rgb), key);
    let sim = u.key_b.x;
    let a = smoothstep(sim, sim + max(u.key_b.y, 0.0001), dist);
    let lo = u.key_c.z;
    let hi = max(u.key_c.w, lo + 0.001);
    return clamp((a - lo) / (hi - lo), 0.0, 1.0);
}

// a colour (straight alpha) through the layer's key; `pos` is the pixel drawn (what's under it
// is read for the light wrap), `uv` where the picture is read, `dims` its size
fn keyed(c: vec4<f32>, pos: vec2<f32>, uv: vec2<f32>, dims: vec2<f32>) -> vec4<f32> {
    let k = u32(u.key_a.x + 0.5);
    if (k == 1u) {
        let alpha = chroma_alpha(c.rgb);
        var rgb = c.rgb;
        // spill: the key colour's own channel held to the average of the other two
        if (u.key_b.z > 0.0) {
            let kc = u.key_a.yzw;
            // the key's channel as a mask, not an index: Direct3D's older shader compiler (used
            // where dxcompiler.dll isn't beside the program) can't write to `rgb[ch]`
            var ch = vec3(0.0, 1.0, 0.0);
            if (kc.r >= kc.g && kc.r >= kc.b) {
                ch = vec3(1.0, 0.0, 0.0);
            } else if (kc.b >= kc.g) {
                ch = vec3(0.0, 0.0, 1.0);
            }
            let own = dot(rgb, ch);
            let others = (rgb.r + rgb.g + rgb.b - own) * 0.5;
            rgb = mix(rgb, vec3(mix(own, min(own, others), clamp(u.key_b.z, 0.0, 1.0))), ch);
        }
        // light wrap: the background, blurred, let in where the subject's edge is near
        if (u.key_c.y > 0.0 && alpha > 0.0) {
            let radius = u.key_c.y * 14.0 + 2.0;
            var gone = 0.0;
            var bg = vec3(0.0);
            var bga = 0.0;
            for (var i = 0; i < 8; i++) {
                let a = f32(i) * 0.7854;
                let d = vec2(cos(a), sin(a));
                let q = textureSampleLevel(tex, samp, uv + d * radius / dims, 0.0);
                gone += 1.0 - chroma_alpha(q.rgb) * q.a;
                let b = textureLoad(backdrop, vec2<i32>(pos + d * radius * 1.5), 0);
                bg += b.rgb;
                bga += b.a;
            }
            let b0 = textureLoad(backdrop, vec2<i32>(pos), 0);
            bg += b0.rgb;
            bga += b0.a;
            if (bga > 0.0001) {
                var bgc = bg / bga;
                if (u.out_size.z > 0.5) {
                    bgc = to_srgb(bgc);
                }
                let edge = clamp(gone * 0.125 * 1.5, 0.0, 1.0);
                rgb = mix(rgb, bgc, edge * clamp(u.key_c.y, 0.0, 1.0) * 0.7 * min(bga / 9.0, 1.0));
            }
        }
        return vec4(rgb, c.a * alpha);
    }
    if (k == 2u) {
        let y = dot(c.rgb, vec3<f32>(0.2126, 0.7152, 0.0722));
        let soft = max(u.key_b.z, 0.0001);
        // (a bound at the end of the range cuts nothing: white stays when it's kept up to 1)
        let lo = select(smoothstep(u.key_b.x - soft, u.key_b.x + soft, y), 1.0, u.key_b.x <= 0.0);
        let hi = select(1.0 - smoothstep(u.key_b.y - soft, u.key_b.y + soft, y), 1.0, u.key_b.y >= 1.0);
        return vec4(c.rgb, c.a * lo * hi);
    }
    return c;
}

fn rgb_to_hsv(c: vec3<f32>) -> vec3<f32> {
    let mx = max(c.r, max(c.g, c.b));
    let mn = min(c.r, min(c.g, c.b));
    let d = mx - mn;
    var h = 0.0;
    if (d > 0.00001) {
        if (mx == c.r) {
            h = (c.g - c.b) / d;
            if (h < 0.0) {
                h += 6.0;
            }
        } else if (mx == c.g) {
            h = 2.0 + (c.b - c.r) / d;
        } else {
            h = 4.0 + (c.r - c.g) / d;
        }
        h = h / 6.0;
    }
    return vec3(h, select(0.0, d / mx, mx > 0.00001), mx);
}

fn hsv_to_rgb(c: vec3<f32>) -> vec3<f32> {
    let k = fract(vec3(c.x) + vec3(1.0, 0.6666667, 0.3333333));
    let p = abs(k * 6.0 - vec3(3.0));
    return c.z * mix(vec3(1.0), clamp(p - vec3(1.0), vec3(0.0), vec3(1.0)), c.y);
}

// the grade's colour curves: a colour moved on the wheel, its saturation changed by its hue and
// by its brightness; near grey, where hue means nothing, they act less
fn colour_curves(rgb: vec3<f32>) -> vec3<f32> {
    let c = clamp(rgb, vec3(0.0), vec3(1.0));
    let hsv = rgb_to_hsv(c);
    let w = smoothstep(0.02, 0.2, hsv.y);
    let hx = (hsv.x * 255.0 + 0.5) / 256.0;
    let lx = (dot(c, LUMA) * 255.0 + 0.5) / 256.0;
    let by_hue = textureSampleLevel(curves, samp, vec2(hx, 0.75), 0.0);
    let by_light = textureSampleLevel(curves, samp, vec2(lx, 0.75), 0.0);
    var h = hsv.x;
    if (u.g_hsl.x > 0.5) {
        h = fract(h + (by_hue.r - 0.5) * w + 1.0);
    }
    var k = 1.0;
    if (u.g_hsl.y > 0.5) {
        k = k * mix(1.0, by_hue.g * 2.0, w);
    }
    if (u.g_hsl.z > 0.5) {
        k = k * by_light.b * 2.0;
    }
    return hsv_to_rgb(vec3(h, clamp(hsv.y * k, 0.0, 1.0), hsv.z));
}

// a window's weight at x: 1 between lo and hi, falling off over `soft` outside; a bound at the
// end of the range cuts nothing
fn window(x: f32, lo: f32, hi: f32, soft: f32) -> f32 {
    let a = select(smoothstep(lo - soft, lo, x), 1.0, lo <= 0.0);
    let b = select(1.0 - smoothstep(hi, hi + soft, x), 1.0, hi >= 1.0);
    return a * b;
}

// how much of the grade a colour gets when it's limited to a colour range: the matte (1 inside)
fn limit_matte(c: vec3<f32>) -> f32 {
    let hsv = rgb_to_hsv(clamp(c, vec3(0.0), vec3(1.0)));
    let soft = u.lim_a.z * 0.25;
    // the hue window goes round through red when its low end is past its high end
    let lo = u.lim_hue.x;
    let hi = u.lim_hue.y;
    let width = select(hi - lo, hi - lo + 1.0, lo > hi);
    let centre = fract(lo + width * 0.5);
    let dh = abs(hsv.x - centre);
    let d = min(dh, 1.0 - dh);
    var hw = 1.0 - smoothstep(width * 0.5, width * 0.5 + soft, d);
    // a grey has no hue: only the saturation window says whether it's in
    hw = mix(1.0, hw, smoothstep(0.02, 0.1, hsv.y));
    let sw = window(hsv.y, u.lim_hue.z, u.lim_hue.w, soft);
    let lw = window(dot(clamp(c, vec3(0.0), vec3(1.0)), LUMA), u.lim_lum.x, u.lim_lum.y, soft);
    let m = hw * sw * lw;
    return select(m, 1.0 - m, u.lim_a.y > 0.5);
}

// the separable blend modes (straight colours, sRGB-encoded): b under, s over; and lighter
// colour, whichever of the two is brighter (as a whole colour, not channel by channel)
fn blended(m: u32, b: vec3<f32>, s: vec3<f32>) -> vec3<f32> {
    let one = vec3(1.0);
    if (m == 13u) {
        let y = vec3(0.2126, 0.7152, 0.0722);
        return select(b, s, dot(s, y) > dot(b, y));
    }
    let screen = b + s - b * s;
    switch m {
        case 1u: { return b * s; }
        case 2u: { return screen; }
        case 3u: { return select(one - 2.0 * (one - b) * (one - s), 2.0 * b * s, b <= vec3(0.5)); }
        case 4u: { return min(b, s); }
        case 5u: { return max(b, s); }
        case 6u: {
            let d = min(one, b / max(one - s, vec3(1e-5)));
            return select(select(d, one, s >= one), vec3(0.0), b <= vec3(0.0));
        }
        case 7u: {
            let d = one - min(one, (one - b) / max(s, vec3(1e-5)));
            return select(select(d, vec3(0.0), s <= vec3(0.0)), one, b >= one);
        }
        case 8u: { return select(one - 2.0 * (one - b) * (one - s), 2.0 * b * s, s <= vec3(0.5)); }
        case 9u: {
            let d = select(sqrt(b), ((16.0 * b - 12.0) * b + 4.0) * b, b <= vec3(0.25));
            return select(b + (2.0 * s - one) * (d - b), b - (one - 2.0 * s) * b * (one - b), s <= vec3(0.5));
        }
        case 10u: { return abs(b - s); }
        case 11u: { return b + s - 2.0 * b * s; }
        case 12u: { return min(b + s, one); }
        default: { return s; }
    }
}

// a layer's colour (premultiplied) put over what's drawn by its blend mode: normal is left to
// the pipeline's blending; another mode reads what's under it and writes the whole result
fn composite(o: vec4<f32>, pos: vec2<f32>) -> vec4<f32> {
    let m = u32(u.blend.x + 0.5);
    if (m == 0u) {
        return o;
    }
    let back = textureLoad(backdrop, vec2<i32>(pos), 0);
    let ab = back.a;
    let lin = u.out_size.z > 0.5;
    var cb = select(vec3(0.0), back.rgb / max(ab, 1e-5), ab > 0.0);
    var cs = select(vec3(0.0), o.rgb / max(o.a, 1e-5), o.a > 0.0);
    // mixed in linear light (a film dissolve): the two weighed as light, encoded again
    if (m == 14u) {
        if (lin) {
            return o;
        }
        let a = o.a + ab * (1.0 - o.a);
        let l = (o.a * to_linear(cs) + (1.0 - o.a) * ab * to_linear(cb)) / max(a, 1e-5);
        return vec4(to_srgb(l) * a, a);
    }
    if (lin) {
        cb = to_srgb(cb);
        cs = to_srgb(cs);
    }
    var mixed = (1.0 - ab) * cs + ab * clamp(blended(m, cb, cs), vec3(0.0), vec3(1.0));
    if (lin) {
        mixed = to_linear(mixed);
    }
    return vec4(o.a * mixed + (1.0 - o.a) * back.rgb, o.a + ab * (1.0 - o.a));
}

fn rounded_box(p: vec2<f32>, half: vec2<f32>, r: f32) -> f32 {
    let q = abs(p) - half + vec2(r, r);
    return length(max(q, vec2(0.0, 0.0))) + min(max(q.x, q.y), 0.0) - r;
}

@fragment
fn fs(v: V) -> @location(0) vec4<f32> {
    let mode = u.mode.x;
    if (mode > 4.5) {
        // a frame copied as it is (frames drawn apart for blend modes, put on the target), times
        // a weight; motion blur's samples are summed in linear light: y 1 takes an sRGB-encoded
        // frame to linear light, 2 the sum back
        var c = textureLoad(tex, vec2<i32>(v.pos.xy), 0);
        if (u.mode.y > 0.5 && c.a > 0.0) {
            let s = c.rgb / c.a;
            c = vec4(select(to_srgb(s), to_linear(max(s, vec3(0.0))), u.mode.y < 1.5) * c.a, c.a);
        }
        return c * u.mode.z;
    }
    if (mode < 0.5) {
        // backdrop: a three-colour gradient, and the shadow under the screen
        let uv = v.px / u.out_size.xy;
        let t = clamp(dot(uv - vec2(0.5, 0.5), u.dir_shadow.xy) + 0.5, 0.0, 1.0);
        let lo = mix(u.c0.rgb, u.c1.rgb, clamp(t * 2.0, 0.0, 1.0));
        let hi = mix(u.c1.rgb, u.c2.rgb, clamp(t * 2.0 - 1.0, 0.0, 1.0));
        var c = mix(lo, hi, step(0.5, t));
        // a wallpaper or picture instead of the gradient (its covering part in `uv`)
        if (u.mode.z > 1.5) {
            c = textureSampleLevel(tex, samp, u.uv.xy + uv * u.uv.zw, 0.0).rgb;
        }
        let blur = u.dir_shadow.z;
        let centre = u.shadow_rect.xy + u.shadow_rect.zw * 0.5 + vec2(0.0, blur * 0.35);
        let d = rounded_box(v.px - centre, u.shadow_rect.zw * 0.5, u.mode.y);
        let s = 1.0 - smoothstep(-blur, blur, d);
        // only outside the card: the inset shows the backdrop
        let outside = smoothstep(-1.0, 1.0, rounded_box(v.px - (u.shadow_rect.xy + u.shadow_rect.zw * 0.5), u.shadow_rect.zw * 0.5, u.mode.y));
        // nothing behind it: the shadow alone, as see-through black
        if (u.mode.z > 2.5) {
            return vec4(0.0, 0.0, 0.0, u.dir_shadow.w * s * outside);
        }
        c = c * (1.0 - u.dir_shadow.w * s * outside);
        return vec4(c, 1.0);
    }
    var uv = u.uv.xy + v.local * u.uv.zw;
    // picture layers: the part drawn turned about its centre (in the picture's pixels)
    if (mode > 1.5 && abs(u.mode.y) > 0.00001) {
        let px = max(u.spare.yz, vec2(1.0, 1.0));
        let c = u.uv.xy + u.uv.zw * 0.5;
        let o = (uv - c) * px;
        let a = u.mode.y;
        uv = c + vec2(o.x * cos(a) - o.y * sin(a), o.x * sin(a) + o.y * cos(a)) / px;
    }
    if (mode < 1.5) {
        let dims = vec2<f32>(textureDimensions(tex));
        // hidden areas: big blocks of colour
        var masked = false;
        for (var i = 0u; i < u32(u.mask_info.x); i++) {
            let m = u.masks[i];
            if (uv.x >= m.x && uv.y >= m.y && uv.x <= m.x + m.z && uv.y <= m.y + m.w) {
                masked = true;
            }
        }
        if (masked) {
            let cell = vec2(u.mask_info.y, u.mask_info.y) / dims;
            uv = (floor(uv / cell) + vec2(0.5, 0.5)) * cell;
        }
        var colour = textureSampleLevel(tex, samp, uv, 0.0);
        // zoomed in: contrast-adaptive sharpening (AMD's CAS)
        let sharp = u.mask_info.z;
        if (sharp > 0.0 && !masked) {
            let d = 1.0 / dims;
            let n = textureSampleLevel(tex, samp, uv - vec2(0.0, d.y), 0.0).rgb;
            let s = textureSampleLevel(tex, samp, uv + vec2(0.0, d.y), 0.0).rgb;
            let e = textureSampleLevel(tex, samp, uv + vec2(d.x, 0.0), 0.0).rgb;
            let w = textureSampleLevel(tex, samp, uv - vec2(d.x, 0.0), 0.0).rgb;
            let c = colour.rgb;
            let mn = min(c, min(min(n, s), min(e, w)));
            let mx = max(c, max(max(n, s), max(e, w)));
            let amp = sqrt(clamp(min(mn, vec3(1.0) - mx) / max(mx, vec3(1e-4)), vec3(0.0), vec3(1.0)));
            let wt = -amp / mix(8.0, 5.0, sharp);
            colour = vec4(clamp((c + (n + s + e + w) * wt) / (vec3(1.0) + 4.0 * wt), vec3(0.0), vec3(1.0)), colour.a);
        }
        // the screen, its corners rounded
        let half = u.rect.zw * 0.5;
        let d = rounded_box(v.px - (u.rect.xy + half), half, u.mode.y);
        let a = clamp(0.5 - d, 0.0, 1.0);
        return vec4(colour.rgb, 1.0) * a * u.mode.z;
    }
    let colour = textureSample(tex, samp, uv);
    if (mode > 2.5) {
        // a picture layer (straight alpha): its hidden areas pixelated, through its filter
        var c = colour;
        let dims = vec2<f32>(textureDimensions(tex));
        let uv0 = uv;
        for (var i = 0u; i < u32(u.mask_info.x); i++) {
            let m = u.masks[i];
            if (uv.x >= m.x && uv.y >= m.y && uv.x <= m.x + m.z && uv.y <= m.y + m.w) {
                let cell = vec2(u.mask_info.y, u.mask_info.y) / dims;
                uv = (floor(uv / cell) + vec2(0.5, 0.5)) * cell;
                c = textureSampleLevel(tex, samp, uv, 0.0);
            }
        }
        let blur = u.c1.y;
        if (blur > 0.0) {
            var sum = c;
            for (var i = 0; i < 12; i++) {
                let a = f32(i) * 0.5236;
                let r = blur * 0.02 * (1.0 + f32(i % 2));
                sum += textureSampleLevel(tex, samp, uv + vec2(cos(a), sin(a)) * r, 0.0);
            }
            c = sum / 13.0;
        }
        // a premultiplied picture (another compositor's frame) made straight: 1 multiplied as
        // encoded, 2 as light, then encoded (Live's own frames)
        if (u.spare.x > 1.5 && c.a > 0.0) {
            c = vec4(to_srgb(clamp(to_linear(c.rgb) / c.a, vec3(0.0), vec3(1.0))), c.a);
        } else if (u.spare.x > 0.5 && c.a > 0.0) {
            c = vec4(c.rgb / c.a, c.a);
        }
        if (u.view.x < 2.5) {
            c = keyed(c, v.pos.xy, uv, dims);
        }
        // the stage shows a chroma key's matte
        if (u.view.x > 0.5 && u.view.x < 1.5 && u.key_a.x > 0.5 && u.key_a.x < 1.5) {
            c = vec4(vec3(c.a), 1.0);
        }
        var rgb = c.rgb + vec3(u.c0.x);
        rgb = (rgb - vec3(0.5)) * u.c0.y + vec3(0.5);
        let lum = dot(rgb, vec3(0.299, 0.587, 0.114));
        rgb = mix(vec3(lum), rgb, u.c0.z);
        rgb += vec3(u.c0.w * 0.08, 0.0, -u.c0.w * 0.08);
        let edge = distance(v.local, vec2(0.5, 0.5)) * 1.414;
        rgb *= 1.0 - u.c1.x * smoothstep(0.3, 1.0, edge);
        // the grade: lift, gain, gamma, then the curves (not while the stage shows a matte or
        // the picture as it was)
        let plain = u.view.x > 0.5;
        let before_grade = rgb;
        if (u.g_info.x > 0.5 && !plain) {
            let t = u.g_info.z * 0.2;
            let m = u.g_info.w * 0.2;
            let balance = vec3((1.0 + t) * (1.0 + m * 0.5), 1.0 - m, (1.0 - t) * (1.0 + m * 0.5));
            let g = (clamp(rgb, vec3(0.0), vec3(1.0)) + u.g_offset.xyz) * balance;
            let lifted = g * (vec3(1.0) + u.g_gain.xyz) + u.g_lift.xyz * (vec3(1.0) - g);
            rgb = pow(max(lifted, vec3(0.0)), vec3(1.0) / max(vec3(1.0) + u.g_gamma.xyz, vec3(0.1)));
            rgb = (rgb - vec3(0.435)) * (1.0 + u.g_offset.w) + vec3(0.435);
        }
        if (u.g_info.y > 0.5 && u.g_hsl.w > 0.5 && !plain) {
            let at = (clamp(rgb, vec3(0.0), vec3(1.0)) * 255.0 + vec3(0.5)) / 256.0;
            rgb = vec3(
                textureSampleLevel(curves, samp, vec2(at.r, 0.25), 0.0).r,
                textureSampleLevel(curves, samp, vec2(at.g, 0.25), 0.0).g,
                textureSampleLevel(curves, samp, vec2(at.b, 0.25), 0.0).b,
            );
        }
        if (u.g_info.y > 0.5 && u.g_hsl.x + u.g_hsl.y + u.g_hsl.z > 0.5 && !plain) {
            rgb = colour_curves(rgb);
        }
        // limited to a colour range: the grade only where the matte is; the matte shown instead
        if (u.lim_a.x > 0.5 && u.lim_a.x < 1.5) {
            let m = limit_matte(before_grade);
            rgb = select(mix(before_grade, rgb, m), vec3(m), u.view.x > 1.5 && u.view.x < 2.5);
        }
        // limited to a mask, its matte shown (the layer's mask is the matte)
        if (u.lim_a.x > 2.5) {
            rgb = vec3(textureSampleLevel(mask, samp, uv0, 0.0).r);
        }
        let linear = u.out_size.z > 0.5;
        if (u.out_size.w > 0.5) {
            // an HDR compositor: what's past SDR's range kept
            rgb = to_linear_extended(rgb);
        } else {
            rgb = clamp(rgb, vec3(0.0), vec3(1.0));
            if (linear) {
                rgb = to_linear(rgb);
            }
        }
        var alpha = c.a;
        // a cut-out: a rounded box around the crop window, in the picture's pixels, its soft
        // edge and its border the outermost pixels
        if (u.c2.x > 0.5) {
            let size = select(dims, u.spare.yz, u.spare.y > 0.0);
            let d = rounded_box(uv0 * size - u.pivot.zw, u.dir_shadow.zw, u.c2.y);
            let edge = max(u.c2.z, 0.75);
            let inside = 1.0 - smoothstep(-edge, 0.0, d);
            if (u.c2.w > 0.0) {
                let ring = smoothstep(-u.c2.w - edge, -u.c2.w, d) * u.shadow_rect.a;
                var border = u.shadow_rect.rgb;
                if (linear) {
                    border = to_linear(border);
                }
                rgb = mix(rgb, border, ring);
                alpha = max(alpha, ring);
            }
            alpha = alpha * inside;
        }
        // where this pixel is in the layer's own (turned) frame, from its centre
        let turn = u.mode.w;
        let e = v.px - u.pivot.xy;
        let r = vec2(e.x * cos(turn) + e.y * sin(turn), -e.x * sin(turn) + e.y * cos(turn));
        // tilted: what grows past the picture's own box is cut off (the filter draws into it)
        let tilt = u.dir_shadow.xy;
        if (abs(tilt.x) + abs(tilt.y) > 0.0001) {
            if (abs(r.x) > u.rect.z * 0.5 + 0.5 || abs(r.y) > u.rect.w * 0.5 + 0.5) {
                alpha = 0.0;
            }
        }
        // kept inside its box (a picture covering it, the rest cut off)
        if (u.clip.x > 0.5) {
            let inside = clamp(u.clip.yz - abs(r) + vec2(0.5), vec2(0.0), vec2(1.0));
            alpha = alpha * inside.x * inside.y;
        }
        // a wipe: only the side of a line the layer is kept on (output pixels)
        let n = u.c1.zw;
        if (dot(n, n) > 0.0) {
            alpha = alpha * clamp(dot(v.px, n) - u.mask_info.w + 0.5, 0.0, 1.0);
        }
        // its masks
        if (u.blend.y > 0.5) {
            alpha = alpha * textureSampleLevel(mask, samp, uv0, 0.0).r;
        }
        return composite(vec4(rgb * alpha, alpha) * u.mode.z, v.pos.xy);
    }
    // a sprite (premultiplied)
    var o = colour;
    if (u.out_size.z > 0.5 && colour.a > 0.0) {
        o = vec4(to_linear(colour.rgb / colour.a) * colour.a, colour.a);
    }
    if (u.blend.y > 0.5) {
        o = o * textureSampleLevel(mask, samp, uv, 0.0).r;
    }
    // (a wipe, as above)
    let n = u.c1.zw;
    if (dot(n, n) > 0.0) {
        o = o * clamp(dot(v.px, n) - u.mask_info.w + 0.5, 0.0, 1.0);
    }
    return composite(o * u.mode.z, v.pos.xy);
}
"#;

/// The pointer, where it is on the screen (fractions), as drawn.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PointerDraw {
    pub x: f32,
    pub y: f32,
    /// `lightair_platform::input::Shape` as a number (0 arrow, 1 I-beam, 3 crosshair).
    pub shape: u8,
    pub opacity: f32,
    /// Degrees.
    pub tilt: f32,
}

/// One frame's content.
pub struct Frame<'a> {
    /// The screen's picture, RGBA, `screen_size`.
    pub screen: &'a [u8],
    pub screen_size: (u32, u32),
    pub view: View,
    pub pointer: Option<PointerDraw>,
    /// The pointer's size in result pixels at no zoom.
    pub pointer_px: f32,
    /// The pointer's look (0 pointer, 1 dot, 2 ring) and click effect (0 none, 1 circle, 2 ripple).
    pub pointer_style: i64,
    pub click_style: i64,
    /// Clicks to draw: where (fractions of the screen) and how far along (0..1).
    pub clicks: Vec<(f32, f32, f32)>,
    /// Areas hidden (x, y, w, h as fractions of the screen), up to four.
    pub masks: Vec<(f32, f32, f32, f32)>,
    /// Sharpening while zoomed in (0 none .. 1 most).
    pub sharpen: f32,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Sprite {
    Arrow,
    IBeam,
    Cross,
    Dot,
    Ring,
    ClickRing,
    ClickDisc,
}

/// A picture in a frame of layers: RGBA (straight alpha), placed with its centre at `center`
/// (result pixels), drawn `draw` big, turned `rotation` degrees, at `opacity`.
/// A layer's pixels: RGBA bytes (uploaded), (macOS, iOS) a decoder's IOSurface-backed buffer
/// drawn over the same memory, or a texture already on the shared device.
#[derive(Clone, Copy)]
pub enum Pixels<'a> {
    Rgba(&'a [u8]),
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    Buffer(&'a crate::texture::PixelBuffer),
    /// A texture on the shared device ([`shared_gpu`]), drawn as it is: `Rgba8Unorm` or
    /// `Bgra8Unorm` holding sRGB-encoded colours (as uploaded bytes are), with
    /// `TEXTURE_BINDING`. A phone's camera frames converted on the GPU, pictures made once.
    Texture(&'a wgpu::Texture),
    /// What's been drawn under it so far: an adjustment layer, its filter, effects, masks and
    /// opacity applied to everything below.
    Backdrop,
}

/// A layer's centre, drawn size and turn (degrees), as a motion-blur sample puts them.
pub type Place = ((f32, f32), (f32, f32), f32);

/// How a layer's picture is made straight before it's drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Unpremultiply {
    /// It is already.
    #[default]
    No,
    /// Its colours come times their opacity, as encoded.
    Encoded,
    /// Its colours were multiplied as light, then encoded (Live's compositor's own pictures, as
    /// a raw take records what's see-through).
    Light,
}

pub struct Layer<'a> {
    pub pixels: Pixels<'a>,
    pub size: (u32, u32),
    pub center: (f32, f32),
    pub draw: (f32, f32),
    pub rotation: f32,
    pub opacity: f32,
    /// Made pictures (text, shapes) come premultiplied, and take no filter.
    pub premultiplied: bool,
    pub filter: crate::sequence::Filter,
    /// Hidden areas: pixelated (fractions of the picture: x, y, w, h; at most 4).
    pub masks: &'a [(f32, f32, f32, f32)],
    /// The catalog's effects on it, and the clip's own time (seconds) for those that move.
    pub effects: &'a [crate::sequence::ClipEffect],
    pub time: f32,
    /// The part of the picture drawn: x, y, w, h (fractions; a negative size mirrors it).
    pub uv: (f32, f32, f32, f32),
    /// That part turned about its centre (radians, picture layers): the picture turns inside
    /// its box, the box stays (a stabilised clip).
    pub uv_turn: f32,
    /// A cut-out of the picture (a scene object's shape).
    pub cut: Option<Cut>,
    /// The Studio looks drawn on its picture first (beauty, relight), with what they follow.
    pub looks: Option<&'a crate::looks::LayerLooks>,
    /// 3D tilt in degrees, with perspective: around the horizontal axis (positive: the bottom
    /// recedes), then the vertical (positive: the left side recedes). What grows past the
    /// layer's box is cut off.
    pub tilt: (f32, f32),
    /// Only the part on one side of a line is drawn (a wipe): `(nx, ny, offset)`, kept where
    /// `nx * x + ny * y >= offset` in output pixels (`(nx, ny)` a unit vector).
    pub keep: Option<(f32, f32, f32)>,
    /// Only what's inside a box around the centre, turned with the layer, is drawn: its half
    /// size in output pixels (a picture filling its box, the overflow cut off after a tilt).
    pub bounds: Option<(f32, f32)>,
    /// How it mixes with what's under it.
    pub blend: crate::sequence::BlendMode,
    /// A key making part of it see-through (picture layers).
    pub key: Option<crate::sequence::Keyer>,
    /// Its masks, drawn ([`crate::mask::draw`]): its alpha multiplied by them, over the picture.
    pub mask: Option<&'a crate::mask::MaskImage>,
    /// A camera's person matte and its background effect: what's behind the person blurred
    /// (without the person in it), removed or replaced ([`crate::cam_background`]).
    pub cam_bg: Option<(&'a crate::mask::MaskImage, &'a crate::cam_background::Look)>,
    /// The picture comes premultiplied (a frame drawn by another compositor) and is drawn as a
    /// picture (filter, key, masks).
    pub unpremultiply: Unpremultiply,
    /// Mixed with what's under it in linear light, as light adds (a film dissolve), in a
    /// compositor that otherwise mixes sRGB-encoded colours.
    pub linear: bool,
    /// Its grade (picture layers): the wheels, and its curves baked ([`crate::grade::table`]).
    pub grade: Option<&'a crate::grade::Grade>,
    pub curves: Option<&'a crate::grade::CurveTable>,
}

/// A cut-out of a layer's picture: a rounded box in the picture's own pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Cut {
    /// The box's centre and half size, in the picture's pixels (its crop window).
    pub centre: (f32, f32),
    pub half: (f32, f32),
    /// Corner radius, soft edge and border width, in the picture's pixels.
    pub radius: f32,
    pub feather: f32,
    pub border: f32,
    /// The border's colour: straight RGBA, 0..1.
    pub border_color: [f32; 4],
}

/// Which texture a draw samples.
enum Tex {
    Screen,
    Wallpaper,
    Sprite(Sprite),
    Slot(usize),
    /// A slot's picture through its effects.
    Fx(usize),
    /// What's been drawn so far (an adjustment layer).
    Backdrop,
    /// The running average of a motion-blurred frame's samples.
    Accum,
}

pub struct Compositor {
    device: wgpu::Device,
    queue: wgpu::Queue,
    pipeline: wgpu::RenderPipeline,
    /// The same shader writing its colour as it is (layers with a blend mode, which work out the
    /// whole result themselves; the finished frame copied on to the target).
    pipeline_replace: wgpu::RenderPipeline,
    /// Where a frame with blend modes is drawn, and a copy of it a blended layer reads.
    work: Option<(wgpu::Texture, wgpu::Texture)>,
    /// The sum of a motion-blurred frame's samples, in 16-bit float (made when first wanted).
    accum: Option<wgpu::Texture>,
    /// The shader adding its colour to what's there, into a 16-bit float texture (the samples).
    pipeline_sum: wgpu::RenderPipeline,
    /// Cameras' backgrounds done behind the person (made when first wanted): the pipelines,
    /// each layer's textures, and the pictures put behind.
    cam_bg: Option<crate::cam_background::Pipelines>,
    cam_bg_states: HashMap<usize, crate::cam_background::State>,
    cam_bg_images: HashMap<String, Option<wgpu::Texture>>,
    /// Layers' masks, by what they were drawn from.
    mask_tex: HashMap<u64, wgpu::Texture>,
    /// Layers' curve tables, by what they were made from.
    curve_tex: HashMap<u64, wgpu::Texture>,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    /// Mip chains of pictures drawn much smaller than they are.
    mips: crate::mip::Mips,
    target: wgpu::Texture,
    readback: wgpu::Buffer,
    size: (u32, u32),
    look: Look,
    blank: wgpu::Texture,
    screen: Option<(wgpu::Texture, (u32, u32))>,
    sprites: HashMap<Sprite, (wgpu::Texture, (f32, f32))>,
    /// A picture drawn as the backdrop instead of its gradient (a wallpaper or the person's own).
    wallpaper: Option<(wgpu::Texture, (u32, u32))>,
    /// The wallpaper is a numbered screen backdrop the look asked for (`Look::backdrop`), drawn
    /// here because no picture was given: which one.
    wallpaper_of: Option<i64>,
    /// Picture layers' textures, by position in the frame.
    slots: Vec<(wgpu::Texture, (u32, u32))>,
    /// macOS, iOS: the decoders' buffers drawn in the last frame (their memory is the slots'
    /// textures).
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    held: Vec<crate::texture::PixelBuffer>,
    /// The slots holding a texture that isn't the compositor's own (a decoder's buffer, a
    /// caller's texture): never written into.
    imported: std::collections::HashSet<usize>,
    /// macOS, iOS: decoders' Y'CbCr pictures converted for drawing ([`crate::convert`]), by slot:
    /// each slot's texture used again for the next picture of the same size.
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    converted: HashMap<usize, wgpu::Texture>,
    /// Frames stay in [`Compositor::target`], neither read back nor presented.
    keep: bool,
    /// Clip effects, made when first used, and each slot's picture through its effects.
    fx: Option<crate::fx::Fx>,
    /// The Studio looks' passes (made when first used).
    looks: Option<crate::looks::render::Looks>,
    fx_out: Vec<Option<wgpu::Texture>>,
    /// Adjustment layers' effects and time, by layer, run on what's drawn under them as the frame
    /// is drawn.
    adjust: Vec<Option<(Vec<crate::sequence::ClipEffect>, f32)>>,
    /// macOS: frames drawn into an IOSurface for the window (no read back).
    #[cfg(target_os = "macos")]
    surface: Option<crate::surface::Target>,
    /// Its frames are BGRA (an IOSurface can be drawn into).
    #[cfg(target_os = "macos")]
    bgra: bool,
    /// Windows: frames presented into a DirectComposition visual's swap chain (the window's
    /// player, under its UI), not read back.
    #[cfg(windows)]
    visual: Option<wgpu::Surface<'static>>,
    #[cfg(windows)]
    visual_config: Option<wgpu::SurfaceConfiguration>,
    #[cfg(windows)]
    bgra_out: bool,
    /// iOS, macOS: frames drawn into a wgpu surface on a `CAMetalLayer` the caller shows (a
    /// phone's player) and presented there, not read back; and the format frames are drawn in.
    #[cfg(any(target_os = "ios", target_os = "macos", target_os = "android"))]
    layer: Option<wgpu::Surface<'static>>,
    #[cfg(any(target_os = "ios", target_os = "macos", target_os = "android"))]
    layer_config: Option<wgpu::SurfaceConfiguration>,
    /// Picture layers blended in linear light into an sRGB target ([`Compositor::new_linear`]).
    linear: bool,
    /// An HDR compositor ([`Compositor::new_hdr`]): linear light in a 16-bit float target,
    /// pictures' values past SDR's range kept.
    extended: bool,
    /// An HDR compositor's SDR white and peak in nits: what decoded and captured pictures are
    /// converted for ([`Compositor::set_hdr_levels`]).
    hdr_levels: (f32, f32),
    /// BGRA frames asked for where the GPU can't draw BGRA: drawn RGBA, swapped on read-back.
    swap: bool,
    /// The last frame was for a layer or visual that gave no texture to draw into: it wasn't
    /// shown, and the caller should draw it again ([`Compositor::missed`]).
    missed: bool,
    #[cfg(any(target_os = "ios", target_os = "macos", target_os = "android"))]
    out_format: wgpu::TextureFormat,
    /// Frames start transparent instead of black (an export that keeps transparency).
    transparent: bool,
    /// The screen's shadow is drawn with nothing behind it too.
    shadow_alone: bool,
    /// A viewer's scopes and false colour, run on the frames drawn ([`Compositor::set_scope_link`]).
    scopes: Option<crate::scopes::ScopeTap>,
}

/// Windows: set when a visual's swap chain was (re)made: DirectComposition shows it once the
/// window's composition is committed (the app does, and clears this).
#[cfg(windows)]
pub static VISUAL_CHANGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn rgb(c: u32) -> [f32; 4] {
    [((c >> 16) & 0xFF) as f32 / 255.0, ((c >> 8) & 0xFF) as f32 / 255.0, (c & 0xFF) as f32 / 255.0, 1.0]
}

/// The largest box of aspect `aspect` (w/h) in (x, y, w, h), centred.
pub fn fit(aspect: f32, x: f32, y: f32, w: f32, h: f32) -> (f32, f32, f32, f32) {
    let (bw, bh) = if w / h > aspect { (h * aspect, h) } else { (w, w / aspect) };
    (x + (w - bw) / 2.0, y + (h - bh) / 2.0, bw, bh)
}

/// The graphics device, made once (making one takes a while) and shared by every compositor.
/// The graphics APIs the app asked for ([`set_backends`]).
static BACKENDS: std::sync::OnceLock<wgpu::Backends> = std::sync::OnceLock::new();

/// Which graphics APIs lightair-render may use, asked before its first frame (false: too late,
/// the device is made). `WGPU_BACKEND` still wins, for testing. Without it: Direct3D 12 on
/// Windows, Vulkan then OpenGL ES on Android, wgpu's choice elsewhere.
pub fn set_backends(backends: wgpu::Backends) -> bool {
    BASE.get().is_none() && BACKENDS.set(backends).is_ok()
}

/// The instance and adapter everything is made with: the first of the wanted APIs that has an
/// adapter.
static BASE: std::sync::OnceLock<Result<(wgpu::Instance, wgpu::Adapter), String>> = std::sync::OnceLock::new();

/// The graphics processor asked for: the fast one, unless the user chose "Power saving" for
/// this app in Windows' graphics settings (an explicit preference overrides theirs otherwise).
fn power_preference() -> wgpu::PowerPreference {
    #[cfg(windows)]
    if lightair_media::decode::windows::device::user_gpu_preference() == Some(1) {
        return wgpu::PowerPreference::LowPower;
    }
    wgpu::PowerPreference::HighPerformance
}

fn base() -> Result<&'static (wgpu::Instance, wgpu::Adapter), String> {
    BASE.get_or_init(|| {
        let tries: Vec<wgpu::Backends> = match (wgpu::Backends::from_env(), BACKENDS.get()) {
            (Some(env), _) => vec![env],
            (None, Some(b)) => vec![*b],
            // Windows: Direct3D 12, which can present into a DirectComposition visual (the player)
            _ if cfg!(windows) && std::env::var_os("LIGHTAIR_EDITOR_VULKAN").is_none() => vec![wgpu::Backends::DX12],
            // Android: Vulkan where there is one (an emulator's OpenGL ES adapter would be picked
            // over its Vulkan otherwise), else OpenGL ES; a software Vulkan (an emulator's,
            // which falls over) only when there's no OpenGL ES either
            _ if cfg!(target_os = "android") => vec![wgpu::Backends::VULKAN, wgpu::Backends::GL],
            _ => vec![wgpu::Backends::all()],
        };
        let mut last = String::from("no graphics adapter");
        let mut software: Option<(wgpu::Instance, wgpu::Adapter)> = None;
        let count = tries.len();
        for (i, backends) in tries.into_iter().enumerate() {
            let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
            desc.backends = backends;
            // Android: no debug labels or validation layers (an emulator's Vulkan driver falls
            // over on them); WGPU_DEBUG and the like still turn them on
            if cfg!(target_os = "android") {
                desc.flags = wgpu::InstanceFlags::empty();
            }
            desc.flags = desc.flags.with_env();
            let instance = wgpu::Instance::new(desc);
            match pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: power_preference(),
                ..Default::default()
            })) {
                Ok(adapter) => {
                    let info = adapter.get_info();
                    if info.device_type == wgpu::DeviceType::Cpu && i + 1 < count {
                        software.get_or_insert((instance, adapter));
                        continue;
                    }
                    tracing::info!(name = info.name, backend = ?info.backend, kind = ?info.device_type, "lightair-render's adapter");
                    return Ok((instance, adapter));
                }
                Err(e) => last = format!("no graphics adapter ({backends:?}): {e}"),
            }
        }
        software.ok_or(last)
    })
    .as_ref()
    .map_err(String::clone)
}

#[cfg(any(target_os = "ios", target_os = "macos", target_os = "android", windows))]
fn instance() -> &'static wgpu::Instance {
    &base().expect("an instance is only asked for once a compositor exists").0
}

/// The adapter the shared device was made on.
static ADAPTER: std::sync::OnceLock<wgpu::Adapter> = std::sync::OnceLock::new();

/// The shared device and queue, once made (or given: [`set_device`]).
static GPU: std::sync::OnceLock<Result<(wgpu::Device, wgpu::Queue), String>> = std::sync::OnceLock::new();

fn gpu() -> Result<(wgpu::Device, wgpu::Queue), String> {
    GPU.get_or_init(|| {
        let adapter = base()?.1.clone();
        let _ = ADAPTER.set(adapter.clone());
        // what this adapter offers, not wgpu's defaults: those ask for more than some adapters have
        // (16 inter-stage shader variables against the iOS simulator's and some older GPUs' 15),
        // and then there's no device at all
        #[allow(unused_mut)]
        let mut desc = wgpu::DeviceDescriptor { required_limits: adapter.limits(), ..Default::default() };
        // Windows: every Direct3D 12 heap is charged to the process's memory in full, used or
        // not. wgpu's default blocks (128 MB, 64 MB where the CPU writes) and a view heap of a
        // million descriptors made the device alone ~310 MB; small blocks and 100,000 views (the
        // compositor binds a few dozen at a time) make it ~95 MB.
        #[cfg(windows)]
        {
            // decoded pictures opened from Direct3D 11: NV12 and P010 textures, 16-bit samples; and
            // the adapter's own format abilities, so R16/RG16 planes can be drawn into (10-bit
            // exports to the GPU's encoder)
            desc.required_features = adapter.features()
                & (wgpu::Features::TEXTURE_FORMAT_NV12
                    | wgpu::Features::TEXTURE_FORMAT_P010
                    | wgpu::Features::TEXTURE_FORMAT_16BIT_NORM
                    | wgpu::Features::TEXTURE_ADAPTER_SPECIFIC_FORMAT_FEATURES);
            desc.memory_hints = wgpu::MemoryHints::MemoryUsage;
            desc.required_limits.max_non_sampler_bindings = desc.required_limits.max_non_sampler_bindings.min(100_000);
        }
        // Android: with the Vulkan extensions decoded and camera buffers are drawn with, if it has them
        #[cfg(target_os = "android")]
        if let Some(made) = crate::android::open_device(&adapter) {
            return Ok(made);
        }
        pollster::block_on(adapter.request_device(&desc)).map_err(|e| format!("no graphics device: {e}"))
    })
    .clone()
}

/// The instance and adapter the shared device is (or will be) made on, without making it: for a
/// caller that makes the device itself, with extensions of its own ([`set_device`]).
pub fn shared_adapter() -> Result<(wgpu::Instance, wgpu::Adapter), String> {
    base().cloned()
}

/// Uses `device` and `queue`, made on [`shared_adapter`]'s adapter, as the shared device (a
/// phone's camera frames imported zero-copy need Vulkan extensions wgpu doesn't ask for; an
/// editor presenting into its own surface on the same device). Once, before anything draws:
/// false when the shared device exists already.
pub fn set_device(device: wgpu::Device, queue: wgpu::Queue) -> bool {
    let Ok((_, adapter)) = base() else { return false };
    let mut given = false;
    GPU.get_or_init(|| {
        given = true;
        let _ = ADAPTER.set(adapter.clone());
        Ok((device, queue))
    });
    given
}

/// The device every compositor draws with, and the instance and adapter it was made from.
pub struct SharedGpu {
    pub instance: wgpu::Instance,
    pub adapter: wgpu::Adapter,
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
}

/// The shared device (made on first use, as for a compositor): for textures a caller makes for
/// [`Pixels::Texture`], and surfaces it presents [`Compositor::target`] into.
pub fn shared_gpu() -> Result<SharedGpu, String> {
    let (device, queue) = gpu()?;
    let (instance, adapter) = base()?.clone();
    Ok(SharedGpu { instance, adapter, device, queue })
}

/// A texture's pixels read back (RGBA8 or BGRA8, given as RGBA, top row first); `None` for
/// another format or when the GPU fails. Slow: for thumbnails and tests, not per frame.
pub fn read_texture(texture: &wgpu::Texture) -> Option<Vec<u8>> {
    let bgra = match texture.format() {
        wgpu::TextureFormat::Rgba8Unorm | wgpu::TextureFormat::Rgba8UnormSrgb => false,
        wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Bgra8UnormSrgb => true,
        // a decoded picture converted for drawing
        wgpu::TextureFormat::Rgba16Float => return crate::convert::read_rgba(texture),
        _ => return None,
    };
    let (device, queue) = gpu().ok()?;
    let (w, h) = (texture.width(), texture.height());
    let row = padded_row(w);
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: (row * h) as u64,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = device.create_command_encoder(&Default::default());
    encoder.copy_texture_to_buffer(
        texture.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(row), rows_per_image: Some(h) },
        },
        wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
    );
    queue.submit([encoder.finish()]);
    let slice = buffer.slice(..);
    slice.map_async(wgpu::MapMode::Read, |_| {});
    device.poll(wgpu::PollType::wait_indefinitely()).ok()?;
    let mut out = Vec::with_capacity((w * h * 4) as usize);
    {
        let data = slice.get_mapped_range().ok()?;
        for y in 0..h as usize {
            let start = y * row as usize;
            out.extend_from_slice(&data[start..start + w as usize * 4]);
        }
    }
    if bgra {
        for px in out.as_chunks_mut::<4>().0 {
            px.swap(0, 2);
        }
    }
    Some(out)
}

impl Compositor {
    /// A compositor making `size` frames with this look (RGBA).
    pub fn new(size: (u32, u32), look: Look) -> Result<Compositor, String> {
        Self::new_with(size, look, false)
    }

    /// A compositor whose frames are BGRA when `bgra` (as a window draws them: no swapping).
    pub fn new_with(size: (u32, u32), look: Look, bgra: bool) -> Result<Compositor, String> {
        Self::new_in(size, look, bgra, false, false)
    }

    /// A compositor that blends picture layers in linear light (the scene renderer's, so a
    /// scene's see-through objects and soft edges come out the same in every app). Its frames
    /// are still sRGB-encoded bytes. Reads frames back or presents into a layer; no IOSurface or
    /// visual.
    pub fn new_linear(size: (u32, u32), bgra: bool) -> Result<Compositor, String> {
        Self::new_in(size, Look::default(), bgra, true, false)
    }

    /// A compositor for an export: frames drawn into a 16-bit float [`Compositor::target`] (the
    /// pictures' precision kept for 10-bit and wider outputs) and kept there, never read back
    /// ([`Compositor::keep_on_gpu`]); the export's last pass converts them for its encoder.
    pub fn new_float(size: (u32, u32), look: Look) -> Result<Compositor, String> {
        Self::new_in(size, look, false, false, true)
    }

    /// A compositor for an HDR canvas: picture layers blended in linear light into a 16-bit
    /// float [`Compositor::target`] that holds linear light (1.0 is SDR white), kept on the GPU.
    /// Pictures brighter than SDR white, and colours outside BT.709's primaries (as negative
    /// values), are kept: frames are scRGB-like, BT.709's primaries in extended range.
    pub fn new_hdr(size: (u32, u32)) -> Result<Compositor, String> {
        Self::new_in(size, Look::default(), false, true, true)
    }

    /// Whether this is an HDR compositor ([`Compositor::new_hdr`]).
    pub fn is_hdr(&self) -> bool {
        self.extended
    }

    /// An HDR compositor's SDR white (its 1.0) and the peak it's mastered for, in nits: HDR
    /// pictures (PQ, HLG, a linear HDR capture) are drawn at their brightness against that
    /// white, those brighter than the peak rolled off to it (203 and 1000 until set).
    pub fn set_hdr_levels(&mut self, white_nits: f32, peak_nits: f32) {
        self.hdr_levels = (white_nits.max(1.0), peak_nits.max(white_nits));
    }

    fn new_in(size: (u32, u32), look: Look, bgra: bool, linear: bool, float: bool) -> Result<Compositor, String> {
        let (device, queue) = gpu()?;
        // BGRA where the GPU draws and reads it back; OpenGL ES (which says it can, then reads
        // BGRA back as zeros) and any that can't: RGBA, the bytes swapped as it's read back. And
        // Android, whose surfaces take no BGRA (a player presents into one)
        let wanted = if linear { wgpu::TextureFormat::Bgra8UnormSrgb } else { wgpu::TextureFormat::Bgra8Unorm };
        let swap = bgra
            && (cfg!(target_os = "android")
                || !ADAPTER.get().is_some_and(|a| {
                    let usage = a.get_texture_format_features(wanted).allowed_usages;
                    a.get_info().backend != wgpu::Backend::Gl
                        && usage.contains(wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC)
                }));
        let out_format = match (bgra && !swap, linear) {
            _ if float => wgpu::TextureFormat::Rgba16Float,
            (true, false) => wgpu::TextureFormat::Bgra8Unorm,
            (false, false) => wgpu::TextureFormat::Rgba8Unorm,
            (true, true) => wgpu::TextureFormat::Bgra8UnormSrgb,
            (false, true) => wgpu::TextureFormat::Rgba8UnormSrgb,
        };
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("lightair-render"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: None,
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 5,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 4,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: None,
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let make_pipeline_for = |format: wgpu::TextureFormat, blend: Option<wgpu::BlendState>| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("lightair-render"),
                layout: Some(&pipeline_layout),
                vertex: wgpu::VertexState {
                    module: &module,
                    entry_point: Some("vs"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &module,
                    entry_point: Some("fs"),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState { format, blend, write_mask: wgpu::ColorWrites::ALL })],
                }),
                multiview_mask: None,
                cache: None,
            })
        };
        let make_pipeline = |blend: Option<wgpu::BlendState>| make_pipeline_for(out_format, blend);
        let pipeline = make_pipeline(Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING));
        let pipeline_replace = make_pipeline(None);
        let add = wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::One,
            dst_factor: wgpu::BlendFactor::One,
            operation: wgpu::BlendOperation::Add,
        };
        let pipeline_sum =
            make_pipeline_for(wgpu::TextureFormat::Rgba16Float, Some(wgpu::BlendState { color: add, alpha: add }));
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Linear,
            ..Default::default()
        });
        let target = device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d { width: size.0, height: size.1, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: out_format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::COPY_SRC
                | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: (padded_row(size.0) * size.1) as u64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mips = crate::mip::Mips::new(&device);
        let mut c = Compositor {
            blank: Self::texture_of(&device, &queue, &[0, 0, 0, 0], (1, 1)),
            device,
            queue,
            pipeline,
            pipeline_replace,
            work: None,
            accum: None,
            pipeline_sum,
            cam_bg: None,
            cam_bg_states: HashMap::new(),
            cam_bg_images: HashMap::new(),
            mask_tex: HashMap::new(),
            curve_tex: HashMap::new(),
            layout,
            sampler,
            mips,
            target,
            readback,
            size,
            look,
            screen: None,
            wallpaper: None,
            wallpaper_of: None,
            sprites: HashMap::new(),
            slots: Vec::new(),
            #[cfg(any(target_os = "macos", target_os = "ios"))]
            held: Vec::new(),
            imported: Default::default(),
            #[cfg(any(target_os = "macos", target_os = "ios"))]
            converted: HashMap::new(),
            keep: float,
            fx: None,
            looks: None,
            fx_out: Vec::new(),
            adjust: Vec::new(),
            #[cfg(target_os = "macos")]
            surface: None,
            #[cfg(target_os = "macos")]
            bgra,
            #[cfg(windows)]
            visual: None,
            #[cfg(windows)]
            visual_config: None,
            #[cfg(windows)]
            bgra_out: bgra,
            #[cfg(any(target_os = "ios", target_os = "macos", target_os = "android"))]
            layer: None,
            #[cfg(any(target_os = "ios", target_os = "macos", target_os = "android"))]
            layer_config: None,
            missed: false,
            linear,
            extended: linear && float,
            hdr_levels: (203.0, 1000.0),
            swap,
            #[cfg(any(target_os = "ios", target_os = "macos", target_os = "android"))]
            out_format,
            transparent: false,
            shadow_alone: false,
            scopes: None,
        };
        let pointer = rgb(0x0090FF);
        let col = [pointer[0], pointer[1], pointer[2]];
        let mk: [(Sprite, Bitmap); 7] = [
            (Sprite::Arrow, shapes::arrow()),
            (Sprite::IBeam, shapes::ibeam()),
            (Sprite::Cross, shapes::crosshair()),
            (Sprite::Dot, shapes::dot(col)),
            (Sprite::Ring, shapes::ring(col, 0.36, 0.08)),
            (Sprite::ClickRing, shapes::ring([1.0, 1.0, 1.0], 0.44, 0.05)),
            (Sprite::ClickDisc, shapes::disc(col)),
        ];
        for (s, b) in mk {
            let t = Self::texture_of(&c.device, &c.queue, &b.rgba, (RES as u32, RES as u32));
            c.sprites.insert(s, (t, b.hot));
        }
        Ok(c)
    }

    pub(crate) fn texture_of(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        rgba: &[u8],
        size: (u32, u32),
    ) -> wgpu::Texture {
        Self::texture_for(device, queue, rgba, size, wgpu::TextureUsages::empty())
    }

    /// [`Self::texture_of`], used for `more` too.
    fn texture_for(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        rgba: &[u8],
        size: (u32, u32),
        more: wgpu::TextureUsages,
    ) -> wgpu::Texture {
        let t = device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d { width: size.0, height: size.1, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST | more,
            view_formats: &[],
        });
        Self::upload(queue, &t, rgba, size);
        t
    }

    fn upload(queue: &wgpu::Queue, t: &wgpu::Texture, rgba: &[u8], size: (u32, u32)) {
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: t,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            rgba,
            wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(4 * size.0), rows_per_image: Some(size.1) },
            wgpu::Extent3d { width: size.0, height: size.1, depth_or_array_layers: 1 },
        );
    }

    /// A picture drawn behind the screen in place of the backdrop's gradient (`None`: the gradient
    /// again). RGBA, `size` pixels; it covers the result, cropped to fit.
    pub fn set_wallpaper(&mut self, picture: Option<(&[u8], (u32, u32))>) {
        self.wallpaper_of = None;
        self.wallpaper = picture.map(|(rgba, size)| (Self::texture_of(&self.device, &self.queue, rgba, size), size));
    }

    /// The screen [`Compositor::render`] draws when its frame has no pixels of its own: a texture on
    /// the shared device.
    pub(crate) fn set_screen(&mut self, screen: wgpu::Texture, size: (u32, u32)) {
        self.screen = Some((screen, size));
    }

    /// Where the screen sits in the result (x, y, w, h), for a screen of `aspect`.
    pub fn screen_box(&self, aspect: f32) -> (f32, f32, f32, f32) {
        let (w, h) = (self.size.0 as f32, self.size.1 as f32);
        let pad = h * (self.look.padding + self.look.inset);
        fit(aspect, pad, pad, w - 2.0 * pad, h - 2.0 * pad)
    }

    /// The take's rounded, shadowed edge: the picture's box grown by the inset.
    pub fn card_box(&self, aspect: f32) -> (f32, f32, f32, f32) {
        let b = self.screen_box(aspect);
        let i = self.size.1 as f32 * self.look.inset;
        (b.0 - i, b.1 - i, b.2 + 2.0 * i, b.3 + 2.0 * i)
    }

    /// Composites one frame; RGBA, top row first.
    pub fn render(&mut self, f: &Frame) -> Vec<u8> {
        self.render_with_blur(f, None)
    }

    /// As [`Compositor::render`], with motion blur: the screen drawn once for each of `blur`'s
    /// samples, blended in as a running average, and the pointer as a streak of copies
    /// ([`crate::motion_blur`]). `None`: the frame as it always was.
    pub fn render_with_blur(&mut self, f: &Frame, blur: Option<&crate::motion_blur::Blur>) -> Vec<u8> {
        // a look that numbers one of the screen backdrops (an older take's, a compositor made
        // from a look alone) and no picture given: that backdrop, drawn once as the picture
        if (self.wallpaper.is_none() || self.wallpaper_of.is_some()) && self.wallpaper_of != Some(self.look.backdrop) {
            let wanted = self.look.backdrop;
            let size = ((self.size.0 / 2).max(2), (self.size.1 / 2).max(2));
            let raster = crate::sequence::Background::of_screen_backdrop(wanted).and_then(|b| b.raster(size.0, size.1));
            self.wallpaper = raster.map(|rgba| (Self::texture_of(&self.device, &self.queue, &rgba, size), size));
            self.wallpaper_of = Some(wanted);
        }
        // the screen's texture, made again only when its size changes (none given: the one set,
        // `Compositor::set_screen`)
        if f.screen.is_empty() && self.screen.is_some() {
        } else if self.screen.as_ref().is_none_or(|(_, s)| *s != f.screen_size) {
            let t = Self::texture_of(&self.device, &self.queue, f.screen, f.screen_size);
            self.screen = Some((t, f.screen_size));
        } else if let Some((t, s)) = &self.screen {
            Self::upload(&self.queue, t, f.screen, *s);
        }
        let (ow, oh) = (self.size.0 as f32, self.size.1 as f32);
        let aspect = f.screen_size.0 as f32 / f.screen_size.1.max(1) as f32;
        let bx = self.screen_box(aspect);
        // rounded only with space around it (full-bleed, the frame's own corners are the screen's)
        let card = self.card_box(aspect);
        let inset_px = oh * self.look.inset;
        let framed = self.look.padding > 0.0 || self.look.inset > 0.0;
        let card_radius = if framed { card.2.min(card.3) * self.look.radius } else { 0.0 };
        // the picture's corners follow the card's, round the inset
        let radius = (card_radius - inset_px).max(0.0);
        let base = |rect: [f32; 4]| {
            let mut u = [0f32; U_LEN];
            u[0..4].copy_from_slice(&[ow, oh, 0.0, 0.0]);
            u[4..8].copy_from_slice(&rect);
            u[8..12].copy_from_slice(&[0.0, 0.0, 1.0, 1.0]);
            u
        };
        // draws: (uniforms, texture)
        let mut draws: Vec<Draw> = Vec::new();
        let mut back = base([0.0, 0.0, ow, oh]);
        back[12..16].copy_from_slice(&[0.0, card_radius, 1.0, 0.0]);
        // a wallpaper: covering the result, the part of the picture that fits
        if let Some((_, (pw, ph))) = &self.wallpaper {
            let (pa, oa) = (*pw as f32 / (*ph).max(1) as f32, ow / oh);
            let (cw, ch) = if pa > oa { (oa / pa, 1.0) } else { (1.0, pa / oa) };
            back[8..12].copy_from_slice(&[(1.0 - cw) / 2.0, (1.0 - ch) / 2.0, cw, ch]);
            back[14] = 2.0;
        }
        back[32..36].copy_from_slice(&[1.0, 0.0, oh * 0.035, self.look.shadow]);
        back[36..40].copy_from_slice(&[card.0, card.1, card.2, card.3]);
        // the backdrop (the take's background, drawn as a picture: `set_wallpaper`); none:
        // nothing behind the screen (the frame as cleared)
        if self.wallpaper.is_some() {
            draws.push((back, Tex::Wallpaper, None, None));
        } else if self.shadow_alone && self.look.shadow > 0.0 && framed {
            back[14] = 3.0;
            draws.push((back, Tex::Screen, None, None));
        }
        let (vx, vy, vw, vh) = f.view.rect();
        let mut screen = base([bx.0, bx.1, bx.2, bx.3]);
        screen[8..12].copy_from_slice(&[vx, vy, vw, vh]);
        screen[12..16].copy_from_slice(&[1.0, radius, 1.0, 0.0]);
        let masks: Vec<_> = f.masks.iter().take(4).collect();
        // blocks about 1/60 of the screen's width
        screen[40..44].copy_from_slice(&[
            masks.len() as f32,
            (f.screen_size.0 as f32 / 60.0).max(4.0),
            f.sharpen.clamp(0.0, 1.0),
            0.0,
        ]);
        for (k, m) in masks.iter().enumerate() {
            screen[44 + k * 4..48 + k * 4].copy_from_slice(&[m.0, m.1, m.2, m.3]);
        }
        match blur.filter(|b| b.screen_moving) {
            Some(b) => {
                // the samples summed at 1/n each in 16-bit float (no banding), that laid over the
                // backdrop once
                let n = b.subs.len().max(1) as f32;
                let samples: Vec<Draw> = b
                    .subs
                    .iter()
                    .map(|sub| {
                        let mut u = screen;
                        let (sx, sy, sw, sh) = sub.view.rect();
                        u[8..12].copy_from_slice(&[sx, sy, sw, sh]);
                        u[14] = 1.0 / n;
                        u[42] = ((sub.view.scale - 1.0) * 0.6).clamp(0.0, 0.6);
                        (u, Tex::Screen, None, None)
                    })
                    .collect();
                self.sum_draws(&samples);
                let mut u = base([0.0, 0.0, ow, oh]);
                u[12..16].copy_from_slice(&[5.0, 0.0, 1.0, 0.0]);
                draws.push((u, Tex::Accum, None, None));
            }
            None => draws.push((screen, Tex::Screen, None, None)),
        }
        // screen fractions → result pixels, through the view
        let place = |x: f32, y: f32| (bx.0 + (x - vx) / vw * bx.2, bx.1 + (y - vy) / vh * bx.3);
        let inside = |p: (f32, f32)| p.0 >= bx.0 && p.0 <= bx.0 + bx.2 && p.1 >= bx.1 && p.1 <= bx.1 + bx.3;
        let size = f.pointer_px * f.view.scale;
        let sprite = |s: Sprite, at: (f32, f32), px: f32, hot: (f32, f32), angle: f32, opacity: f32| {
            let mut u = base([at.0 - hot.0 * px, at.1 - hot.1 * px, px, px]);
            u[12..16].copy_from_slice(&[2.0, 0.0, opacity, angle.to_radians()]);
            u[16..20].copy_from_slice(&[at.0, at.1, 0.0, 0.0]);
            (u, Tex::Sprite(s), None, None)
        };
        for &(x, y, k) in &f.clicks {
            let at = place(x, y);
            if !inside(at) || f.click_style == 0 {
                continue;
            }
            let (s, grow, fade) = if f.click_style == 1 {
                (Sprite::ClickDisc, 0.9 + 0.3 * k, 0.45)
            } else {
                (Sprite::ClickRing, 0.6 + 1.4 * k, 0.9)
            };
            draws.push(sprite(s, at, size * 1.6 * grow, (0.5, 0.5), 0.0, fade * (1.0 - k)));
        }
        if let Some(p) = f.pointer {
            let at = place(p.x, p.y);
            if inside(at) && p.opacity > 0.001 {
                let (s, tilt) = match (f.pointer_style, p.shape) {
                    (1, _) => (Sprite::Dot, 0.0),
                    (2, _) => (Sprite::Ring, 0.0),
                    (_, 1) => (Sprite::IBeam, 0.0),
                    (_, 3) => (Sprite::Cross, 0.0),
                    _ => (Sprite::Arrow, p.tilt),
                };
                let hot = self.sprites[&s].1;
                match blur.filter(|b| b.subs.iter().any(|s| s.pointer.is_some())) {
                    // moving: a streak of copies along its path through the shutter
                    Some(b) => {
                        let copies: Vec<_> = b
                            .subs
                            .iter()
                            .filter_map(|s| {
                                let q = s.pointer?;
                                let (sx, sy, sw, sh) = s.view.rect();
                                let at = (bx.0 + (q.x - sx) / sw * bx.2, bx.1 + (q.y - sy) / sh * bx.3);
                                Some((at, f.pointer_px * s.view.scale, q.tilt))
                            })
                            .collect();
                        let path: f32 =
                            copies.windows(2).map(|w| (w[1].0.0 - w[0].0.0).hypot(w[1].0.1 - w[0].0.1)).sum();
                        let alpha = crate::motion_blur::pointer_alpha(size, path, copies.len());
                        // the shutter's middle counts most and is drawn last (on top): the streak
                        // fades out towards both its ends
                        let n = copies.len();
                        let mut order: Vec<_> = copies.into_iter().enumerate().filter(|(_, c)| inside(c.0)).collect();
                        let weight = |i: usize| crate::motion_blur::tent(i, n);
                        order.sort_by(|a, b| weight(a.0).total_cmp(&weight(b.0)));
                        for (i, (at, px, tilt_q)) in order {
                            let tilt = if s == Sprite::Arrow { tilt_q } else { tilt };
                            draws.push(sprite(s, at, px, hot, tilt, p.opacity * (alpha * weight(i)).min(1.0)));
                        }
                    }
                    None => draws.push(sprite(s, at, size, hot, tilt, p.opacity)),
                }
            }
        }

        self.draw(draws)
    }

    /// A frame of picture layers on black, back to front.
    /// Frames start transparent (`true`) or black: where nothing covers the frame, it's see-
    /// through. Pixels come premultiplied either way (over black, the same picture).
    /// Frames stay on the GPU in [`Compositor::target`] from now on: [`Compositor::layers`] and
    /// [`Compositor::render`] draw and return nothing, with no read-back and no presenting into
    /// an attached layer, surface or visual. For a caller that draws the frame on to its own
    /// targets (a phone's preview and its hardware encoders).
    pub fn keep_on_gpu(&mut self, keep: bool) {
        self.keep = keep;
    }

    /// The frame just drawn, in a texture of its own, while frames stay on the GPU
    /// ([`Compositor::keep_on_gpu`]); `None` when they're read back.
    pub(crate) fn kept(&self) -> Option<wgpu::Texture> {
        if !self.keep {
            return None;
        }
        let size = self.target.size();
        let t = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("kept frame"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            // (its bytes as they are: what draws it decodes them itself)
            format: self.target.format().remove_srgb_suffix(),
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let mut encoder = self.device.create_command_encoder(&Default::default());
        encoder.copy_texture_to_texture(self.target.as_image_copy(), t.as_image_copy(), size);
        self.queue.submit([encoder.finish()]);
        Some(t)
    }

    /// The texture frames are drawn into: the compositor's size, `Rgba8UnormSrgb` for a linear
    /// compositor (`Bgra8UnormSrgb` if asked for BGRA), `Rgba16Float` for an export's or an HDR
    /// canvas's (linear light there), else `Rgba8Unorm`/`Bgra8Unorm`;
    /// sampleable. Its content is the last frame drawn while [`Compositor::keep_on_gpu`] is on.
    pub fn target(&self) -> &wgpu::Texture {
        &self.target
    }

    /// The scopes and false colour of a viewer's panel, run on every frame drawn from now on while
    /// the link wants them (see [`crate::scopes`]); `None`: none.
    pub fn set_scope_link(&mut self, link: Option<crate::scopes::ScopeLink>) {
        self.scopes = link.map(crate::scopes::ScopeTap::new);
    }

    /// The scope pass (and false colour) for the frame just drawn into our own texture.
    fn scope_encode(&mut self, encoder: &mut wgpu::CommandEncoder) -> bool {
        let Some(tap) = self.scopes.as_mut() else { return false };
        #[cfg(target_os = "macos")]
        let frame = self.surface.as_ref().map_or(&self.target, |s| &s.texture);
        #[cfg(not(target_os = "macos"))]
        let frame = &self.target;
        tap.encode(&self.device, &self.queue, encoder, frame)
    }

    pub fn has_scopes(&self) -> bool {
        self.scopes.is_some()
    }

    /// Keeps the decoder's memory `b` until the GPU has done what it was given so far.
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    pub(crate) fn keep_until_drawn(&self, b: crate::texture::PixelBuffer) {
        self.queue.on_submitted_work_done(move || drop(b));
    }

    /// `picture` (`size` pixels) as a texture this compositor draws as it would the picture itself.
    pub(crate) fn as_texture(&self, picture: &crate::media::Picture, size: (u32, u32)) -> Option<wgpu::Texture> {
        use crate::media::Picture;
        match picture {
            Picture::Texture(t) => Some(t.clone()),
            #[cfg(any(target_os = "macos", target_os = "ios"))]
            Picture::Buffer(b) => {
                let hdr = self.extended.then_some(crate::convert::HdrTarget {
                    white_nits: self.hdr_levels.0,
                    peak_nits: self.hdr_levels.1,
                });
                let format = wgpu::TextureFormat::Rgba16Float;
                let t = match b.is_direct() {
                    true => b.texture(&self.device),
                    false => b.converted_for(&self.device, &self.queue, format, None, hdr),
                };
                t.or_else(|| Some(Self::texture_of(&self.device, &self.queue, &b.rgba()?, size)))
            }
            // (kept as the picture from now on: what looks at its pixels reads them back)
            Picture::Rgba(b) => {
                Some(Self::texture_for(&self.device, &self.queue, b, size, wgpu::TextureUsages::COPY_SRC))
            }
        }
    }

    #[cfg(target_os = "macos")]
    fn scope_collect(&mut self) {
        if let Some(tap) = self.scopes.as_mut() {
            tap.collect(&self.device);
        }
    }

    pub fn set_transparent(&mut self, transparent: bool) {
        self.transparent = transparent;
    }

    /// The screen casts its shadow with nothing behind it too, on see-through (else only on a
    /// backdrop).
    pub(crate) fn set_shadow_alone(&mut self, on: bool) {
        self.shadow_alone = on;
    }

    /// The decoder's buffers drawn this frame go back to it once the GPU has finished the frame
    /// (just submitted), without waiting for that here.
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    fn release_held(&mut self) {
        if !self.held.is_empty() {
            let held = std::mem::take(&mut self.held);
            self.queue.on_submitted_work_done(move || drop(held));
        }
    }

    pub fn layers(&mut self, layers: &[Layer]) -> Vec<u8> {
        self.layers_blur(layers, &[])
    }

    /// As [`Compositor::layers`], with motion blur: the whole frame drawn once for each of
    /// `samples` (every layer's centre, drawn size and turn at that moment) and the draws
    /// averaged. None: the frame as it always was.
    pub fn layers_blur(&mut self, layers: &[Layer], samples: &[Vec<Place>]) -> Vec<u8> {
        let (ow, oh) = (self.size.0 as f32, self.size.1 as f32);
        // the buffers drawn last time: the GPU is done with them now (the paths that read the
        // frame back wait for it; the others hand them to the queue, released once it's done,
        // which this poll lets happen without waiting)
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        {
            self.held.clear();
            let _ = self.device.poll(wgpu::PollType::Poll);
        }
        for (i, l) in layers.iter().enumerate() {
            #[cfg(any(target_os = "macos", target_os = "ios"))]
            let read_back: Vec<u8>;
            let rgba = match l.pixels {
                Pixels::Rgba(b) => b,
                #[cfg(any(target_os = "macos", target_os = "ios"))]
                Pixels::Buffer(b) if !b.is_direct() => {
                    // Y'CbCr at the decoder's precision (or a picture to turn or scale): converted
                    // on the GPU into the slot's own 16-bit float texture, the buffer kept until
                    // the GPU has read it
                    let reuse = self.converted.get(&i);
                    // (an HDR compositor's: kept HDR, past SDR white)
                    let hdr = self.extended.then_some(crate::convert::HdrTarget {
                        white_nits: self.hdr_levels.0,
                        peak_nits: self.hdr_levels.1,
                    });
                    match b.converted_for(&self.device, &self.queue, wgpu::TextureFormat::Rgba16Float, reuse, hdr) {
                        Some(t) => {
                            let size = (t.width(), t.height());
                            self.converted.insert(i, t.clone());
                            if i < self.slots.len() {
                                self.slots[i] = (t, size);
                            } else {
                                self.slots.push((t, size));
                            }
                            self.held.push(b.clone());
                            // never written into as bytes
                            self.imported.insert(i);
                            continue;
                        }
                        None => {
                            read_back = b.rgba().unwrap_or_else(|| vec![0; (l.size.0 * l.size.1 * 4) as usize]);
                            &read_back
                        }
                    }
                }
                #[cfg(any(target_os = "macos", target_os = "ios"))]
                Pixels::Buffer(b) => {
                    // the decoder's own memory as the slot's texture, kept until it's drawn (a
                    // slot that goes back to bytes then gets a texture of its own again)
                    match b.texture(&self.device) {
                        Some(t) => {
                            let size = b.size();
                            if i < self.slots.len() {
                                self.slots[i] = (t, size);
                            } else {
                                self.slots.push((t, size));
                            }
                            self.held.push(b.clone());
                            self.imported.insert(i);
                            continue;
                        }
                        None => {
                            read_back = b.rgba().unwrap_or_else(|| vec![0; (l.size.0 * l.size.1 * 4) as usize]);
                            &read_back
                        }
                    }
                }
                Pixels::Texture(t) => {
                    let size = (t.width(), t.height());
                    if i < self.slots.len() {
                        self.slots[i] = (t.clone(), size);
                    } else {
                        self.slots.push((t.clone(), size));
                    }
                    self.imported.insert(i);
                    continue;
                }
                Pixels::Backdrop => {
                    // no picture of its own: its slot keeps its place
                    if i >= self.slots.len() {
                        self.slots.push((self.blank.clone(), (1, 1)));
                        self.imported.insert(i);
                    }
                    continue;
                }
            };
            let imported = self.imported.remove(&i);
            if !imported && self.slots.get(i).is_some_and(|(_, s)| *s == l.size) {
                Self::upload(&self.queue, &self.slots[i].0, rgba, l.size);
            } else {
                let t = Self::texture_of(&self.device, &self.queue, rgba, l.size);
                if i < self.slots.len() {
                    self.slots[i] = (t, l.size);
                } else {
                    self.slots.push((t, l.size));
                }
            }
        }
        // effects, on the GPU, before they're drawn
        self.fx_out.clear();
        self.adjust.clear();
        for (i, l) in layers.iter().enumerate() {
            let backdrop = matches!(l.pixels, Pixels::Backdrop);
            // its looks first (beauty, relight: Live's passes), then its effects on the result
            let looked = match l.looks.filter(|_| !backdrop) {
                Some(lk) => {
                    let gpu = crate::looks::Gpu::on(&self.device, &self.queue);
                    let looks = self.looks.get_or_insert_with(|| crate::looks::render::Looks::new(&gpu));
                    Some(looks.draw(
                        &gpu,
                        lk.id,
                        &self.slots[i].0,
                        &lk.settings,
                        lk.face.as_ref(),
                        lk.weight,
                        &lk.masks,
                        &lk.pigment,
                        None,
                    ))
                }
                None => None,
            };
            let out = if !backdrop && l.effects.iter().any(|e| e.on) {
                let fx = self.fx.get_or_insert_with(|| crate::fx::Fx::new(&self.device, &self.queue));
                fx.run(looked.as_ref().unwrap_or(&self.slots[i].0), l.size, l.effects, l.time, i).or(looked)
            } else {
                looked
            };
            self.fx_out.push(out);
            self.adjust.push((backdrop && l.effects.iter().any(|e| e.on)).then(|| (l.effects.to_vec(), l.time)));
        }
        // masks, uploaded once each (those no layer uses any more let go)
        for m in layers.iter().filter_map(|l| l.mask) {
            if !self.mask_tex.contains_key(&m.id) {
                let t = self.device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("mask"),
                    size: wgpu::Extent3d { width: m.size.0, height: m.size.1, depth_or_array_layers: 1 },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: wgpu::TextureFormat::R8Unorm,
                    usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                    view_formats: &[],
                });
                self.queue.write_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture: &t,
                        mip_level: 0,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    &m.alpha,
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(m.size.0),
                        rows_per_image: Some(m.size.1),
                    },
                    wgpu::Extent3d { width: m.size.0, height: m.size.1, depth_or_array_layers: 1 },
                );
                self.mask_tex.insert(m.id, t);
            }
        }
        let used: Vec<u64> = layers.iter().filter_map(|l| l.mask.map(|m| m.id)).collect();
        self.mask_tex.retain(|id, _| used.contains(id));
        // a camera's background done behind the person, from the picture as its effects left it
        let mut done = Vec::new();
        for (i, l) in layers.iter().enumerate() {
            let Some((m, look)) = l.cam_bg.filter(|(_, look)| look.on()) else { continue };
            let picture = self.fx_out[i].clone().unwrap_or_else(|| self.slots[i].0.clone());
            let image = match look.image.as_deref().filter(|_| look.mode == 4) {
                Some(path) => self
                    .cam_bg_images
                    .entry(path.to_string())
                    .or_insert_with(|| {
                        let path = std::path::Path::new(path);
                        let c = crate::media::contents(path).ok()?;
                        let k = (2560.0 / c.width.max(1) as f32).min(1.0);
                        let size = (((c.width as f32 * k) as u32).max(2), ((c.height as f32 * k) as u32).max(2));
                        let rgba = crate::media::frame_at(path, 0, size).ok()?;
                        Some(Self::texture_of(&self.device, &self.queue, &rgba, size))
                    })
                    .clone(),
                None => None,
            };
            let pipelines = self.cam_bg.get_or_insert_with(|| {
                crate::cam_background::Pipelines::new(&self.device, wgpu::TextureFormat::Rgba16Float)
            });
            let state = self.cam_bg_states.entry(i).or_default();
            let mask = crate::cam_background::Mask {
                bytes: &m.alpha,
                size: m.size,
                rotation: 0,
                mirrored: false,
                serial: m.id,
            };
            let out = crate::cam_background::draw(
                &self.device,
                &self.queue,
                pipelines,
                state,
                &picture,
                &mask,
                image.as_ref(),
                look,
                self.extended,
            );
            self.fx_out[i] = Some(out);
            done.push(i);
        }
        self.cam_bg_states.retain(|i, _| done.contains(i));
        // curve tables likewise: 256 steps of RGBA
        for c in layers.iter().filter_map(|l| l.curves) {
            if !self.curve_tex.contains_key(&c.id) {
                let t = Self::texture_of(&self.device, &self.queue, &c.rgba, (256, 2));
                self.curve_tex.insert(c.id, t);
            }
        }
        let used: Vec<u64> = layers.iter().filter_map(|l| l.curves.map(|c| c.id)).collect();
        self.curve_tex.retain(|id, _| used.contains(id));
        let build = |at: Option<&[Place]>| -> Vec<Draw> {
            layers
                .iter()
                .enumerate()
                .map(|(i, l)| {
                    let (centre, drawn, turn) =
                        at.and_then(|a| a.get(i).copied()).unwrap_or((l.center, l.draw, l.rotation));
                    let mut u = [0f32; U_LEN];
                    u[0..4].copy_from_slice(&[
                        ow,
                        oh,
                        if self.linear { 1.0 } else { 0.0 },
                        if self.extended { 1.0 } else { 0.0 },
                    ]);
                    u[4..8].copy_from_slice(&[centre.0 - drawn.0 / 2.0, centre.1 - drawn.1 / 2.0, drawn.0, drawn.1]);
                    u[8..12].copy_from_slice(&[l.uv.0, l.uv.1, l.uv.2, l.uv.3]);
                    let mode = if l.premultiplied { 2.0 } else { 3.0 };
                    u[12..16].copy_from_slice(&[mode, l.uv_turn, l.opacity.clamp(0.0, 1.0), turn.to_radians()]);
                    u[16..20].copy_from_slice(&[centre.0, centre.1, 0.0, 0.0]);
                    let f = l.filter;
                    u[20..24].copy_from_slice(&[f.brightness, f.contrast, f.saturation, f.temperature]);
                    u[24..28].copy_from_slice(&[f.vignette, f.blur, 0.0, 0.0]);
                    if let Some(c) = l.cut {
                        u[18..20].copy_from_slice(&[c.centre.0, c.centre.1]);
                        u[28..32].copy_from_slice(&[1.0, c.radius, c.feather, c.border]);
                        u[34..36].copy_from_slice(&[c.half.0, c.half.1]);
                        u[36..40].copy_from_slice(&c.border_color);
                    }
                    u[32..34].copy_from_slice(&[l.tilt.0.to_radians(), l.tilt.1.to_radians()]);
                    let masks: Vec<_> = l.masks.iter().take(4).collect();
                    u[40..44].copy_from_slice(&[masks.len() as f32, (l.size.0 as f32 / 40.0).max(4.0), 0.0, 0.0]);
                    for (k, m) in masks.iter().enumerate() {
                        u[44 + k * 4..48 + k * 4].copy_from_slice(&[m.0, m.1, m.2, m.3]);
                    }
                    if let Some((hw, hh)) = l.bounds {
                        u[60..64].copy_from_slice(&[1.0, hw, hh, 0.0]);
                    }
                    // (after the masks: their info shares the offset's vector)
                    if let Some((nx, ny, offset)) = l.keep {
                        u[26..28].copy_from_slice(&[nx, ny]);
                        u[43] = offset;
                    }
                    u[64..66].copy_from_slice(&[
                        if l.linear { LINEAR_MIX } else { l.blend.index() as f32 },
                        if l.mask.is_some() { 1.0 } else { 0.0 },
                    ]);
                    u[76] = match l.unpremultiply {
                        Unpremultiply::No => 0.0,
                        Unpremultiply::Encoded => 1.0,
                        Unpremultiply::Light => 2.0,
                    };
                    u[77..79].copy_from_slice(&[l.size.0 as f32, l.size.1 as f32]);
                    if let Some(g) = l.grade.filter(|_| !l.premultiplied) {
                        u[80..83].copy_from_slice(&g.lift.channels());
                        u[84..87].copy_from_slice(&g.gamma.channels());
                        u[88..91].copy_from_slice(&g.gain.channels());
                        u[92] = 1.0;
                        u[94] = g.temperature;
                        u[95] = g.tint;
                        u[96..99].copy_from_slice(&g.offset.channels());
                        u[99] = g.contrast;
                    }
                    if l.curves.is_some() && !l.premultiplied {
                        u[93] = 1.0;
                        if let Some(g) = l.grade {
                            let on = |p: &Vec<(f32, f32)>| if p.is_empty() { 0.0 } else { 1.0 };
                            let c = &g.curves;
                            u[108..112].copy_from_slice(&[
                                on(&c.hue_hue),
                                on(&c.hue_sat),
                                on(&c.lum_sat),
                                if c.has_rgb() { 1.0 } else { 0.0 },
                            ]);
                        }
                    }
                    // what the grade touches: a colour range, or a mask's matte shown
                    match l.grade.map(|g| &g.limit) {
                        Some(crate::grade::Limit::Range { hue, sat, lum, soft, invert, show }) if !l.premultiplied => {
                            u[112..116].copy_from_slice(&[1.0, if *invert { 1.0 } else { 0.0 }, *soft, 0.0]);
                            u[116..120].copy_from_slice(&[hue.0, hue.1, sat.0, sat.1]);
                            u[120..122].copy_from_slice(&[lum.0, lum.1]);
                            if *show {
                                u[104] = 2.0;
                            }
                        }
                        Some(crate::grade::Limit::Mask { show: true, .. }) if !l.premultiplied => {
                            u[112] = 3.0;
                            u[104] = 2.0;
                        }
                        _ => {}
                    }
                    match l.key {
                        Some(crate::sequence::Keyer::Chroma {
                            color,
                            similarity,
                            smoothness,
                            spill,
                            wrap,
                            clip_black,
                            clip_white,
                            view,
                        }) if !l.premultiplied => {
                            let c = rgb(color);
                            u[68..72].copy_from_slice(&[1.0, c[0], c[1], c[2]]);
                            u[72..76].copy_from_slice(&[similarity, smoothness, spill, 0.0]);
                            u[100..104].copy_from_slice(&[0.0, wrap, clip_black, clip_white]);
                            u[104] = match view {
                                crate::sequence::KeyView::Result => u[104],
                                crate::sequence::KeyView::Matte => 1.0,
                                crate::sequence::KeyView::Source => 3.0,
                            };
                        }
                        Some(crate::sequence::Keyer::Luma { low, high, softness }) if !l.premultiplied => {
                            u[68] = 2.0;
                            u[72..76].copy_from_slice(&[low, high, softness, 0.0]);
                        }
                        _ => {}
                    }
                    let tex = if matches!(l.pixels, Pixels::Backdrop) {
                        Tex::Backdrop
                    } else if self.fx_out[i].is_some() {
                        Tex::Fx(i)
                    } else {
                        Tex::Slot(i)
                    };
                    (u, tex, l.mask.map(|m| m.id), l.curves.filter(|_| !l.premultiplied).map(|c| c.id))
                })
                .collect()
        };
        if samples.len() < 2 {
            return self.draw(build(None));
        }
        let sets: Vec<Vec<Draw>> = samples.iter().map(|s| build(Some(s))).collect();
        self.draw_averaged(sets)
    }

    /// The 16-bit float texture motion blur's samples are summed in (made when first wanted).
    fn accum_texture(&mut self) -> wgpu::Texture {
        if self.accum.as_ref().is_none_or(|t| (t.width(), t.height()) != self.size) {
            self.accum = Some(self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("blur sum"),
                size: wgpu::Extent3d { width: self.size.0, height: self.size.1, depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba16Float,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            }));
        }
        self.accum.clone().unwrap_or_else(|| self.blank.clone())
    }

    /// `draws` added together into the 16-bit float accumulator (cleared first), each weighted as
    /// its uniforms say (a take's screen sampled across the shutter).
    fn sum_draws(&mut self, draws: &[Draw]) {
        let accum = self.accum_texture();
        let view = accum.create_view(&Default::default());
        let groups: Vec<wgpu::BindGroup> = draws
            .iter()
            .map(|(u, t, _, _)| {
                let tex = match t {
                    Tex::Screen => self.screen.as_ref().map_or(&self.blank, |(t, _)| t),
                    Tex::Wallpaper => self.wallpaper.as_ref().map_or(&self.blank, |(t, _)| t),
                    _ => &self.blank,
                };
                self.bind(u, tex, &self.blank, &self.blank, &self.blank)
            })
            .collect();
        let mut encoder = self.device.create_command_encoder(&Default::default());
        {
            let mut p = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("blur sum"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            p.set_pipeline(&self.pipeline_sum);
            for g in &groups {
                p.set_bind_group(0, g, &[]);
                p.draw(0..6, 0..1);
            }
        }
        self.queue.submit([encoder.finish()]);
    }

    /// Each set of draws as a frame of its own, the frames averaged in linear light into a 16-bit
    /// float texture (each added at 1/n there, so no rounding builds up and no banding shows), and
    /// that put through the one draw that presents or reads back. The pictures don't change
    /// between the sets, so their mip chains are made once.
    fn draw_averaged(&mut self, sets: Vec<Vec<Draw>>) -> Vec<u8> {
        let (ow, oh) = (self.size.0 as f32, self.size.1 as f32);
        let accum = self.accum_texture();
        let view = accum.create_view(&Default::default());
        // a frame not held in linear light is taken there to be summed, and back after
        let linear = self.linear;
        let n = sets.len().max(1);
        let kept = std::mem::replace(&mut self.keep, true);
        // the decoder's buffers the samples read stay held until the last of them is drawn
        #[cfg(any(target_os = "ios", target_os = "macos"))]
        let held = std::mem::take(&mut self.held);
        for (k, set) in sets.into_iter().enumerate() {
            // the sample, into our own texture and kept there
            self.mips.hold(k > 0);
            self.draw(set);
            let mut u = [0f32; U_LEN];
            u[0..4].copy_from_slice(&[ow, oh, 0.0, 0.0]);
            u[4..8].copy_from_slice(&[0.0, 0.0, ow, oh]);
            u[8..12].copy_from_slice(&[0.0, 0.0, 1.0, 1.0]);
            u[12..16].copy_from_slice(&[5.0, if linear { 0.0 } else { 1.0 }, 1.0 / n as f32, 0.0]);
            let group = self.bind(&u, &self.target, &self.blank, &self.blank, &self.blank);
            let mut encoder = self.device.create_command_encoder(&Default::default());
            {
                let mut p = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: None,
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: if k == 0 {
                                wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
                            } else {
                                wgpu::LoadOp::Load
                            },
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                p.set_pipeline(&self.pipeline_sum);
                p.set_bind_group(0, &group, &[]);
                p.draw(0..6, 0..1);
            }
            self.queue.submit([encoder.finish()]);
        }
        self.keep = kept;
        #[cfg(any(target_os = "ios", target_os = "macos"))]
        {
            self.held = held;
        }
        let mut u = [0f32; U_LEN];
        u[0..4].copy_from_slice(&[ow, oh, 0.0, 0.0]);
        u[4..8].copy_from_slice(&[0.0, 0.0, ow, oh]);
        u[8..12].copy_from_slice(&[0.0, 0.0, 1.0, 1.0]);
        u[12..16].copy_from_slice(&[5.0, if linear { 0.0 } else { 2.0 }, 1.0, 0.0]);
        self.mips.hold(true);
        let out = self.draw(vec![(u, Tex::Accum, None, None)]);
        self.mips.hold(false);
        out
    }

    /// macOS: frames go into an IOSurface from now on (see [`Compositor::surface_frame`]), not
    /// read back; for a BGRA compositor. False if it couldn't be made.
    #[cfg(target_os = "macos")]
    pub fn attach_surface(&mut self) -> bool {
        if !self.bgra || self.linear {
            return false;
        }
        self.surface = crate::surface::Target::new(&self.device, self.size);
        self.surface.is_some()
    }

    /// macOS: the last frame drawn into the IOSurface, ready for the window.
    #[cfg(target_os = "macos")]
    pub fn surface_frame(&self) -> Option<crate::surface::Frame> {
        self.surface.as_ref()?.frame()
    }

    /// iOS, macOS, Android: draws frames into `layer` (a `CAMetalLayer*`, or an `ANativeWindow*`
    /// on Android, the caller keeps alive and shows) and presents them there instead of reading
    /// them back; [`Compositor::layers`] then returns
    /// nothing. The layer's drawable is the compositor's size, in its format.
    ///
    /// # Safety
    /// `layer` must be a valid `CAMetalLayer` (`ANativeWindow`) for as long as this compositor
    /// draws into it.
    #[cfg(any(target_os = "ios", target_os = "macos", target_os = "android"))]
    pub unsafe fn attach_layer(&mut self, layer: *mut std::ffi::c_void) -> bool {
        if layer.is_null() {
            return false;
        }
        #[cfg(any(target_os = "ios", target_os = "macos"))]
        let target = wgpu::SurfaceTargetUnsafe::CoreAnimationLayer(layer);
        // Android: an `ANativeWindow*` (a SurfaceView's), the caller's reference
        #[cfg(target_os = "android")]
        let target = {
            use raw_window_handle::{AndroidDisplayHandle, AndroidNdkWindowHandle, RawDisplayHandle, RawWindowHandle};
            let Some(window) = std::ptr::NonNull::new(layer) else { return false };
            wgpu::SurfaceTargetUnsafe::RawHandle {
                raw_display_handle: Some(RawDisplayHandle::Android(AndroidDisplayHandle::new())),
                raw_window_handle: RawWindowHandle::AndroidNdk(AndroidNdkWindowHandle::new(window)),
            }
        };
        let surface = match unsafe { instance().create_surface_unsafe(target) } {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(%e, "the player's layer");
                return false;
            }
        };
        let Some(adapter) = ADAPTER.get() else { return false };
        let caps = surface.get_capabilities(adapter);
        if !caps.formats.contains(&self.out_format) {
            tracing::warn!(format = ?self.out_format, "the player's layer can't take the frames' format");
            return false;
        }
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format: self.out_format,
            width: self.size.0,
            height: self.size.1,
            present_mode: wgpu::PresentMode::Fifo,
            desired_maximum_frame_latency: 2,
            alpha_mode: if caps.alpha_modes.contains(&wgpu::CompositeAlphaMode::Opaque) {
                wgpu::CompositeAlphaMode::Opaque
            } else {
                caps.alpha_modes[0]
            },
            view_formats: vec![],
            color_space: wgpu::SurfaceColorSpace::Auto,
        };
        if !configure(&surface, &self.device, &config) {
            return false;
        }
        self.layer = Some(surface);
        self.layer_config = Some(config);
        true
    }

    /// iOS, macOS: back to reading frames back.
    #[cfg(any(target_os = "ios", target_os = "macos", target_os = "android"))]
    pub fn detach_layer(&mut self) {
        self.layer = None;
        self.layer_config = None;
    }

    /// Whether the last frame drawn for a layer (or Windows visual) couldn't be presented: the
    /// screen still shows the one before, so draw it again (after a moment, as with any frame
    /// the screen isn't ready for).
    pub fn missed(&self) -> bool {
        self.missed
    }

    /// iOS, macOS: whether frames are presented into a layer.
    #[cfg(any(target_os = "ios", target_os = "macos", target_os = "android"))]
    pub fn presents_into_layer(&self) -> bool {
        self.layer.is_some()
    }

    /// Windows: frames are presented into `visual` (an `IDCompositionVisual*`, kept alive by the
    /// caller while this lives) from now on, not read back; for a BGRA compositor. False if the
    /// surface couldn't be made (the frames are read back as before).
    #[cfg(windows)]
    pub fn attach_visual(&mut self, visual: *mut std::ffi::c_void) -> bool {
        if !self.bgra_out || self.linear || visual.is_null() {
            return false;
        }
        let surface =
            match unsafe { instance().create_surface_unsafe(wgpu::SurfaceTargetUnsafe::CompositionVisual(visual)) } {
                Ok(s) => s,
                Err(e) => {
                    tracing::warn!(%e, "the player's composition surface");
                    return false;
                }
            };
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format: wgpu::TextureFormat::Bgra8Unorm,
            width: self.size.0,
            height: self.size.1,
            // the player paces itself; a frame never waits for the screen
            present_mode: wgpu::PresentMode::Immediate,
            desired_maximum_frame_latency: 1,
            alpha_mode: wgpu::CompositeAlphaMode::Opaque,
            view_formats: vec![],
            color_space: wgpu::SurfaceColorSpace::Auto,
        };
        let Some(adapter) = ADAPTER.get() else { return false };
        let caps = surface.get_capabilities(adapter);
        let config = wgpu::SurfaceConfiguration {
            present_mode: if caps.present_modes.contains(&config.present_mode) {
                config.present_mode
            } else {
                wgpu::PresentMode::Fifo
            },
            alpha_mode: if caps.alpha_modes.contains(&config.alpha_mode) {
                config.alpha_mode
            } else {
                caps.alpha_modes[0]
            },
            ..config
        };
        if !configure(&surface, &self.device, &config) {
            return false;
        }
        tracing::info!(size = ?self.size, mode = ?config.present_mode, "the Editor's frames are presented under the UI");
        self.visual = Some(surface);
        self.visual_config = Some(config);
        VISUAL_CHANGED.store(true, std::sync::atomic::Ordering::Release);
        true
    }

    /// Windows: whether frames go to a visual.
    #[cfg(windows)]
    pub fn presents(&self) -> bool {
        self.visual.is_some()
    }

    /// Draws, then reads the frame back: RGBA (BGRA for a BGRA compositor), top row first;
    /// nothing when it draws into an IOSurface.
    /// A draw's bind group: its uniforms, its picture, what's under it, its mask.
    fn bind(
        &self,
        u: &[f32; U_LEN],
        tex: &wgpu::Texture,
        back: &wgpu::Texture,
        mask: &wgpu::Texture,
        curves: &wgpu::Texture,
    ) -> wgpu::BindGroup {
        let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: (u.len() * 4) as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let bytes: Vec<u8> = u.iter().flat_map(|v| v.to_le_bytes()).collect();
        self.queue.write_buffer(&buffer, 0, &bytes);
        let (tv, bv, mv, cv) = (
            tex.create_view(&Default::default()),
            back.create_view(&Default::default()),
            mask.create_view(&Default::default()),
            curves.create_view(&Default::default()),
        );
        self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: buffer.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&tv) },
                wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::Sampler(&self.sampler) },
                wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::TextureView(&bv) },
                wgpu::BindGroupEntry { binding: 4, resource: wgpu::BindingResource::TextureView(&mv) },
                wgpu::BindGroupEntry { binding: 5, resource: wgpu::BindingResource::TextureView(&cv) },
            ],
        })
    }

    fn draw(&mut self, draws: Vec<Draw>) -> Vec<u8> {
        // scopes or false colour on: the frame is drawn into our own texture (Windows: read back,
        // not presented into the window's visual), where they can read it
        #[cfg(windows)]
        let tapped = self.scopes.as_ref().is_some_and(|t| t.active());
        // a layer's drawable, when frames are presented into one
        #[cfg(any(target_os = "ios", target_os = "macos", target_os = "android"))]
        let drawable = match (&self.layer, &self.layer_config) {
            (Some(s), Some(c)) if !self.keep => acquire(s, &self.device, c),
            _ => None,
        };
        #[cfg(any(target_os = "ios", target_os = "macos", target_os = "android"))]
        {
            self.missed = !self.keep && self.layer.is_some() && drawable.is_none();
        }
        #[cfg(target_os = "macos")]
        let view = match (&drawable, &self.surface) {
            (Some(d), _) => d.texture.create_view(&Default::default()),
            (None, Some(s)) if !self.keep => s.texture.create_view(&Default::default()),
            (None, _) => self.target.create_view(&Default::default()),
        };
        #[cfg(any(target_os = "ios", target_os = "android"))]
        let view = match &drawable {
            Some(d) => d.texture.create_view(&Default::default()),
            None => self.target.create_view(&Default::default()),
        };
        #[cfg(windows)]
        let presented = match (&self.visual, &self.visual_config) {
            (Some(s), Some(c)) if !self.keep && !tapped => acquire(s, &self.device, c),
            _ => None,
        };
        #[cfg(windows)]
        {
            self.missed = !self.keep && !tapped && self.visual.is_some() && presented.is_none();
        }
        #[cfg(windows)]
        let view = match &presented {
            Some(frame) => frame.texture.create_view(&Default::default()),
            None => self.target.create_view(&Default::default()),
        };
        #[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "android", windows)))]
        let view = self.target.create_view(&Default::default());
        let mut encoder = self.device.create_command_encoder(&Default::default());
        // pictures drawn at under half their size are sampled from a mip chain made now, so a big
        // picture in a small box doesn't shimmer
        let mut chained: Vec<Option<wgpu::Texture>> = vec![None; draws.len()];
        if crate::mip::enabled() {
            for (n, (u, t, _, _)) in draws.iter().enumerate() {
                let (src, key) = match t {
                    Tex::Slot(i) => (self.slots.get(*i).map(|s| &s.0), *i),
                    Tex::Fx(i) => (self.fx_out.get(*i).and_then(Option::as_ref), (1 << 20) + *i),
                    _ => continue,
                };
                let Some(src) = src else { continue };
                // picture layers without hidden areas (those measure their cells in the picture)
                if !(u[12] > 1.5 && u[12] < 3.5) || u[40] > 0.5 || src.width() < 4 || src.height() < 4 {
                    continue;
                }
                let (sw, sh) = (u[10].abs() * src.width() as f32, u[11].abs() * src.height() as f32);
                if sw < 1.0 || sh < 1.0 {
                    continue;
                }
                let ratio = (u[6] / sw).min(u[7] / sh);
                if let Some(levels) = crate::mip::levels_for(ratio) {
                    chained[n] = self.mips.chain(&self.device, &mut encoder, key, src, levels);
                }
            }
        }
        self.mips.end_frame();
        // a layer with a blend mode reads what's under it: the frame is drawn apart (`work`),
        // copied before each such layer (`back`), then put on the target
        // (a chroma key's light wrap reads what's under it too)
        let blends = draws.iter().any(|(u, t, _, _)| u[64] > 0.5 || u[101] > 0.0 || matches!(t, Tex::Backdrop));
        if blends && self.work.as_ref().is_none_or(|(w, _)| (w.width(), w.height()) != self.size) {
            let make = || {
                self.device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("blend"),
                    size: wgpu::Extent3d { width: self.size.0, height: self.size.1, depth_or_array_layers: 1 },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: self.target.format(),
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                        | wgpu::TextureUsages::COPY_SRC
                        | wgpu::TextureUsages::COPY_DST
                        | wgpu::TextureUsages::TEXTURE_BINDING,
                    view_formats: &[],
                })
            };
            self.work = Some((make(), make()));
        }
        let back = self.work.as_ref().filter(|_| blends).map_or(&self.blank, |(_, b)| b).clone();
        // (an adjustment layer's group is made as it's drawn: its picture is what's under it)
        let groups: Vec<Option<(wgpu::BindGroup, bool)>> = draws
            .iter()
            .enumerate()
            .map(|(n, (u, t, m, cv))| {
                let tex = match t {
                    Tex::Sprite(s) => &self.sprites[s].0,
                    Tex::Screen => self.screen.as_ref().map_or(&self.blank, |(t, _)| t),
                    Tex::Wallpaper => self.wallpaper.as_ref().map_or(&self.blank, |(t, _)| t),
                    Tex::Slot(i) => self.slots.get(*i).map_or(&self.blank, |(t, _)| t),
                    Tex::Fx(i) => self.fx_out.get(*i).and_then(Option::as_ref).unwrap_or(&self.blank),
                    Tex::Accum => self.accum.as_ref().unwrap_or(&self.blank),
                    Tex::Backdrop => return None,
                };
                let tex = chained[n].as_ref().unwrap_or(tex);
                let mask = m.and_then(|id| self.mask_tex.get(&id)).unwrap_or(&self.blank);
                let curves = cv.and_then(|id| self.curve_tex.get(&id)).unwrap_or(&self.blank);
                let blended = u[64] > 0.5 || u[101] > 0.0;
                Some((self.bind(u, tex, if blended { &back } else { &self.blank }, mask, curves), blended))
            })
            .collect();
        let clear = if self.transparent { wgpu::Color::TRANSPARENT } else { wgpu::Color::BLACK };
        let pass =
            |encoder: &'_ mut wgpu::CommandEncoder, view: &wgpu::TextureView, load: wgpu::LoadOp<wgpu::Color>| {
                encoder
                    .begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: None,
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                            view,
                            depth_slice: None,
                            resolve_target: None,
                            ops: wgpu::Operations { load, store: wgpu::StoreOp::Store },
                        })],
                        depth_stencil_attachment: None,
                        timestamp_writes: None,
                        occlusion_query_set: None,
                        multiview_mask: None,
                    })
                    .forget_lifetime()
            };
        match self.work.clone().filter(|_| blends) {
            None => {
                let mut p = pass(&mut encoder, &view, wgpu::LoadOp::Clear(clear));
                p.set_pipeline(&self.pipeline);
                for (g, _) in groups.iter().flatten() {
                    p.set_bind_group(0, g, &[]);
                    p.draw(0..6, 0..1);
                }
            }
            Some((work, back)) => {
                let wv = work.create_view(&Default::default());
                let extent = wgpu::Extent3d { width: self.size.0, height: self.size.1, depth_or_array_layers: 1 };
                let mut load = wgpu::LoadOp::Clear(clear);
                let mut at = 0;
                while at < groups.len() {
                    let apart = groups[at].as_ref().is_none_or(|(_, blended)| *blended);
                    if apart {
                        // what's drawn so far, for the layer to read
                        if matches!(load, wgpu::LoadOp::Clear(_)) {
                            drop(pass(&mut encoder, &wv, load));
                            load = wgpu::LoadOp::Load;
                        }
                        encoder.copy_texture_to_texture(work.as_image_copy(), back.as_image_copy(), extent);
                        let (u, _, m, cv) = &draws[at];
                        let made;
                        let group = match &groups[at] {
                            Some((g, _)) => g,
                            None => {
                                // an adjustment layer: its effects on what's under it, then that
                                // drawn over it (the work so far submitted first, so they see it)
                                let mut picture = back.clone();
                                if let Some((effects, time)) = self.adjust.get(at).cloned().flatten() {
                                    let done = std::mem::replace(
                                        &mut encoder,
                                        self.device.create_command_encoder(&Default::default()),
                                    );
                                    self.queue.submit([done.finish()]);
                                    let fx =
                                        self.fx.get_or_insert_with(|| crate::fx::Fx::new(&self.device, &self.queue));
                                    if let Some(out) = fx.run(&back, self.size, &effects, time, 10_000 + at) {
                                        picture = out;
                                    }
                                }
                                let mask = m.and_then(|id| self.mask_tex.get(&id)).unwrap_or(&self.blank);
                                let curves = cv.and_then(|id| self.curve_tex.get(&id)).unwrap_or(&self.blank);
                                made = self.bind(u, &picture, &back, mask, curves);
                                &made
                            }
                        };
                        let mut p = pass(&mut encoder, &wv, load);
                        p.set_pipeline(if u[64] > 0.5 { &self.pipeline_replace } else { &self.pipeline });
                        p.set_bind_group(0, group, &[]);
                        p.draw(0..6, 0..1);
                        at += 1;
                        continue;
                    }
                    // the layers up to the next one drawn apart, laid over
                    let mut p = pass(&mut encoder, &wv, load);
                    load = wgpu::LoadOp::Load;
                    p.set_pipeline(&self.pipeline);
                    while let Some(Some((g, false))) = groups.get(at) {
                        p.set_bind_group(0, g, &[]);
                        p.draw(0..6, 0..1);
                        at += 1;
                    }
                }
                // the finished frame copied on to the target
                let mut u = [0f32; U_LEN];
                let (ow, oh) = (self.size.0 as f32, self.size.1 as f32);
                u[0..4].copy_from_slice(&[ow, oh, 0.0, 0.0]);
                u[4..8].copy_from_slice(&[0.0, 0.0, ow, oh]);
                u[8..12].copy_from_slice(&[0.0, 0.0, 1.0, 1.0]);
                u[12..16].copy_from_slice(&[5.0, 0.0, 1.0, 0.0]);
                let copy = self.bind(&u, &work, &self.blank, &self.blank, &self.blank);
                let mut p = pass(&mut encoder, &view, wgpu::LoadOp::Clear(clear));
                p.set_pipeline(&self.pipeline_replace);
                p.set_bind_group(0, &copy, &[]);
                p.draw(0..6, 0..1);
            }
        }
        // (a frame drawn into a layer's or visual's texture is theirs: no scopes)
        #[allow(unused_mut)]
        let mut direct = self.keep;
        #[cfg(any(target_os = "ios", target_os = "macos", target_os = "android"))]
        {
            direct |= drawable.is_some();
        }
        #[cfg(windows)]
        {
            direct |= presented.is_some();
        }
        let scoped = !direct && self.scope_encode(&mut encoder);
        #[cfg(any(target_os = "ios", target_os = "macos", target_os = "android"))]
        if let Some(d) = drawable {
            self.queue.submit([encoder.finish()]);
            self.queue.present(d);
            #[cfg(any(target_os = "ios", target_os = "macos"))]
            self.release_held();
            return Vec::new();
        }
        // kept on the GPU for the caller (its next submission sees it); a decoder's buffers
        // drawn go back to it once the GPU is done, as above
        if self.keep {
            self.queue.submit([encoder.finish()]);
            #[cfg(any(target_os = "ios", target_os = "macos"))]
            self.release_held();
            return Vec::new();
        }
        #[cfg(target_os = "macos")]
        if self.surface.is_some() {
            // the IOSurface is complete once the GPU is done
            self.queue.submit([encoder.finish()]);
            let _ = self.device.poll(wgpu::PollType::wait_indefinitely());
            if scoped {
                self.scope_collect();
            }
            return Vec::new();
        }
        #[cfg(windows)]
        if let Some(frame) = presented {
            self.queue.submit([encoder.finish()]);
            self.queue.present(frame);
            return Vec::new();
        }
        // a layer or visual that gave no texture: nothing shown and nothing read back (frames for
        // it are presented, never returned); the caller draws it again (`missed`)
        if self.missed {
            return Vec::new();
        }
        let row = padded_row(self.size.0);
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &self.target,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &self.readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(row),
                    rows_per_image: Some(self.size.1),
                },
            },
            wgpu::Extent3d { width: self.size.0, height: self.size.1, depth_or_array_layers: 1 },
        );
        self.queue.submit([encoder.finish()]);
        let slice = self.readback.slice(..);
        slice.map_async(wgpu::MapMode::Read, |_| {});
        let _ = self.device.poll(wgpu::PollType::wait_indefinitely());
        if scoped && let Some(tap) = self.scopes.as_mut() {
            tap.collect(&self.device);
        }
        let mut out = Vec::with_capacity((self.size.0 * self.size.1 * 4) as usize);
        {
            let Ok(data) = slice.get_mapped_range() else { return out };
            for y in 0..self.size.1 as usize {
                let start = y * row as usize;
                out.extend_from_slice(&data[start..start + self.size.0 as usize * 4]);
            }
            if self.swap {
                for px in out.as_chunks_mut::<4>().0 {
                    px.swap(0, 2);
                }
            }
        }
        self.readback.unmap();
        out
    }
}

/// Configures `surface`, false when it can't be now (the GPU too busy to wait for, a layer
/// gone): an error caught here, not wgpu's panic.
#[cfg(any(target_os = "ios", target_os = "macos", target_os = "android", windows))]
fn configure(surface: &wgpu::Surface<'static>, device: &wgpu::Device, config: &wgpu::SurfaceConfiguration) -> bool {
    // a GPU busy with other work (an export drawing) can time out the wait a configure makes:
    // what's queued is let finish, and it's tried again, a little longer each time
    const PAUSES_MS: [u64; 5] = [10, 25, 50, 100, 200];
    let mut last = None;
    for attempt in 0..=PAUSES_MS.len() {
        let validation = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let internal = device.push_error_scope(wgpu::ErrorFilter::Internal);
        surface.configure(device, config);
        let errors = (pollster::block_on(internal.pop()), pollster::block_on(validation.pop()));
        match errors {
            (None, None) => return true,
            (Some(e), _) | (None, Some(e)) => last = Some(e),
        }
        if let Some(&ms) = PAUSES_MS.get(attempt) {
            let pause = std::time::Duration::from_millis(ms);
            let _ = device.poll(wgpu::PollType::Wait { submission_index: None, timeout: Some(pause) });
            std::thread::sleep(pause);
        }
    }
    if let Some(e) = last {
        tracing::warn!(%e, "the player's surface couldn't be configured (tried {} times)", PAUSES_MS.len() + 1);
    }
    false
}

/// A texture to draw a frame into from a layer's or visual's surface. A frame mustn't be lost
/// quietly: the screen would keep the one before (as when a clip's first effect is added, its
/// passes built while the layer waits). So it asks again after a timeout, and reconfigures and
/// asks again when the surface is outdated; `None` only when there's still none.
#[cfg(any(target_os = "ios", target_os = "macos", target_os = "android", windows))]
fn acquire(
    surface: &wgpu::Surface<'static>,
    device: &wgpu::Device,
    config: &wgpu::SurfaceConfiguration,
) -> Option<wgpu::SurfaceTexture> {
    use wgpu::CurrentSurfaceTexture as C;
    for _ in 0..3 {
        match surface.get_current_texture() {
            C::Success(t) => return Some(t),
            C::Suboptimal(t) => return Some(t),
            C::Timeout => continue,
            C::Outdated => {
                if !configure(surface, device, config) {
                    return None;
                }
            }
            other => {
                tracing::warn!(?other, "no texture to present the frame into");
                return None;
            }
        }
    }
    tracing::warn!("no texture to present the frame into after three tries");
    None
}

/// Rows in a buffer copy are padded to 256 bytes.
fn padded_row(width: u32) -> u32 {
    (width * 4).div_ceil(256) * 256
}

#[cfg(test)]
mod tests {
    use super::*;

    fn px(img: &[u8], w: u32, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * w + x) * 4) as usize;
        [img[i], img[i + 1], img[i + 2], img[i + 3]]
    }

    fn zoomed_frame() -> Frame<'static> {
        Frame {
            screen: &[],
            screen_size: (160, 100),
            view: View::WHOLE,
            pointer: None,
            pointer_px: 24.0,
            pointer_style: 0,
            click_style: 0,
            clicks: Vec::new(),
            masks: Vec::new(),
            sharpen: 0.0,
        }
    }

    #[test]
    fn frames_are_composited_the_same_every_time() {
        // framed: a backdrop and space around the screen
        let look = Look { backdrop: 0, padding: 0.07, ..Look::default() };
        let Ok(mut c) = Compositor::new((640, 360), look) else {
            eprintln!("no GPU here; skipping");
            return;
        };
        // a mid-grey screen
        let screen = vec![128u8; 160 * 100 * 4];
        let frame = Frame {
            screen: &screen,
            screen_size: (160, 100),
            view: View::WHOLE,
            pointer: Some(PointerDraw { x: 0.5, y: 0.5, shape: 0, opacity: 1.0, tilt: 0.0 }),
            pointer_px: 24.0,
            pointer_style: 0,
            click_style: 2,
            clicks: vec![(0.25, 0.25, 0.3)],
            masks: Vec::new(),
            sharpen: 0.0,
        };
        let a = c.render(&frame);
        let b = c.render(&frame);
        assert_eq!(a, b, "deterministic");
        // the corner is the backdrop's first colour, the screen is grey, the pointer is drawn
        let corner = px(&a, 640, 1, 1);
        assert!((corner[0] as i32 - 0x1E).abs() < 12 && (corner[2] as i32 - 0x4B).abs() < 12, "{corner:?}");
        let bx = c.screen_box(1.6);
        let grey = px(&a, 640, (bx.0 + bx.2 * 0.8) as u32, (bx.1 + bx.3 * 0.8) as u32);
        assert!(grey[..3].iter().all(|&v| (v as i32 - 128).abs() < 3), "{grey:?}");
        let tip = (bx.0 + bx.2 * 0.5, bx.1 + bx.3 * 0.5);
        let body = px(&a, 640, (tip.0 + 4.0) as u32, (tip.1 + 9.0) as u32);
        assert!(body[0] > 230 && body[1] > 230, "a white pointer body: {body:?}");
        // zoomed twice, the grey fills the box and the pointer grows
        let zoomed =
            c.render(&Frame { view: View { scale: 2.0, x: 0.5, y: 0.5 }, sharpen: 0.6, clicks: Vec::new(), ..frame });
        assert_ne!(zoomed, a);
        // a hidden area: a gradient screen becomes flat blocks there, and stays itself elsewhere
        let ramp: Vec<u8> = (0..160 * 100)
            .flat_map(|i| {
                let x = (i % 160) as u8;
                [x, x, x, 255]
            })
            .collect();
        let plain = Frame { screen: &ramp, pointer: None, clicks: Vec::new(), masks: Vec::new(), ..zoomed_frame() };
        let hidden = Frame {
            screen: &ramp,
            pointer: None,
            clicks: Vec::new(),
            masks: vec![(0.0, 0.0, 0.5, 1.0)],
            ..zoomed_frame()
        };
        let (p, h) = (c.render(&plain), c.render(&hidden));
        let at = |img: &[u8], fx: f32| px(img, 640, (bx.0 + bx.2 * fx) as u32, (bx.1 + bx.3 * 0.5) as u32)[0];
        assert_eq!(at(&p, 0.8), at(&h, 0.8), "outside the area: unchanged");
        // texels 16.4 and 17.6 of 160: one block of four
        assert_ne!(at(&p, 0.1025), at(&p, 0.11), "a ramp moves pixel to pixel");
        assert_eq!(at(&h, 0.1025), at(&h, 0.11), "inside: one block");
    }
}
