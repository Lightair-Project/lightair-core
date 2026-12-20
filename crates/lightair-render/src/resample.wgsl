// One axis of a Lanczos-3 resize in linear light on premultiplied RGBA (16-bit float); the
// last pass un-premultiplies and encodes for the canvas (convert.rs).

struct Rs {
    // source width and height; destination width and height
    size: vec4<f32>,
    // axis (0 across, 1 down), last pass (encode, un-premultiply), dither, extended (an HDR
    // canvas's: past 1 and below 0 kept)
    mode: vec4<u32>,
};

@group(0) @binding(0) var<uniform> r: Rs;
@group(0) @binding(1) var rs_in: texture_2d<f32>;

fn sinc(x: f32) -> f32 {
    if abs(x) < 1e-5 {
        return 1.0;
    }
    let px = 3.14159265358979 * x;
    return sin(px) / px;
}

fn lanczos3(x: f32) -> f32 {
    if abs(x) >= 3.0 {
        return 0.0;
    }
    return sinc(x) * sinc(x / 3.0);
}

@fragment
fn resample(o: Out) -> @location(0) vec4<f32> {
    let axis = r.mode.x;
    let src_len = select(r.size.x, r.size.y, axis == 1u);
    let dst_len = select(r.size.z, r.size.w, axis == 1u);
    let k = src_len / dst_len;
    // shrinking: the kernel widens with the step, so every source pixel counts
    let s = max(k, 1.0);
    let at = select(o.pos.x, o.pos.y, axis == 1u);
    let centre = at * k;
    let support = 3.0 * s;
    let first = i32(floor(centre - support));
    let last = i32(ceil(centre + support));
    let n = i32(src_len);
    let other = i32(select(o.pos.y, o.pos.x, axis == 1u));
    var sum = vec4<f32>(0.0);
    var weights = 0.0;
    for (var i = first; i <= last; i = i + 1) {
        let wgt = lanczos3((f32(i) + 0.5 - centre) / s);
        if wgt == 0.0 {
            continue;
        }
        let j = clamp(i, 0, n - 1);
        var v: vec4<f32>;
        if axis == 0u {
            v = textureLoad(rs_in, vec2<i32>(j, other), 0);
        } else {
            v = textureLoad(rs_in, vec2<i32>(other, j), 0);
        }
        sum = sum + v * wgt;
        weights = weights + wgt;
    }
    var c = sum / max(weights, 1e-6);
    let extended = r.mode.w != 0u;
    // the kernel's lobes can go past what's there
    if extended {
        c = vec4<f32>(c.rgb, clamp(c.a, 0.0, 1.0));
    } else {
        c = vec4<f32>(max(c.rgb, vec3<f32>(0.0)), clamp(c.a, 0.0, 1.0));
        c = vec4<f32>(min(c.rgb, vec3<f32>(c.a)), c.a);
    }
    if r.mode.y == 0u {
        return c;
    }
    var rgb = select(vec3<f32>(0.0), c.rgb / c.a, c.a > 0.0);
    if extended {
        return vec4<f32>(srgb_encode_extended(rgb), c.a);
    }
    var out = srgb_encode(min(rgb, vec3<f32>(1.0)));
    if r.mode.z != 0u {
        out = out + vec3<f32>(bayer(o.pos.xy) / 255.0);
    }
    return vec4<f32>(out, c.a);
}
