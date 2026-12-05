// The export scaler's compute passes: the same arithmetic as `fs_scale` in to_yuv.wgsl, step for
// step (each sum in tap order, the same weights, the same clamp), so the same bits come out, but
// with far less work per output:
//
// - `cs_taps` works out an axis's weights once per pair of sizes into a table (`fs_scale` works
//   them out again for every output);
// - `cs_across` decodes each source sample once per tile into workgroup memory (`fs_scale`
//   decodes every tap's), two rows a thread so each weight read serves both;
// - `cs_down` makes two neighbouring outputs a thread, sharing the row's weights.
//
// Lanczos in linear light on premultiplied colour, the kernel widened by the step when shrinking,
// its overshoot past the samples under the middle lobe taken off (to_yuv.rs says why).

struct Scale {
    // (source w, h, destination w, h)
    size: vec4<f32>,
    // (axis: 0 across, 1 down; input canvas-encoded 1/0; output canvas-encoded 1/0; lobes)
    mode: vec4<f32>,
    // (how much of the overshoot past the nearest samples is taken off, 0 to 1; 0, 0, 0)
    ring: vec4<f32>,
    // (outputs a workgroup of the across pass makes, the weight table's stride, 0, 0)
    tile: vec4<f32>,
};

@group(0) @binding(0) var<uniform> sc: Scale;
@group(0) @binding(1) var scale_in: texture_2d<f32>;
@group(0) @binding(2) var<storage, read> taps: array<f32>;
@group(0) @binding(3) var scale_out: texture_storage_2d<rgba16float, write>;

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

// The filtered sample from its taps' sum, weights and middle-lobe span.
fn scale_end(sum: vec4<f32>, weights: f32, lo: vec4<f32>, hi: vec4<f32>) -> vec4<f32> {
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

@group(0) @binding(4) var<storage, read_write> taps_out: array<f32>;

// One output position's weights along the axis, in tap order from its first tap: the kernel
// sinc(x)·sinc(x / lobes), its two sines stepped from tap to tap by rotation.
@compute @workgroup_size(64)
fn cs_taps(@builtin(global_invocation_id) id: vec3<u32>) {
    let down = sc.mode.x > 0.5;
    let src_len = select(sc.size.x, sc.size.y, down);
    let dst_len = select(sc.size.z, sc.size.w, down);
    if f32(id.x) >= dst_len {
        return;
    }
    let k = src_len / dst_len;
    let s = max(k, 1.0);
    let lobes = sc.mode.w;
    let centre = (f32(id.x) + 0.5) * k;
    let first = i32(floor(centre - lobes * s));
    let last = i32(ceil(centre + lobes * s));
    let pi = 3.14159265358979;
    let step = 1.0 / s;
    let x0 = (f32(first) + 0.5 - centre) * step;
    var a = vec2<f32>(sin(pi * x0), cos(pi * x0));
    var b = vec2<f32>(sin(pi * x0 / lobes), cos(pi * x0 / lobes));
    let da = vec2<f32>(sin(pi * step), cos(pi * step));
    let db = vec2<f32>(sin(pi * step / lobes), cos(pi * step / lobes));
    let row = id.x * u32(sc.tile.y);
    for (var i = first; i <= last; i++) {
        let x = x0 + f32(i - first) * step;
        let w = select(a.x * b.x * lobes / (pi * pi * max(x * x, 1e-8)), 1.0, abs(x) < 1e-4) * f32(abs(x) < lobes);
        a = vec2<f32>(a.x * da.y + a.y * da.x, a.y * da.y - a.x * da.x);
        b = vec2<f32>(b.x * db.y + b.y * db.x, b.y * db.y - b.x * db.x);
        taps_out[row + u32(i - first)] = w;
    }
}

// Source samples a tile's row holds (`LINE` in to_yuv.rs: the host keeps a tile's span inside).
// Kept small: workgroup memory decides how many workgroups a GPU core runs at once.
const LINE: i32 = 320;
var<workgroup> line_a: array<vec4<f32>, 320>;
var<workgroup> line_b: array<vec4<f32>, 320>;

// The across pass: a workgroup makes `sc.tile.x` outputs of two rows, from the samples under
// them loaded (and decoded) once.
@compute @workgroup_size(128)
fn cs_across(@builtin(workgroup_id) wg: vec3<u32>, @builtin(local_invocation_index) t: u32) {
    let src_len = sc.size.x;
    let dst_len = sc.size.z;
    let k = src_len / dst_len;
    let s = max(k, 1.0);
    let lobes = sc.mode.w;
    let n = i32(src_len);
    let row = i32(wg.y) * 2;
    let rows = i32(sc.size.y);
    let row_b = min(row + 1, rows - 1);
    let per = u32(sc.tile.x);
    let ox = wg.x * per;
    let ol = min(ox + per, u32(dst_len)) - 1u;
    // a sample's margin either side, whatever rounding the bounds take
    let base = i32(floor((f32(ox) + 0.5) * k - lobes * s)) - 1;
    let span = min(i32(ceil((f32(ol) + 0.5) * k + lobes * s)) + 2 - base, LINE);
    let decode = sc.mode.y > 0.5;
    for (var i = i32(t); i < span; i += 128) {
        let j = clamp(base + i, 0, n - 1);
        var v = textureLoad(scale_in, vec2<i32>(j, row), 0);
        var u = textureLoad(scale_in, vec2<i32>(j, row_b), 0);
        if decode {
            v = to_linear(v);
            u = to_linear(u);
        }
        line_a[i] = v;
        line_b[i] = u;
    }
    workgroupBarrier();
    let x = ox + t;
    if t >= per || f32(x) >= dst_len {
        return;
    }
    let centre = (f32(x) + 0.5) * k;
    let first = i32(floor(centre - lobes * s));
    let last = i32(ceil(centre + lobes * s));
    // the taps under the middle lobe (|x| < 1)
    let m0 = i32(ceil(centre - s - 0.5));
    let m1 = i32(floor(centre + s - 0.5));
    var sum = vec4<f32>(0.0);
    var sum_b = vec4<f32>(0.0);
    var weights = 0.0;
    var lo = vec4<f32>(1e30);
    var hi = vec4<f32>(-1e30);
    var lo_b = vec4<f32>(1e30);
    var hi_b = vec4<f32>(-1e30);
    let at = i32(x * u32(sc.tile.y)) - first;
    // in tap order, so each sum is the same; the middle lobe's taps also kept for the clamp
    for (var i = first; i < m0; i++) {
        let w = taps[at + i];
        let c = clamp(i - base, 0, LINE - 1);
        sum += line_a[c] * w;
        sum_b += line_b[c] * w;
        weights += w;
    }
    for (var i = m0; i <= m1; i++) {
        let w = taps[at + i];
        let c = clamp(i - base, 0, LINE - 1);
        let v = line_a[c];
        let u = line_b[c];
        sum += v * w;
        sum_b += u * w;
        weights += w;
        lo = min(lo, v);
        hi = max(hi, v);
        lo_b = min(lo_b, u);
        hi_b = max(hi_b, u);
    }
    for (var i = m1 + 1; i <= last; i++) {
        let w = taps[at + i];
        let c = clamp(i - base, 0, LINE - 1);
        sum += line_a[c] * w;
        sum_b += line_b[c] * w;
        weights += w;
    }
    textureStore(scale_out, vec2<i32>(i32(x), row), scale_end(sum, weights, lo, hi));
    if row + 1 < rows {
        textureStore(scale_out, vec2<i32>(i32(x), row + 1), scale_end(sum_b, weights, lo_b, hi_b));
    }
}

// The down pass: a thread makes two neighbouring outputs of one row.
@compute @workgroup_size(8, 8)
fn cs_down(@builtin(global_invocation_id) id: vec3<u32>) {
    let src_len = sc.size.y;
    let dst_len = sc.size.w;
    let x = i32(id.x) * 2;
    if f32(x) >= sc.size.z || f32(id.y) >= dst_len {
        return;
    }
    let x_b = min(x + 1, i32(sc.size.z) - 1);
    let k = src_len / dst_len;
    let s = max(k, 1.0);
    let lobes = sc.mode.w;
    let centre = (f32(id.y) + 0.5) * k;
    let first = i32(floor(centre - lobes * s));
    let last = i32(ceil(centre + lobes * s));
    let m0 = i32(ceil(centre - s - 0.5));
    let m1 = i32(floor(centre + s - 0.5));
    let n = i32(src_len);
    var sum = vec4<f32>(0.0);
    var sum_b = vec4<f32>(0.0);
    var weights = 0.0;
    var lo = vec4<f32>(1e30);
    var hi = vec4<f32>(-1e30);
    var lo_b = vec4<f32>(1e30);
    var hi_b = vec4<f32>(-1e30);
    let decode = sc.mode.y > 0.5;
    let at = i32(id.y * u32(sc.tile.y)) - first;
    for (var i = first; i <= last; i++) {
        let w = taps[at + i];
        let j = clamp(i, 0, n - 1);
        var v = textureLoad(scale_in, vec2<i32>(x, j), 0);
        var u = textureLoad(scale_in, vec2<i32>(x_b, j), 0);
        if decode {
            v = to_linear(v);
            u = to_linear(u);
        }
        sum += v * w;
        sum_b += u * w;
        weights += w;
        if i >= m0 && i <= m1 {
            lo = min(lo, v);
            hi = max(hi, v);
            lo_b = min(lo_b, u);
            hi_b = max(hi_b, u);
        }
    }
    textureStore(scale_out, vec2<i32>(x, i32(id.y)), scale_end(sum, weights, lo, hi));
    if x + 1 < i32(sc.size.z) {
        textureStore(scale_out, vec2<i32>(x + 1, i32(id.y)), scale_end(sum_b, weights, lo_b, hi_b));
    }
}

