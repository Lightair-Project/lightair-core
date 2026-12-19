// Video scopes on the GPU: one pass reads a downsampled grid of the frame and adds each sample to
// a histogram, a waveform (columns by 256 levels, per channel) and a vectorscope (256×256 of Cb
// and Cr); another draws the chosen scope into a small picture (BGRA). The frame's own R'G'B' codes
// are read as they are (the picture the viewer shows). Rec.709 luma and chroma.

struct Params {
    // frame size, sample grid size
    frame: vec4<u32>,
    // scope kind (0 waveform, 1 parade, 2 vectorscope, 3 histogram), draw size, flags (bit 0: RGB,
    // bit 1: histogram separate)
    draw: vec4<u32>,
    // trace gain, what the accumulating pass adds (0 waveform, 1 parade, 2 vectorscope, 3 histogram,
    // 9 all), 0, 0
    tune: vec4<f32>,
};

const COLS: u32 = 512u;
const LEVELS: u32 = 256u;

@group(0) @binding(0) var<uniform> p: Params;
@group(0) @binding(1) var src: texture_2d<f32>;
// 4 channels (R, G, B, luma) of 256 bins
@group(0) @binding(2) var<storage, read_write> hist: array<atomic<u32>>;
// 4 channels of LEVELS rows of COLS
@group(0) @binding(3) var<storage, read_write> wave: array<atomic<u32>>;
@group(0) @binding(4) var<storage, read_write> vect: array<atomic<u32>>;
// the largest bin of each histogram channel (the ends left out)
@group(0) @binding(5) var<storage, read_write> peaks: array<u32>;
@group(0) @binding(6) var out: texture_storage_2d<rgba8unorm, write>;

fn code(v: f32) -> u32 {
    return u32(clamp(v, 0.0, 1.0) * 255.0 + 0.5);
}

@compute @workgroup_size(16, 16)
fn accumulate(@builtin(global_invocation_id) id: vec3<u32>) {
    let nx = p.frame.z;
    let ny = p.frame.w;
    if id.x >= nx || id.y >= ny {
        return;
    }
    // a 2×2 box at the grid point's place in the frame
    let fx = (f32(id.x) + 0.5) * f32(p.frame.x) / f32(nx);
    let fy = (f32(id.y) + 0.5) * f32(p.frame.y) / f32(ny);
    let x0 = clamp(i32(fx) - 1, 0, i32(p.frame.x) - 2);
    let y0 = clamp(i32(fy) - 1, 0, i32(p.frame.y) - 2);
    var c = textureLoad(src, vec2<i32>(x0, y0), 0).rgb;
    c += textureLoad(src, vec2<i32>(x0 + 1, y0), 0).rgb;
    c += textureLoad(src, vec2<i32>(x0, y0 + 1), 0).rgb;
    c += textureLoad(src, vec2<i32>(x0 + 1, y0 + 1), 0).rgb;
    c = c * 0.25;
    let y = dot(c, vec3<f32>(0.2126, 0.7152, 0.0722));
    let r = code(c.r);
    let g = code(c.g);
    let b = code(c.b);
    let l = code(y);
    atomicAdd(&hist[r], 1u);
    atomicAdd(&hist[256u + g], 1u);
    atomicAdd(&hist[512u + b], 1u);
    atomicAdd(&hist[768u + l], 1u);
    let kind = u32(p.tune.y);
    if kind <= 1u || kind == 9u {
        let col = min(id.x * COLS / nx, COLS - 1u);
        let plane = LEVELS * COLS;
        atomicAdd(&wave[r * COLS + col], 1u);
        atomicAdd(&wave[plane + g * COLS + col], 1u);
        atomicAdd(&wave[2u * plane + b * COLS + col], 1u);
        atomicAdd(&wave[3u * plane + l * COLS + col], 1u);
    }
    if kind == 2u || kind == 9u {
        let cb = (c.b - y) / 1.8556;
        let cr = (c.r - y) / 1.5748;
        let bx = code(cb + 0.5);
        let by = code(0.5 - cr);
        atomicAdd(&vect[by * 256u + bx], 1u);
    }
}

// One thread a channel: the histogram's largest bin, the clipped ends left out.
@compute @workgroup_size(4)
fn find_peaks(@builtin(local_invocation_id) id: vec3<u32>) {
    var m = 1u;
    for (var i = 1u; i < 255u; i = i + 1u) {
        m = max(m, atomicLoad(&hist[id.x * 256u + i]));
    }
    peaks[id.x] = m;
}

fn shown(v: vec3<f32>) -> vec4<f32> {
    return vec4<f32>(v.bgr, 1.0);
}

const BACK: vec3<f32> = vec3<f32>(0.035, 0.035, 0.045);

fn glow(count: u32, gain: f32) -> f32 {
    return 1.0 - exp(-f32(count) * gain);
}

@compute @workgroup_size(16, 16)
fn draw(@builtin(global_invocation_id) id: vec3<u32>) {
    let w = p.draw.y;
    let h = p.draw.z;
    if id.x >= w || id.y >= h {
        return;
    }
    let kind = p.draw.x;
    let rgb = (p.draw.w & 1u) != 0u;
    let gain = p.tune.x;
    let plane = LEVELS * COLS;
    var c = BACK;
    if kind == 0u {
        // waveform: a column of the frame across, its levels up
        let row = (LEVELS - 1u) - id.y * LEVELS / h;
        let at = row * COLS + id.x * COLS / w;
        if rgb {
            let r = glow(atomicLoad(&wave[at]), gain);
            let g = glow(atomicLoad(&wave[plane + at]), gain);
            let b = glow(atomicLoad(&wave[2u * plane + at]), gain);
            c = BACK + vec3<f32>(r, g, b) * (1.0 - BACK);
        } else {
            let a = glow(atomicLoad(&wave[3u * plane + at]), gain);
            c = mix(BACK, vec3<f32>(0.78, 0.96, 0.82), a);
        }
    } else if kind == 1u {
        // parade: red, green and blue, each its own third; a column here sums two of the frame's
        let third = w / 3u;
        let ch = min(id.x / third, 2u);
        let x = id.x - ch * third;
        let row = (LEVELS - 1u) - id.y * LEVELS / h;
        let at = ch * plane + row * COLS + min(x * COLS / third, COLS - 2u);
        let n = atomicLoad(&wave[at]) + atomicLoad(&wave[at + 1u]);
        let a = glow(n, gain * 0.7);
        var tint = vec3<f32>(1.0, 0.33, 0.30);
        if ch == 1u {
            tint = vec3<f32>(0.32, 0.92, 0.42);
        } else if ch == 2u {
            tint = vec3<f32>(0.34, 0.56, 1.0);
        }
        c = mix(BACK, tint, a);
    } else if kind == 2u {
        let n = atomicLoad(&vect[id.y * 256u + id.x]);
        let a = glow(n, gain * 1.6);
        c = mix(BACK, vec3<f32>(0.78, 0.96, 0.82), a);
    } else {
        // histogram: bars from the bottom, the ends clipped to the top
        let col = min(id.x * 256u / w, 255u);
        let separate = (p.draw.w & 2u) != 0u && rgb;
        var band_h = h;
        var band = 0u;
        var y = id.y;
        if separate {
            band_h = h / 3u;
            band = min(id.y / band_h, 2u);
            y = id.y - band * band_h;
        }
        let up = f32(band_h - 1u - min(y, band_h - 1u)) / f32(band_h);
        if rgb {
            var lit = vec3<f32>(0.0);
            for (var ch = 0u; ch < 3u; ch = ch + 1u) {
                if separate && ch != band {
                    continue;
                }
                let n = f32(atomicLoad(&hist[ch * 256u + col])) / f32(peaks[ch]);
                if up < min(sqrt(n), 1.0) {
                    var tint = vec3<f32>(0.0);
                    tint[ch] = 1.0;
                    lit = lit + tint;
                }
            }
            if separate {
                lit = clamp(lit, vec3<f32>(0.0), vec3<f32>(1.0));
                c = BACK + lit * vec3<f32>(0.9, 0.9, 0.9) * (1.0 - BACK);
            } else {
                c = BACK + lit * 0.7 * (1.0 - BACK);
            }
        } else {
            let n = f32(atomicLoad(&hist[768u + col])) / f32(peaks[3]);
            if up < min(sqrt(n), 1.0) {
                c = vec3<f32>(0.78, 0.96, 0.82) * 0.85;
            }
        }
    }
    textureStore(out, vec2<i32>(id.xy), shown(c));
}
