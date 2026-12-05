// An export's last pass: the renderer's frame (premultiplied R'G'B'A, 16-bit float or 8-bit)
// placed into the output picture, then written as an encoder takes it: Y'CbCr with the export's
// matrix and range at its precision (chroma subsampled with left-sited horizontal filtering,
// centred vertically), alpha, or R'G'B'A. 8-bit codes are dithered with an ordered 8×8 pattern
// (the same every frame, so still areas stay still).
//
// A frame drawn at another size is scaled first (`fs_scale`, below, one axis a pass): Lanczos in
// linear light on premultiplied colour at 16-bit float, the kernel widened by the step when
// shrinking so it antialiases, its overshoot held to what the nearest samples span.

struct Params {
    // Y', Cb', Cr' from R'G'B' (rows of the matrix)
    ry: vec4<f32>,
    rcb: vec4<f32>,
    rcr: vec4<f32>,
    // code = off + scale × value: (Y off, Y scale, C off, C scale)
    code: vec4<f32>,
    // (largest code, multiplier into the container's high bits, dither in codes, largest alpha code)
    limits: vec4<f32>,
    // where the frame lands in the output's luma pixels: (x, y, w, h)
    place: vec4<f32>,
    // (chroma subsampling across, down, straight alpha 1/0, keep alpha 1/0)
    sub: vec4<f32>,
    // premultiplied R'G'B'A where the frame doesn't reach
    border: vec4<f32>,
};

@group(0) @binding(0) var<uniform> p: Params;
@group(0) @binding(1) var frame: texture_2d<f32>;
@group(0) @binding(2) var smp: sampler;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
};

@vertex
fn vs(@builtin(vertex_index) i: u32) -> VsOut {
    let xy = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    var o: VsOut;
    o.pos = vec4<f32>(xy * 2.0 - 1.0, 0.0, 1.0);
    return o;
}

// The frame's premultiplied colour at output luma position `at` (pixel units). The frame is at
// the size it's drawn at (scaled by `fs_scale` when it wasn't), so this lands on its samples.
fn rgba_at(at: vec2<f32>) -> vec4<f32> {
    let q = (at - p.place.xy) / p.place.zw;
    if q.x < 0.0 || q.y < 0.0 || q.x > 1.0 || q.y > 1.0 {
        return p.border;
    }
    return textureSampleLevel(frame, smp, q, 0.0);
}

// The colour channels as written: premultiplied over black for opaque outputs, straight where
// the output keeps alpha that way.
fn colour(c: vec4<f32>) -> vec3<f32> {
    if p.sub.z > 0.5 && p.sub.w > 0.5 {
        if c.a <= 0.0 {
            return vec3<f32>(0.0);
        }
        return clamp(c.rgb / c.a, vec3<f32>(0.0), vec3<f32>(1.0));
    }
    return clamp(c.rgb, vec3<f32>(0.0), vec3<f32>(1.0));
}

// An 8×8 ordered dither threshold, -0.5 to 0.5.
fn bayer(xy: vec2<u32>) -> f32 {
    var v = 0u;
    for (var k = 0u; k < 3u; k++) {
        let x = (xy.x >> k) & 1u;
        let y = (xy.y >> k) & 1u;
        v |= (((x ^ y) << 1u) | y) << (2u * (2u - k));
    }
    return (f32(v) + 0.5) / 64.0 - 0.5;
}

fn quantise(v: f32, xy: vec2<u32>) -> u32 {
    let d = bayer(xy) * p.limits.z;
    let c = clamp(floor(v + d + 0.5), 0.0, p.limits.x);
    return u32(c * p.limits.y);
}

fn luma_code(rgb: vec3<f32>) -> f32 {
    return p.code.x + p.code.y * dot(p.ry.xyz, rgb);
}

fn chroma_codes(rgb: vec3<f32>) -> vec2<f32> {
    return vec2<f32>(p.code.z) + p.code.w * vec2<f32>(dot(p.rcb.xyz, rgb), dot(p.rcr.xyz, rgb));
}

fn alpha_code(a: f32) -> u32 {
    return u32(clamp(floor(a * p.limits.w + 0.5), 0.0, p.limits.w));
}

@fragment
fn fs_luma(in: VsOut) -> @location(0) vec4<u32> {
    let xy = vec2<u32>(in.pos.xy);
    let y = luma_code(colour(rgba_at(in.pos.xy)));
    return vec4<u32>(quantise(y, xy), 0u, 0u, 1u);
}

@fragment
fn fs_alpha(in: VsOut) -> @location(0) vec4<u32> {
    let a = rgba_at(in.pos.xy).a;
    return vec4<u32>(alpha_code(a), 0u, 0u, 1u);
}

@fragment
fn fs_chroma(in: VsOut) -> @location(0) vec4<u32> {
    let c = chroma_at(in.pos.xy);
    return vec4<u32>(c.x, c.y, 0u, 1u);
}

// The chroma sample at chroma position `pos`: Cb and Cr codes.
fn chroma_at(pos: vec2<f32>) -> vec2<u32> {
    let cxy = vec2<u32>(pos);
    let sx = p.sub.x;
    let sy = p.sub.y;
    // the luma sample this chroma sample sits on (left-sited across, centred down)
    let lx = floor(pos.x) * sx + 0.5;
    let ly = floor(pos.y) * sy + 0.5 * sy;
    var acc = vec4<f32>(0.0);
    if sx > 1.5 {
        let w = vec3<f32>(0.25, 0.5, 0.25);
        for (var i = 0; i < 3; i++) {
            let x = max(lx + f32(i - 1), 0.5);
            if sy > 1.5 {
                acc += w[i] * 0.5 * (rgba_at(vec2<f32>(x, ly - 0.5)) + rgba_at(vec2<f32>(x, ly + 0.5)));
            } else {
                acc += w[i] * rgba_at(vec2<f32>(x, ly));
            }
        }
    } else {
        acc = rgba_at(vec2<f32>(lx, ly));
    }
    let c = chroma_codes(colour(acc));
    return vec2<u32>(quantise(c.x, cxy), quantise(c.y, cxy + vec2<u32>(3u, 5u)));
}

// Y' and Cb, Cr as normalised samples, for planes that are only seen through unorm views (a
// shared NV12 or P010 texture's): the container's code over its largest (`limits.w`), which a
// unorm target stores back as that very code.
@fragment
fn fs_luma_unorm(in: VsOut) -> @location(0) vec4<f32> {
    let xy = vec2<u32>(in.pos.xy);
    let y = luma_code(colour(rgba_at(in.pos.xy)));
    return vec4<f32>(f32(quantise(y, xy)) / p.limits.w, 0.0, 0.0, 1.0);
}

@fragment
fn fs_chroma_unorm(in: VsOut) -> @location(0) vec4<f32> {
    let c = chroma_at(in.pos.xy);
    return vec4<f32>(f32(c.x) / p.limits.w, f32(c.y) / p.limits.w, 0.0, 1.0);
}

// A, Y', Cb, Cr at full size in one plane.
@fragment
fn fs_aycc(in: VsOut) -> @location(0) vec4<u32> {
    let xy = vec2<u32>(in.pos.xy);
    let c = rgba_at(in.pos.xy);
    let rgb = colour(c);
    let ch = chroma_codes(rgb);
    var a = p.limits.w;
    if p.sub.w > 0.5 {
        a = f32(alpha_code(c.a));
    }
    return vec4<u32>(u32(a), quantise(luma_code(rgb), xy), quantise(ch.x, xy), quantise(ch.y, xy));
}

// R'G'B'A as integers (`limits.x` the largest code; alpha full when it isn't kept).
@fragment
fn fs_rgba_uint(in: VsOut) -> @location(0) vec4<u32> {
    let xy = vec2<u32>(in.pos.xy);
    let c = rgba_at(in.pos.xy);
    let rgb = colour(c) * p.limits.x;
    var a = p.limits.w;
    if p.sub.w > 0.5 {
        a = f32(alpha_code(c.a));
    }
    return vec4<u32>(quantise(rgb.r, xy), quantise(rgb.g, xy + vec2<u32>(2u, 1u)), quantise(rgb.b, xy + vec2<u32>(1u, 3u)), u32(a));
}

// R'G'B'A as 8-bit unorm (BGRA targets swap by their format), dithered.
@fragment
fn fs_rgba_unorm(in: VsOut) -> @location(0) vec4<f32> {
    let xy = vec2<u32>(in.pos.xy);
    let c = rgba_at(in.pos.xy);
    var rgb = colour(c);
    let d = bayer(xy) * p.limits.z / 255.0;
    rgb = clamp(floor((rgb + vec3<f32>(d)) * 255.0 + 0.5) / 255.0, vec3<f32>(0.0), vec3<f32>(1.0));
    var a = 1.0;
    if p.sub.w > 0.5 {
        a = c.a;
        if p.sub.z < 0.5 {
            // premultiplied: the colour can't exceed the alpha
            rgb = min(rgb, vec3<f32>(a));
        }
    }
    return vec4<f32>(rgb, a);
}

// ---------------------------------------------------------------------------------------------
// The scaler: one axis of a resize, ahead of the passes above.

struct Scale {
    // (source w, h, destination w, h)
    size: vec4<f32>,
    // (axis: 0 across, 1 down; input canvas-encoded 1/0; output canvas-encoded 1/0; lobes)
    mode: vec4<f32>,
    // (how much of the overshoot past the nearest samples is taken off, 0 to 1; 0, 0, 0)
    ring: vec4<f32>,
};

@group(0) @binding(3) var<uniform> sc: Scale;
@group(0) @binding(4) var scale_in: texture_2d<f32>;

// The canvas's transfer: the sRGB curve.
fn srgb_decode(c: vec3<f32>) -> vec3<f32> {
    let a = max(c, vec3<f32>(0.0));
    return select(pow((a + 0.055) / 1.055, vec3<f32>(2.4)), a / 12.92, a <= vec3<f32>(0.04045));
}

fn srgb_encode(c: vec3<f32>) -> vec3<f32> {
    let a = max(c, vec3<f32>(0.0));
    return select(1.055 * pow(a, vec3<f32>(1.0 / 2.4)) - 0.055, a * 12.92, a <= vec3<f32>(0.0031308));
}

// Premultiplied R'G'B'A to premultiplied linear RGBA, and back.
fn to_linear(c: vec4<f32>) -> vec4<f32> {
    if c.a <= 0.0 {
        return vec4<f32>(0.0);
    }
    return vec4<f32>(srgb_decode(c.rgb / c.a) * c.a, c.a);
}

fn from_linear(c: vec4<f32>) -> vec4<f32> {
    if c.a <= 0.0 {
        return vec4<f32>(0.0);
    }
    return vec4<f32>(srgb_encode(c.rgb / c.a) * c.a, c.a);
}

@fragment
fn fs_scale(in: VsOut) -> @location(0) vec4<f32> {
    let down = sc.mode.x > 0.5;
    let src_len = select(sc.size.x, sc.size.y, down);
    let dst_len = select(sc.size.z, sc.size.w, down);
    let k = src_len / dst_len;
    // shrinking: the kernel widens with the step, so every source sample counts once
    let s = max(k, 1.0);
    let lobes = sc.mode.w;
    let centre = select(in.pos.x, in.pos.y, down) * k;
    let first = i32(floor(centre - lobes * s));
    let last = i32(ceil(centre + lobes * s));
    let n = i32(src_len);
    let other = i32(select(in.pos.y, in.pos.x, down));
    var sum = vec4<f32>(0.0);
    var weights = 0.0;
    // what the samples under the kernel's middle lobe span
    var lo = vec4<f32>(1e30);
    var hi = vec4<f32>(-1e30);
    // the kernel sinc(x)·sinc(x / lobes), its two sines stepped from tap to tap by rotation
    let pi = 3.14159265358979;
    let step = 1.0 / s;
    let x0 = (f32(first) + 0.5 - centre) * step;
    var a = vec2<f32>(sin(pi * x0), cos(pi * x0));
    var b = vec2<f32>(sin(pi * x0 / lobes), cos(pi * x0 / lobes));
    let da = vec2<f32>(sin(pi * step), cos(pi * step));
    let db = vec2<f32>(sin(pi * step / lobes), cos(pi * step / lobes));
    // the taps under the middle lobe (|x| < 1)
    let m0 = i32(ceil(centre - s - 0.5));
    let m1 = i32(floor(centre + s - 0.5));
    let decode = sc.mode.y > 0.5;
    for (var i = first; i <= last; i++) {
        let x = x0 + f32(i - first) * step;
        let w = select(a.x * b.x * lobes / (pi * pi * max(x * x, 1e-8)), 1.0, abs(x) < 1e-4) * f32(abs(x) < lobes);
        a = vec2<f32>(a.x * da.y + a.y * da.x, a.y * da.y - a.x * da.x);
        b = vec2<f32>(b.x * db.y + b.y * db.x, b.y * db.y - b.x * db.x);
        let j = clamp(i, 0, n - 1);
        var v = textureLoad(scale_in, select(vec2<i32>(j, other), vec2<i32>(other, j), down), 0);
        if decode {
            v = to_linear(v);
        }
        sum += v * w;
        weights += w;
        let mid = i >= m0 && i <= m1;
        lo = select(lo, min(lo, v), mid);
        hi = select(hi, max(hi, v), mid);
    }
    var c = sum / max(weights, 1e-6);
    c = mix(c, clamp(c, lo, hi), sc.ring.x);
    if sc.mode.z < 0.5 {
        // between the axes: kept as it is, below zero too, so the second axis sees what the
        // first made
        return c;
    }
    // premultiplied: no colour past its alpha, none below zero
    c.a = clamp(c.a, 0.0, 1.0);
    c = vec4<f32>(clamp(c.rgb, vec3<f32>(0.0), vec3<f32>(c.a)), c.a);
    return from_linear(c);
}
