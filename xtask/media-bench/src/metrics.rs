//! Quality metrics, written here from their published definitions: PSNR, SSIM (8x8 blocks on
//! luma), CIEDE2000, BS.1770 loudness with a 4x oversampled true peak, and the resampler's
//! aliasing and THD+N.

pub fn psnr(a: &[u8], b: &[u8]) -> f64 {
    let n = a.len().min(b.len());
    if n == 0 {
        return 0.0;
    }
    let mse = a[..n].iter().zip(&b[..n]).map(|(&x, &y)| (x as f64 - y as f64).powi(2)).sum::<f64>() / n as f64;
    if mse == 0.0 { 99.0 } else { (10.0 * (255.0f64 * 255.0 / mse).log10()).min(99.0) }
}

fn luma_rgba(p: &[u8]) -> Vec<f64> {
    p.as_chunks::<4>().0.iter().map(|c| 0.2126 * c[0] as f64 + 0.7152 * c[1] as f64 + 0.0722 * c[2] as f64).collect()
}

/// Mean SSIM over non-overlapping 8x8 blocks of the luma of two RGBA pictures.
pub fn ssim_rgba(a: &[u8], b: &[u8], w: usize, h: usize) -> f64 {
    let (la, lb) = (luma_rgba(a), luma_rgba(b));
    if la.len() < w * h || lb.len() < w * h {
        return 0.0;
    }
    let (c1, c2) = ((0.01f64 * 255.0).powi(2), (0.03f64 * 255.0).powi(2));
    let (mut total, mut count) = (0.0, 0u32);
    for by in (0..h.saturating_sub(7)).step_by(8) {
        for bx in (0..w.saturating_sub(7)).step_by(8) {
            let (mut sa, mut sb, mut saa, mut sbb, mut sab) = (0.0, 0.0, 0.0, 0.0, 0.0);
            for y in 0..8 {
                for x in 0..8 {
                    let i = (by + y) * w + bx + x;
                    let (p, q) = (la[i], lb[i]);
                    sa += p;
                    sb += q;
                    saa += p * p;
                    sbb += q * q;
                    sab += p * q;
                }
            }
            let n = 64.0;
            let (ma, mb) = (sa / n, sb / n);
            let (va, vb, cov) = (saa / n - ma * ma, sbb / n - mb * mb, sab / n - ma * mb);
            total += ((2.0 * ma * mb + c1) * (2.0 * cov + c2)) / ((ma * ma + mb * mb + c1) * (va + vb + c2));
            count += 1;
        }
    }
    if count == 0 { 0.0 } else { total / count as f64 }
}

// ---- CIEDE2000 ----

pub fn srgb_to_lab(rgb: [u8; 3]) -> [f64; 3] {
    let lin = |c: u8| {
        let c = c as f64 / 255.0;
        if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
    };
    let (r, g, b) = (lin(rgb[0]), lin(rgb[1]), lin(rgb[2]));
    let x = 0.4124564 * r + 0.3575761 * g + 0.1804375 * b;
    let y = 0.2126729 * r + 0.7151522 * g + 0.0721750 * b;
    let z = 0.0193339 * r + 0.1191920 * g + 0.9503041 * b;
    let (xn, yn, zn) = (0.95047, 1.0, 1.08883);
    let f = |t: f64| if t > 216.0 / 24389.0 { t.cbrt() } else { (24389.0 / 27.0 * t + 16.0) / 116.0 };
    let (fx, fy, fz) = (f(x / xn), f(y / yn), f(z / zn));
    [116.0 * fy - 16.0, 500.0 * (fx - fy), 200.0 * (fy - fz)]
}

/// CIEDE2000 between two Lab colours (Sharma, Wu and Dalal's formulation of the CIE standard).
pub fn ciede2000(l1: [f64; 3], l2: [f64; 3]) -> f64 {
    use std::f64::consts::PI;
    let (kl, kc, kh) = (1.0, 1.0, 1.0);
    let c1 = (l1[1].powi(2) + l1[2].powi(2)).sqrt();
    let c2 = (l2[1].powi(2) + l2[2].powi(2)).sqrt();
    let cbar = (c1 + c2) / 2.0;
    let g = 0.5 * (1.0 - (cbar.powi(7) / (cbar.powi(7) + 25f64.powi(7))).sqrt());
    let (a1p, a2p) = ((1.0 + g) * l1[1], (1.0 + g) * l2[1]);
    let (c1p, c2p) = ((a1p * a1p + l1[2] * l1[2]).sqrt(), (a2p * a2p + l2[2] * l2[2]).sqrt());
    let hp = |b: f64, a: f64| {
        if a == 0.0 && b == 0.0 {
            0.0
        } else {
            let h = b.atan2(a).to_degrees();
            if h < 0.0 { h + 360.0 } else { h }
        }
    };
    let (h1p, h2p) = (hp(l1[2], a1p), hp(l2[2], a2p));
    let dlp = l2[0] - l1[0];
    let dcp = c2p - c1p;
    let dhp = if c1p * c2p == 0.0 {
        0.0
    } else if (h2p - h1p).abs() <= 180.0 {
        h2p - h1p
    } else if h2p - h1p > 180.0 {
        h2p - h1p - 360.0
    } else {
        h2p - h1p + 360.0
    };
    let dhp_big = 2.0 * (c1p * c2p).sqrt() * (dhp.to_radians() / 2.0).sin();
    let lbar = (l1[0] + l2[0]) / 2.0;
    let cbarp = (c1p + c2p) / 2.0;
    let hbarp = if c1p * c2p == 0.0 {
        h1p + h2p
    } else if (h1p - h2p).abs() <= 180.0 {
        (h1p + h2p) / 2.0
    } else if h1p + h2p < 360.0 {
        (h1p + h2p + 360.0) / 2.0
    } else {
        (h1p + h2p - 360.0) / 2.0
    };
    let t = 1.0 - 0.17 * (hbarp - 30.0).to_radians().cos()
        + 0.24 * (2.0 * hbarp).to_radians().cos()
        + 0.32 * (3.0 * hbarp + 6.0).to_radians().cos()
        - 0.20 * (4.0 * hbarp - 63.0).to_radians().cos();
    let dtheta = 30.0 * (-((hbarp - 275.0) / 25.0).powi(2)).exp();
    let rc = 2.0 * (cbarp.powi(7) / (cbarp.powi(7) + 25f64.powi(7))).sqrt();
    let sl = 1.0 + 0.015 * (lbar - 50.0).powi(2) / (20.0 + (lbar - 50.0).powi(2)).sqrt();
    let sc = 1.0 + 0.045 * cbarp;
    let sh = 1.0 + 0.015 * cbarp * t;
    let rt = -(2.0 * dtheta * PI / 180.0).sin() * rc;
    ((dlp / (kl * sl)).powi(2)
        + (dcp / (kc * sc)).powi(2)
        + (dhp_big / (kh * sh)).powi(2)
        + rt * (dcp / (kc * sc)) * (dhp_big / (kh * sh)))
        .sqrt()
}

// ---- loudness (ITU-R BS.1770-4) ----

struct Biquad {
    b: [f64; 3],
    a: [f64; 2],
    z: [f64; 2],
}

impl Biquad {
    fn run(&mut self, x: f64) -> f64 {
        let y = self.b[0] * x + self.z[0];
        self.z[0] = self.b[1] * x - self.a[0] * y + self.z[1];
        self.z[1] = self.b[2] * x - self.a[1] * y;
        y
    }
}

/// The two K-weighting stages for any rate, from the filters' analogue definitions.
fn k_weighting(rate: f64) -> [Biquad; 2] {
    use std::f64::consts::PI;
    // stage 1: high shelf
    let (f0, g, q) = (1681.974450955533, 3.999843853973347, 0.7071752369554196);
    let k = (PI * f0 / rate).tan();
    let vh = 10f64.powf(g / 20.0);
    let vb = vh.powf(0.4996667741545416);
    let a0 = 1.0 + k / q + k * k;
    let s1 = Biquad {
        b: [(vh + vb * k / q + k * k) / a0, 2.0 * (k * k - vh) / a0, (vh - vb * k / q + k * k) / a0],
        a: [2.0 * (k * k - 1.0) / a0, (1.0 - k / q + k * k) / a0],
        z: [0.0; 2],
    };
    // stage 2: high-pass
    let (f0, q) = (38.13547087602444, 0.5003270373238773);
    let k = (PI * f0 / rate).tan();
    let a0 = 1.0 + k / q + k * k;
    let s2 = Biquad { b: [1.0, -2.0, 1.0], a: [2.0 * (k * k - 1.0) / a0, (1.0 - k / q + k * k) / a0], z: [0.0; 2] };
    [s1, s2]
}

/// Integrated loudness in LUFS of interleaved samples (channels weighted 1.0: L, R, C only).
pub fn loudness_lufs(samples: &[f32], channels: usize, rate: u32) -> f64 {
    let frames = samples.len() / channels;
    let block = (rate as f64 * 0.4) as usize;
    let step = (rate as f64 * 0.1) as usize;
    if frames < block {
        return f64::NEG_INFINITY;
    }
    // per-channel K-weighted squares
    let mut sq = vec![vec![0f64; frames]; channels];
    for c in 0..channels {
        let mut f = k_weighting(rate as f64);
        for i in 0..frames {
            let mut x = samples[i * channels + c] as f64;
            for st in f.iter_mut() {
                x = st.run(x);
            }
            sq[c][i] = x * x;
        }
    }
    let mut blocks = Vec::new();
    let mut s = 0;
    while s + block <= frames {
        let z: f64 = (0..channels).map(|c| sq[c][s..s + block].iter().sum::<f64>() / block as f64).sum();
        blocks.push(z);
        s += step;
    }
    let lk = |z: f64| -0.691 + 10.0 * z.log10();
    let gated: Vec<f64> = blocks.iter().copied().filter(|&z| lk(z) > -70.0).collect();
    if gated.is_empty() {
        return f64::NEG_INFINITY;
    }
    let rel = lk(gated.iter().sum::<f64>() / gated.len() as f64) - 10.0;
    let kept: Vec<f64> = gated.into_iter().filter(|&z| lk(z) > rel).collect();
    if kept.is_empty() { f64::NEG_INFINITY } else { lk(kept.iter().sum::<f64>() / kept.len() as f64) }
}

/// True peak in dBFS: the largest sample after 4x oversampling with a windowed-sinc filter.
pub fn true_peak_db(samples: &[f32], channels: usize) -> f64 {
    const TAPS: i32 = 16; // each side, in input samples
    let mut kernels = [[0f64; (2 * TAPS) as usize]; 4];
    for (ph, k) in kernels.iter_mut().enumerate() {
        let frac = ph as f64 / 4.0;
        for (j, v) in k.iter_mut().enumerate() {
            let x = j as f64 - (TAPS - 1) as f64 - frac;
            let sinc = if x == 0.0 { 1.0 } else { (std::f64::consts::PI * x).sin() / (std::f64::consts::PI * x) };
            let w = 0.5 * (1.0 + (std::f64::consts::PI * x / TAPS as f64).cos());
            *v = sinc * w;
        }
    }
    let frames = samples.len() / channels;
    let mut peak = 0f64;
    for c in 0..channels {
        let at = |i: i64| if i < 0 || i >= frames as i64 { 0.0 } else { samples[i as usize * channels + c] as f64 };
        for i in 0..frames as i64 {
            peak = peak.max(at(i).abs());
            for k in kernels.iter().skip(1) {
                let mut acc = 0.0;
                for (j, kv) in k.iter().enumerate() {
                    acc += kv * at(i + j as i64 - (TAPS as i64 - 1));
                }
                peak = peak.max(acc.abs());
            }
        }
    }
    20.0 * peak.max(1e-12).log10()
}

// ---- resampler quality ----

/// Level (dBFS RMS) of what's left in the output during the stretch of the 20 Hz to 40 kHz,
/// 10 s log sweep where the input is above `from_hz`: all of it is aliasing (the output rate's
/// Nyquist is below the input's frequency there).
pub fn sweep_alias_db(out: &[f32], rate: u32, from_hz: f64) -> f64 {
    let t0 = 10.0 * (from_hz / 20.0).ln() / 2000f64.ln();
    let (a, b) = (((t0 + 0.05) * rate as f64) as usize, (9.95 * rate as f64) as usize);
    if b <= a || out.len() < b {
        return 0.0;
    }
    let rms = (out[a..b].iter().map(|&x| (x as f64).powi(2)).sum::<f64>() / (b - a) as f64).sqrt();
    20.0 * rms.max(1e-12).log10()
}

/// THD+N in dB of a 1 kHz tone: the residual after fitting out the fundamental, against it.
pub fn thd_n_db(out: &[f32], rate: u32, f: f64) -> f64 {
    let skip = (0.25 * rate as f64) as usize;
    if out.len() < 2 * skip + 1000 {
        return 0.0;
    }
    let x = &out[skip..out.len() - skip];
    let w = 2.0 * std::f64::consts::PI * f / rate as f64;
    let (mut ss, mut cc, mut sc, mut xs, mut xc) = (0.0, 0.0, 0.0, 0.0, 0.0);
    for (i, &v) in x.iter().enumerate() {
        let (s, c) = (w * i as f64).sin_cos();
        ss += s * s;
        cc += c * c;
        sc += s * c;
        xs += v as f64 * s;
        xc += v as f64 * c;
    }
    let det = ss * cc - sc * sc;
    let (a, b) = ((xs * cc - xc * sc) / det, (xc * ss - xs * sc) / det);
    let (mut res, mut sig) = (0.0, 0.0);
    for (i, &v) in x.iter().enumerate() {
        let (s, c) = (w * i as f64).sin_cos();
        let fit = a * s + b * c;
        res += (v as f64 - fit).powi(2);
        sig += fit * fit;
    }
    10.0 * (res / sig).max(1e-30).log10()
}

pub fn f32le(bytes: &[u8]) -> Vec<f32> {
    bytes.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect()
}

/// Onsets (seconds) of the clicks in a mono signal: bursts that start with a sine from phase 0
/// (the corpus's A/V file). A burst is found where a sample first passes 0.2 after half a second
/// of quiet; its start is the straight line through that sample and the one before it, back to
/// zero, which for a sine starting at zero is its first sample to a hundredth.
pub fn click_onsets(x: &[f32], rate: u32) -> Vec<f64> {
    let mut out: Vec<f64> = Vec::new();
    for i in 1..x.len() {
        let t = i as f64 / rate as f64;
        if x[i].abs() > 0.2 && out.last().is_none_or(|&c| t - c > 0.5) {
            let (a, b) = (x[i - 1] as f64, x[i] as f64);
            let start = if (b - a).abs() > 1e-9 { i as f64 - b / (b - a) } else { i as f64 };
            out.push(start / rate as f64);
        }
    }
    out
}

/// PSNR and the largest absolute difference between two planes of 16-bit little-endian samples
/// (`peak` the full-scale value, 1023 for 10 bits); infinite PSNR when identical.
pub fn psnr16(a: &[u8], b: &[u8], peak: f64) -> (f64, u32) {
    let (mut sum, mut max, mut n) = (0f64, 0u32, 0u64);
    for (x, y) in a.as_chunks::<2>().0.iter().zip(b.as_chunks::<2>().0) {
        let d = (u16::from_le_bytes(*x) as i32 - u16::from_le_bytes(*y) as i32).unsigned_abs();
        sum += (d as f64) * (d as f64);
        max = max.max(d);
        n += 1;
    }
    if n == 0 || sum == 0.0 { (f64::INFINITY, max) } else { (10.0 * (peak * peak / (sum / n as f64)).log10(), max) }
}
