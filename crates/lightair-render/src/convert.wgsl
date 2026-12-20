// Decoded pictures to RGBA on the GPU (convert.rs).
//
// `convert`: Y'CbCr (or RGB) samples read exactly (integer textures, `textureLoad`), chroma
// upsampled bilinearly at its siting, range and matrix applied, turned and mirrored; then either
// written as it is for the canvas (straight alpha) or in linear light, premultiplied, for
// `resample`. HDR (PQ, HLG) is tone-mapped onto the SDR canvas.
//
// `resample`: one axis of a Lanczos-3 resize in linear light on premultiplied RGBA (16-bit
// float); the last pass un-premultiplies and encodes for the canvas.

struct Params {
    // Y'CbCr (Y' 0..1, Cb and Cr -0.5..0.5) to R'G'B', by rows
    m0: vec4<f32>,
    m1: vec4<f32>,
    m2: vec4<f32>,
    // code values to normalised ones: (code - y_off) * y_scale, (code - c_off) * c_scale; alpha's scale
    range: vec4<f32>,
    // linear source primaries to BT.709, by rows
    g0: vec4<f32>,
    g1: vec4<f32>,
    g2: vec4<f32>,
    // coded width and height, chroma subsampling factors (1 or 2)
    src: vec4<f32>,
    // where chroma sample 0 sits, in luma pixels (0.5: on the first luma sample; 1.0: between
    // the first two); alpha's scale
    site: vec4<f32>,
    // HDR: the content's peak in SDR-white units; SDR white in nits; HLG's system gamma; HLG's peak nits
    tone: vec4<f32>,
    // for an HDR canvas (EXTENDED): its peak in SDR-white units, 0, 0, 0
    canvas: vec4<f32>,
    // kind, bits to drop from each sample, transfer (0 SDR, 1 PQ, 2 HLG, 3 linear with SDR white
    // at 1), flags
    mode: vec4<u32>,
    // quarter turns clockwise, mirrored, 0, 0
    turn: vec4<u32>,
};

// flags
const LINEAR_OUT: u32 = 1u;   // write premultiplied linear light (a resize follows)
const GAMUT: u32 = 2u;        // convert the primaries to BT.709
const ALPHA: u32 = 4u;        // the picture has alpha
const DITHER: u32 = 8u;       // the target is 8-bit
const SWAP_RB: u32 = 16u;     // BGRA in an RGBA texture
const EXTENDED: u32 = 32u;    // for an HDR canvas: HDR kept (not tone-mapped onto SDR), values past
                              // SDR white and outside BT.709 kept, sRGB-encoded mirrored

// kinds
const K_RGBA_F: u32 = 0u;     // R'G'B'A, float
const K_BIPLANAR: u32 = 1u;   // Y, then interleaved CbCr
const K_PLANAR: u32 = 2u;     // Y, Cb, Cr (and A)
const K_AYCC: u32 = 3u;       // A Y Cb Cr in one 16-bit plane
const K_RGBA_U: u32 = 4u;     // R'G'B'A 8-bit (BGRA when SWAP_RB)
const K_PACKED422: u32 = 5u;  // Y0 Cb Y1 Cr per two pixels (one texel of half the width)
const K_PACKED444: u32 = 6u;  // Cb Y Cr A per pixel (Cr Cb Y A when turn.z is 1), opaque

@group(0) @binding(0) var<uniform> p: Params;
@group(0) @binding(1) var p0: texture_2d<u32>;
@group(0) @binding(2) var p1: texture_2d<u32>;
@group(0) @binding(3) var p2: texture_2d<u32>;
@group(0) @binding(4) var p3: texture_2d<u32>;
@group(0) @binding(5) var pf: texture_2d<f32>;

// (`ld` is defined by the Rust side: planes read as integers, or as normalised samples scaled
// back to the integer code, `turn.w` being the scale.)

fn code(v: u32) -> f32 {
    return f32(v >> p.mode.y);
}

fn luma(x: i32, y: i32) -> f32 {
    if p.mode.x == K_PACKED422 {
        let t = ld(p0, vec2<i32>(x >> 1, y));
        return (code(select(t.r, t.b, (x & 1) == 1)) - p.range.x) * p.range.y;
    }
    return (code(ld(p0, vec2<i32>(x, y)).r) - p.range.x) * p.range.y;
}

fn chroma_at(x: i32, y: i32) -> vec2<f32> {
    var c: vec2<f32>;
    if p.mode.x == K_BIPLANAR {
        let v = ld(p1, vec2<i32>(x, y));
        c = vec2<f32>(code(v.r), code(v.g));
    } else if p.mode.x == K_PACKED422 {
        let v = ld(p0, vec2<i32>(x, y));
        c = vec2<f32>(code(v.g), code(v.a));
    } else {
        c = vec2<f32>(code(ld(p1, vec2<i32>(x, y)).r), code(ld(p2, vec2<i32>(x, y)).r));
    }
    return (c - vec2<f32>(p.range.z)) * p.range.w;
}

// chroma for luma pixel (x, y): bilinear between the chroma samples around it, where they sit
fn chroma(x: i32, y: i32) -> vec2<f32> {
    let f = p.src.zw;
    let cw = i32(ceil(p.src.x / f.x));
    let ch = i32(ceil(p.src.y / f.y));
    let c = (vec2<f32>(f32(x), f32(y)) + 0.5 - p.site.xy) / f;
    let c0 = floor(c);
    let t = c - c0;
    let a = clamp(vec2<i32>(c0), vec2<i32>(0), vec2<i32>(cw - 1, ch - 1));
    let b = clamp(vec2<i32>(c0) + 1, vec2<i32>(0), vec2<i32>(cw - 1, ch - 1));
    let top = mix(chroma_at(a.x, a.y), chroma_at(b.x, a.y), t.x);
    let bottom = mix(chroma_at(a.x, b.y), chroma_at(b.x, b.y), t.x);
    return mix(top, bottom, t.y);
}

// SMPTE ST 2084: signal to nits
fn pq_eotf(e: vec3<f32>) -> vec3<f32> {
    let m1 = 2610.0 / 16384.0;
    let m2 = 2523.0 / 4096.0 * 128.0;
    let c1 = 3424.0 / 4096.0;
    let c2 = 2413.0 / 4096.0 * 32.0;
    let c3 = 2392.0 / 4096.0 * 32.0;
    let ep = pow(clamp(e, vec3<f32>(0.0), vec3<f32>(1.0)), vec3<f32>(1.0 / m2));
    return pow(max(ep - c1, vec3<f32>(0.0)) / (c2 - c3 * ep), vec3<f32>(1.0 / m1)) * 10000.0;
}

// ARIB STD-B67 / BT.2100 HLG: signal to scene light 0..1
fn hlg_inverse_oetf(e: vec3<f32>) -> vec3<f32> {
    let a = 0.17883277;
    let b = 1.0 - 4.0 * a;
    let c = 0.5 - a * log(4.0 * a);
    let x = clamp(e, vec3<f32>(0.0), vec3<f32>(1.0));
    return select((exp((x - c) / a) + b) / 12.0, x * x / 3.0, x <= vec3<f32>(0.5));
}

const BT2020_Y: vec3<f32> = vec3<f32>(0.2627, 0.6780, 0.0593);

// R'G'B' to linear light where SDR white is 1 (HDR tone-mapped onto it)
fn to_linear(rgb: vec3<f32>) -> vec3<f32> {
    let t = p.mode.z;
    if t == 0u {
        return srgb_decode(rgb);
    }
    var nits: vec3<f32>;
    if t == 3u {
        // linear light, SDR white at 1, in the canvas's terms
        nits = rgb * p.tone.y;
    } else if t == 1u {
        nits = pq_eotf(rgb);
    } else {
        // the BT.2100 reference display's OOTF at its peak
        let e = hlg_inverse_oetf(rgb);
        let ys = max(dot(e, BT2020_Y), 1e-6);
        nits = p.tone.w * pow(ys, p.tone.z - 1.0) * e;
    }
    // to SDR white, then extended Reinhard on luminance: the content's peak lands on white
    let l = max(nits / p.tone.y, vec3<f32>(0.0));
    if t == 3u {
        // an HDR canvas: linear light as it is (colours outside the primaries kept); an SDR
        // one: what's past SDR white clipped, as an SDR capture of the screen shows it
        if (p.mode.w & EXTENDED) != 0u {
            return nits / p.tone.y;
        }
        return min(l, vec3<f32>(1.0));
    }
    let y = dot(l, BT2020_Y);
    if y <= 0.0 {
        return vec3<f32>(0.0);
    }
    if (p.mode.w & EXTENDED) != 0u {
        // an HDR canvas: kept as it is up to the canvas's peak; content brighter than that
        // rolls off from three quarters of it (extended Reinhard past the knee, its own peak
        // landing on the canvas's)
        let cp = p.canvas.x;
        let k = 0.75 * cp;
        if y <= k {
            return l;
        }
        if p.tone.x <= cp {
            // (content that says it's no brighter than the canvas: anything past the canvas's
            // peak anyway held there)
            return l * (min(y, cp) / y);
        }
        let x = (y - k) / (cp - k);
        let wk = (p.tone.x - k) / (cp - k);
        let r = min(x * (1.0 + x / (wk * wk)) / (1.0 + x), 1.0);
        return l * ((k + (cp - k) * r) / y);
    }
    let w = p.tone.x;
    let yd = y * (1.0 + y / (w * w)) / (1.0 + y);
    return l * (yd / y);
}

fn gamut(c: vec3<f32>) -> vec3<f32> {
    if (p.mode.w & GAMUT) == 0u {
        return c;
    }
    return vec3<f32>(dot(p.g0.xyz, c), dot(p.g1.xyz, c), dot(p.g2.xyz, c));
}

@fragment
fn convert(o: Out) -> @location(0) vec4<f32> {
    let w = i32(p.src.x);
    let h = i32(p.src.y);
    let ox = i32(o.pos.x);
    let oy = i32(o.pos.y);
    // the picture's own pixel shown here
    var sx: i32;
    var sy: i32;
    switch p.turn.x {
        case 1u: { sx = oy; sy = h - 1 - ox; }
        case 2u: { sx = w - 1 - ox; sy = h - 1 - oy; }
        case 3u: { sx = w - 1 - oy; sy = ox; }
        default: { sx = ox; sy = oy; }
    }
    if p.turn.y != 0u {
        sx = w - 1 - sx;
    }
    sx = clamp(sx, 0, w - 1);
    sy = clamp(sy, 0, h - 1);

    var rgb: vec3<f32>;
    var a = 1.0;
    let kind = p.mode.x;
    if kind == K_RGBA_F {
        let v = textureLoad(pf, vec2<i32>(sx, sy), 0);
        rgb = v.rgb;
        a = v.a;
    } else if kind == K_RGBA_U {
        let v = vec4<f32>(ld(p0, vec2<i32>(sx, sy))) / 255.0;
        rgb = select(v.rgb, v.bgr, (p.mode.w & SWAP_RB) != 0u);
        a = v.a;
    } else {
        var y: f32;
        var c: vec2<f32>;
        if kind == K_PACKED444 {
            let v = ld(p0, vec2<i32>(sx, sy));
            var cc: vec3<u32> = v.grb;
            if p.turn.z == 1u {
                cc = v.bgr;
            }
            y = (code(cc.x) - p.range.x) * p.range.y;
            c = (vec2<f32>(code(cc.y), code(cc.z)) - vec2<f32>(p.range.z)) * p.range.w;
        } else if kind == K_AYCC {
            let v = ld(p0, vec2<i32>(sx, sy));
            y = (code(v.y) - p.range.x) * p.range.y;
            c = (vec2<f32>(code(v.z), code(v.w)) - vec2<f32>(p.range.z)) * p.range.w;
            a = code(v.x) * p.site.z;
        } else {
            y = luma(sx, sy);
            c = chroma(sx, sy);
            if kind == K_PLANAR && (p.mode.w & ALPHA) != 0u {
                a = code(ld(p3, vec2<i32>(sx, sy)).r) * p.site.z;
            }
        }
        let ycc = vec3<f32>(y, c.x, c.y);
        rgb = vec3<f32>(dot(p.m0.xyz, ycc), dot(p.m1.xyz, ycc), dot(p.m2.xyz, ycc));
    }
    a = clamp(a, 0.0, 1.0);

    let linear_out = (p.mode.w & LINEAR_OUT) != 0u;
    let hdr = p.mode.z != 0u;
    if !linear_out && !hdr && (p.mode.w & GAMUT) == 0u {
        // SDR on the canvas as it is
        var out = clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0));
        if (p.mode.w & DITHER) != 0u {
            out = out + vec3<f32>(bayer(o.pos.xy) / 255.0);
        }
        return vec4<f32>(out, a);
    }
    let extended = (p.mode.w & EXTENDED) != 0u;
    var lin = gamut(to_linear(rgb));
    if !extended {
        lin = max(lin, vec3<f32>(0.0));
    }
    if linear_out {
        return vec4<f32>(lin * a, a);
    }
    if extended {
        return vec4<f32>(srgb_encode_extended(lin), a);
    }
    var out = srgb_encode(min(lin, vec3<f32>(1.0)));
    if (p.mode.w & DITHER) != 0u {
        out = out + vec3<f32>(bayer(o.pos.xy) / 255.0);
    }
    return vec4<f32>(out, a);
}

