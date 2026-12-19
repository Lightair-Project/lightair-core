// False colour: the picture's brightness (Rec.709 luma of its codes) painted in bands: purple
// crushed, blue near black, green at middle grey, yellow, orange and red towards and at white.

@group(0) @binding(0) var fc_src: texture_2d<f32>;

struct Out {
    @builtin(position) pos: vec4<f32>,
};

@vertex
fn fc_vs(@builtin(vertex_index) i: u32) -> Out {
    var q = array<vec2<f32>, 3>(vec2<f32>(-1.0, -1.0), vec2<f32>(3.0, -1.0), vec2<f32>(-1.0, 3.0));
    var o: Out;
    o.pos = vec4<f32>(q[i], 0.0, 1.0);
    return o;
}

@fragment
fn fc_fs(o: Out) -> @location(0) vec4<f32> {
    let c = textureLoad(fc_src, vec2<i32>(o.pos.xy), 0).rgb;
    let y = dot(c, vec3<f32>(0.2126, 0.7152, 0.0722));
    // percent of the range (video levels)
    let ire = y * 100.0;
    var out = vec3<f32>(y * 0.8);
    if ire <= 2.0 {
        out = vec3<f32>(0.42, 0.10, 0.62);
    } else if ire <= 8.0 {
        out = vec3<f32>(0.10, 0.28, 0.95);
    } else if ire >= 99.0 {
        out = vec3<f32>(0.95, 0.10, 0.10);
    } else if ire >= 96.0 {
        out = vec3<f32>(1.0, 0.55, 0.10);
    } else if ire >= 92.0 {
        out = vec3<f32>(0.98, 0.88, 0.12);
    } else if ire >= 42.0 && ire <= 50.0 {
        out = vec3<f32>(0.18, 0.72, 0.26);
    }
    return vec4<f32>(out, 1.0);
}
