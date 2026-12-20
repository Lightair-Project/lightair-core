// HDR transfer functions and the highlight roll-off, shared by every shader that converts HDR
// (lightair-render's convert pass, the desktop compositor's SDR copy and float frames):
// prepended to their source (`convert::HDR_WGSL`).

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

// SMPTE ST 2084: nits to signal
fn pq_oetf(nits: vec3<f32>) -> vec3<f32> {
    let m1 = 2610.0 / 16384.0;
    let m2 = 2523.0 / 4096.0 * 128.0;
    let c1 = 3424.0 / 4096.0;
    let c2 = 2413.0 / 4096.0 * 32.0;
    let c3 = 2392.0 / 4096.0 * 32.0;
    let y = pow(clamp(nits / 10000.0, vec3<f32>(0.0), vec3<f32>(1.0)), vec3<f32>(m1));
    return pow((c1 + c2 * y) / (1.0 + c3 * y), vec3<f32>(m2));
}

// ARIB STD-B67 / BT.2100 HLG: signal to scene light 0..1
fn hlg_inverse_oetf(e: vec3<f32>) -> vec3<f32> {
    let a = 0.17883277;
    let b = 1.0 - 4.0 * a;
    let c = 0.5 - a * log(4.0 * a);
    let x = clamp(e, vec3<f32>(0.0), vec3<f32>(1.0));
    return select((exp((x - c) / a) + b) / 12.0, x * x / 3.0, x <= vec3<f32>(0.5));
}

// ARIB STD-B67 / BT.2100 HLG: scene light 0..1 to signal
fn hlg_oetf(e: vec3<f32>) -> vec3<f32> {
    let a = 0.17883277;
    let b = 1.0 - 4.0 * a;
    let c = 0.5 - a * log(4.0 * a);
    let x = clamp(e, vec3<f32>(0.0), vec3<f32>(1.0));
    return select(a * log(max(12.0 * x - b, vec3<f32>(1e-6))) + c, sqrt(3.0 * x), x <= vec3<f32>(1.0 / 12.0));
}

// Highlights rolled off: `v` kept up to the knee `k`; past it, extended Reinhard, so `s` (the
// brightest value, in units of `top - k` past the knee) lands on `top`. Unclamped: past `s` it
// keeps rising towards and beyond `top`, so callers clamp where they must.
fn rolloff(v: f32, k: f32, top: f32, s: f32) -> f32 {
    if v <= k {
        return v;
    }
    let x = (v - k) / (top - k);
    return k + (top - k) * (x * (1.0 + x / (s * s)) / (1.0 + x));
}
