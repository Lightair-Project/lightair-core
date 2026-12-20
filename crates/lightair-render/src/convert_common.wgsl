// Shared by convert.wgsl and resample.wgsl (convert.rs puts it before each).

struct Out {
    @builtin(position) pos: vec4<f32>,
};

@vertex
fn vs(@builtin(vertex_index) i: u32) -> Out {
    // one triangle covering the target
    let x = f32((i << 1u) & 2u);
    let y = f32(i & 2u);
    var o: Out;
    o.pos = vec4<f32>(x * 2.0 - 1.0, 1.0 - y * 2.0, 0.0, 1.0);
    return o;
}

fn srgb_decode(c: vec3<f32>) -> vec3<f32> {
    let s = sign(c);
    let a = abs(c);
    return s * select(pow((a + 0.055) / 1.055, vec3<f32>(2.4)), a / 12.92, a <= vec3<f32>(0.04045));
}

fn srgb_encode(c: vec3<f32>) -> vec3<f32> {
    let a = max(c, vec3<f32>(0.0));
    return select(1.055 * pow(a, vec3<f32>(1.0 / 2.4)) - 0.055, a * 12.92, a <= vec3<f32>(0.0031308));
}

// srgb_encode for extended values: past 1 kept, the curve mirrored below 0 (an HDR canvas's
// pictures, convert.rs's `HdrTarget`)
fn srgb_encode_extended(c: vec3<f32>) -> vec3<f32> {
    return sign(c) * srgb_encode(abs(c));
}

fn bayer(pos: vec2<f32>) -> f32 {
    let x = u32(pos.x) & 3u;
    let y = u32(pos.y) & 3u;
    let m = array<f32, 16>(0.0, 8.0, 2.0, 10.0, 12.0, 4.0, 14.0, 6.0, 3.0, 11.0, 1.0, 9.0, 15.0, 7.0, 13.0, 5.0);
    return (m[y * 4u + x] + 0.5) / 16.0 - 0.5;
}

