//! What the colour bars should look like on an sRGB (BT.709-primaries) display, worked out from
//! the standards and nothing else, so the bench's reference doesn't take a BT.2020 or HDR file's
//! values "as they are".
//!
//! The bars are known R'G'B' signal values (`corpus::bars`). The reference follows the file's
//! path to the screen:
//!
//! 1. R'G'B' to Y'CbCr and back at the file's bit depth, range and matrix (ITU-R BT.2020 table 4
//!    and BT.709 table 3: `Kr`, `Kb`, narrow range 219/224 or full), so the quantisation of the
//!    file is part of the reference, as a perfect decoder sees it.
//! 2. The signal to light: for SDR the canvas's sRGB decoding (what Lightair documents; a pure
//!    2.4 power, BT.1886's display, is reported next to it); for PQ ITU-R BT.2100's PQ EOTF
//!    (SMPTE ST 2084, 10 000 nits); for HLG BT.2100's inverse OETF and its reference OOTF
//!    (system gamma 1.2 at a 1000-nit peak).
//! 3. HDR only: nits over BT.2408's 203-nit reference white, then the extended Reinhard curve on
//!    BT.2020 luminance with the content's peak (1000 nits when unknown) brought to white,
//!    which is the tone mapping Lightair documents (no standard fixes one).
//! 4. BT.2020 primaries to BT.709's: ITU-R BT.2087 section 3's linear matrix; out-of-gamut
//!    values clipped to 0..1 (what `convert.wgsl` does).
//! 5. The sRGB encoding, rounded to 8 bits.

/// BT.2087 matrix: linear BT.2020 RGB to linear BT.709 RGB.
const M2020_TO_709: [[f64; 3]; 3] =
    [[1.6605, -0.5876, -0.0728], [-0.1246, 1.1329, -0.0083], [-0.0182, -0.1006, 1.1187]];

/// BT.2020 luma coefficients.
const Y2020: [f64; 3] = [0.2627, 0.6780, 0.0593];

#[derive(Clone, Copy, Debug)]
pub enum Signal {
    /// BT.601, BT.709 or BT.2020 SDR.
    Sdr,
    Pq,
    Hlg,
}

#[derive(Clone, Copy, Debug)]
pub struct Spec {
    /// Luma coefficients (Kr, Kb) of the file's matrix.
    pub kr_kb: (f64, f64),
    pub full_range: bool,
    pub depth: u32,
    pub signal: Signal,
    /// The primaries are BT.2020's (converted to BT.709's for the display).
    pub bt2020: bool,
}

fn srgb_decode(v: f64) -> f64 {
    if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
}

fn srgb_encode(v: f64) -> f64 {
    let v = v.clamp(0.0, 1.0);
    if v <= 0.0031308 { v * 12.92 } else { 1.055 * v.powf(1.0 / 2.4) - 0.055 }
}

/// ST 2084 / BT.2100: signal (0..1) to nits.
fn pq_eotf(e: f64) -> f64 {
    let (m1, m2) = (2610.0 / 16384.0, 2523.0 / 4096.0 * 128.0);
    let (c1, c2, c3) = (3424.0 / 4096.0, 2413.0 / 4096.0 * 32.0, 2392.0 / 4096.0 * 32.0);
    let ep = e.clamp(0.0, 1.0).powf(1.0 / m2);
    10000.0 * ((ep - c1).max(0.0) / (c2 - c3 * ep)).powf(1.0 / m1)
}

/// BT.2100 HLG inverse OETF: signal to normalised scene light.
fn hlg_inverse_oetf(e: f64) -> f64 {
    let (a, b) = (0.17883277, 0.28466892);
    let c = 0.55991073;
    let e = e.clamp(0.0, 1.0);
    if e <= 0.5 { e * e / 3.0 } else { (((e - c) / a).exp() + b) / 12.0 }
}

/// The 8-bit display colour of a bar whose coded samples (as the file holds them, at its bit
/// depth) are `codes` = Y', Cb, Cr (`pure_gamma`: SDR decoded by a 2.4 power instead of the sRGB
/// curve). The codes are read from the file by a bit-exact decoder, so the reference doesn't
/// depend on how the encoder rounded.
pub fn display(spec: &Spec, codes: [u16; 3], pure_gamma: bool) -> [u8; 3] {
    let (kr, kb) = spec.kr_kb;
    let kg = 1.0 - kr - kb;
    let max = ((1u64 << spec.depth) - 1) as f64;
    let k = (1u64 << (spec.depth - 8)) as f64;
    let (qy, qcb, qcr) = (codes[0] as f64, codes[1] as f64, codes[2] as f64);
    // Y'CbCr to R'G'B' (BT.2020 table 4's equations inverted; narrow range 219/224, or full)
    let (y, cb, cr) = if spec.full_range {
        let mid = (1u64 << (spec.depth - 1)) as f64;
        (qy / max, (qcb - mid) / max, (qcr - mid) / max)
    } else {
        ((qy - 16.0 * k) / (219.0 * k), (qcb - 128.0 * k) / (224.0 * k), (qcr - 128.0 * k) / (224.0 * k))
    };
    let r = y + 2.0 * (1.0 - kr) * cr;
    let b = y + 2.0 * (1.0 - kb) * cb;
    let g = (y - kr * r - kb * b) / kg;
    let signal = [r, g, b];
    // signal to light
    let mut lin = match spec.signal {
        Signal::Sdr => {
            signal.map(|v| if pure_gamma { v.clamp(0.0, 1.0).powf(2.4) } else { srgb_decode(v.clamp(0.0, 1.0)) })
        }
        Signal::Pq | Signal::Hlg => {
            let nits = match spec.signal {
                Signal::Pq => signal.map(pq_eotf),
                _ => {
                    let s = signal.map(hlg_inverse_oetf);
                    let ys = (Y2020[0] * s[0] + Y2020[1] * s[1] + Y2020[2] * s[2]).max(1e-6);
                    s.map(|v| 1000.0 * ys.powf(1.2 - 1.0) * v)
                }
            };
            let l = nits.map(|n| (n / 203.0).max(0.0));
            let yl = Y2020[0] * l[0] + Y2020[1] * l[1] + Y2020[2] * l[2];
            if yl <= 0.0 {
                [0.0; 3]
            } else {
                let w = 1000.0 / 203.0;
                let yd = yl * (1.0 + yl / (w * w)) / (1.0 + yl);
                l.map(|v| v * yd / yl)
            }
        }
    };
    if spec.bt2020 {
        let m = M2020_TO_709;
        lin = [0, 1, 2].map(|i| m[i][0] * lin[0] + m[i][1] * lin[1] + m[i][2] * lin[2]);
    }
    lin.map(|v| (srgb_encode(v) * 255.0).round() as u8)
}
