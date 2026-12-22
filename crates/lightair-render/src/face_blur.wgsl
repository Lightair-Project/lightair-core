// Face blur: the picture with every face in it hidden, pixelated or blurred, or all of it.

struct P {
    // the hidden parts' block (pixels), pixelate (0) or blur (1), how many faces (-1: all of
    // the picture)
    block: f32, style: f32, count: f32, pad: f32,
    texel: vec2<f32>, pad2: vec2<f32>,
    faces: array<vec4<f32>, 32>,
};
@group(0) @binding(0) var<uniform> p: P;
@group(0) @binding(1) var picture: texture_2d<f32>;
@group(0) @binding(2) var linear: sampler;

struct Out {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs(@builtin(vertex_index) i: u32) -> Out {
    let q = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    var o: Out;
    o.pos = vec4<f32>(q * 2.0 - 1.0, 0.0, 1.0);
    o.uv = vec2<f32>(q.x, 1.0 - q.y);
    return o;
}

fn inside_of(uv: vec2<f32>, face: vec4<f32>) -> f32 {
    if (face.z <= 0.0) { return 0.0; }
    let c = face.xy + face.zw * 0.5;
    let d = (uv - c) / max(face.zw * 0.5, vec2<f32>(0.0001));
    return 1.0 - smoothstep(0.85, 1.0, length(d));
}

fn hidden(uv: vec2<f32>) -> vec4<f32> {
    let b = p.texel * p.block;
    if (p.style < 0.5) {
        return textureSampleLevel(picture, linear, (floor(uv / b) + 0.5) * b, 0.0);
    }
    var sum = vec4<f32>(0.0);
    for (var x = -3; x <= 3; x++) {
        for (var y = -3; y <= 3; y++) {
            sum += textureSampleLevel(picture, linear, uv + vec2<f32>(f32(x), f32(y)) * b * 0.5, 0.0);
        }
    }
    return sum / 49.0;
}

// a block of the picture as one colour: the mean of points across it (a picture hidden whole
// shows none of it, whatever its detail)
fn flat_block(uv: vec2<f32>) -> vec4<f32> {
    let b = p.texel * p.block;
    let corner = floor(uv / b) * b;
    var sum = vec4<f32>(0.0);
    for (var x = 0; x < 8; x++) {
        for (var y = 0; y < 8; y++) {
            let at = corner + (vec2<f32>(f32(x), f32(y)) + 0.5) / 8.0 * b;
            sum += textureSampleLevel(picture, linear, min(at, vec2<f32>(1.0)), 0.0);
        }
    }
    return sum / 64.0;
}

@fragment
fn fs(v: Out) -> @location(0) vec4<f32> {
    if (p.count < 0.0) { return flat_block(v.uv); }
    var inside = 0.0;
    for (var i = 0; i < i32(p.count); i++) {
        inside = max(inside, inside_of(v.uv, p.faces[i]));
    }
    let orig = textureSampleLevel(picture, linear, v.uv, 0.0);
    if (inside <= 0.0) { return orig; }
    return mix(orig, hidden(v.uv), inside);
}
