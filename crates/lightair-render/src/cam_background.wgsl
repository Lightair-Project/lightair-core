// A camera's background blurred, removed or replaced behind the person, from a person mask: the
// Studio's `studio.bg_*` effects, drawn the same in the phones' engine and the Editor.
//
// Blur leaves the person out of what's blurred (no halo of their colours round them): the
// picture is taken down with each pixel weighted by how much it's background, blurred there
// across and then down, and divided by the blurred weight, which fills in behind the person from
// what's around them. Light is blurred as light: in linear light unless the picture holds it.

struct Params {
    // x mode (1 blur, 2 remove, 3 colour, 4 image), y threshold, z softness, w the picture is
    // in linear light already
    a: vec4<f32>,
    // the colour behind (mode 3)
    b: vec4<f32>,
    // x the mask's quarter turns, y mirrored, zw the image's cover scale
    c: vec4<f32>,
    // blur: x sigma (small texels), y its reach (taps each side), zw its direction; down: x how
    // many picture pixels make a small one
    d: vec4<f32>,
};

@group(0) @binding(0) var<uniform> p: Params;
@group(0) @binding(1) var src: texture_2d<f32>;
@group(0) @binding(2) var samp: sampler;
@group(0) @binding(3) var mask: texture_2d<f32>;
@group(0) @binding(4) var behind: texture_2d<f32>;

struct Out {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs(@builtin(vertex_index) i: u32) -> Out {
    let x = f32((i << 1u) & 2u);
    let y = f32(i & 2u);
    var o: Out;
    o.pos = vec4<f32>(x * 2.0 - 1.0, 1.0 - y * 2.0, 0.0, 1.0);
    o.uv = vec2<f32>(x, y);
    return o;
}

// where an upright point is in the mask as computed (turned and mirrored as the picture was)
fn mask_uv(uv: vec2<f32>) -> vec2<f32> {
    var u = uv;
    if (p.c.y > 0.5) {
        u.x = 1.0 - u.x;
    }
    let q = u32(p.c.x + 0.5) % 4u;
    if (q == 1u) {
        return vec2<f32>(u.y, 1.0 - u.x);
    } else if (q == 2u) {
        return vec2<f32>(1.0 - u.x, 1.0 - u.y);
    } else if (q == 3u) {
        return vec2<f32>(1.0 - u.y, u.x);
    }
    return u;
}

// how much of a point is the person: the mask through the edge (shift and feather)
fn person(uv: vec2<f32>) -> f32 {
    let m = textureSampleLevel(mask, samp, mask_uv(uv), 0.0).r;
    return smoothstep(p.a.y - p.a.z, p.a.y + p.a.z, m);
}

fn lin(c: vec3<f32>) -> vec3<f32> {
    if (p.a.w > 0.5) { return c; }
    return pow(max(c, vec3(0.0)), vec3(2.2));
}

fn enc(c: vec3<f32>) -> vec3<f32> {
    if (p.a.w > 0.5) { return c; }
    return pow(max(c, vec3(0.0)), vec3(1.0 / 2.2));
}

// the picture taken down, the person weighted out: (colour × background, background)
@fragment
fn fs_down(i: Out) -> @location(0) vec4<f32> {
    let d = p.d.x;
    let texel = 1.0 / vec2<f32>(textureDimensions(src));
    // a d×d box: bilinear taps, each the mean of 2×2 picture pixels
    let n = i32(max(d / 2.0, 1.0));
    let base = i.uv - texel * (d * 0.5 - 1.0);
    var sum = vec4(0.0);
    for (var y = 0; y < n; y++) {
        for (var x = 0; x < n; x++) {
            let uv = select(i.uv, base + texel * vec2(f32(x), f32(y)) * 2.0, d > 1.5);
            let c = textureSampleLevel(src, samp, uv, 0.0);
            let b = 1.0 - person(uv);
            sum += vec4(lin(c.rgb) * b, b);
        }
    }
    return sum / f32(n * n);
}

// a Gaussian along one direction, at the small size
@fragment
fn fs_blur(i: Out) -> @location(0) vec4<f32> {
    let size = vec2<i32>(textureDimensions(src));
    let at = vec2<i32>(i.pos.xy);
    let dir = vec2<i32>(p.d.zw);
    let sigma = max(p.d.x, 0.3);
    let reach = i32(p.d.y);
    var sum = vec4(0.0);
    var wsum = 0.0;
    for (var k = -reach; k <= reach; k++) {
        let q = clamp(at + dir * k, vec2(0), size - vec2(1));
        let w = exp(-f32(k * k) / (2.0 * sigma * sigma));
        sum += textureLoad(src, q, 0) * w;
        wsum += w;
    }
    return sum / wsum;
}

// the camera over what goes behind the person (straight alpha)
@fragment
fn fs_composite(i: Out) -> @location(0) vec4<f32> {
    let cam = textureSampleLevel(src, samp, i.uv, 0.0);
    let m = person(i.uv);
    let mode = u32(p.a.x + 0.5);
    if (mode == 2u) {
        return vec4<f32>(cam.rgb, cam.a * m);
    }
    var back = p.b.rgb;
    if (mode == 1u) {
        let b = textureSampleLevel(behind, samp, i.uv, 0.0);
        // (deep inside a large person there's no background near: never seen, the person covers it)
        back = select(cam.rgb, enc(b.rgb / max(b.a, 1e-4)), b.a > 1e-3);
    } else if (mode == 4u) {
        back = textureSampleLevel(behind, samp, (i.uv - vec2<f32>(0.5)) * p.c.zw + vec2<f32>(0.5), 0.0).rgb;
    }
    return vec4<f32>(mix(back, cam.rgb, m), 1.0);
}
