//! Colour grading as colourists do it: three wheels (lift for the shadows, gamma for the
//! midtones, gain for the highlights), each a colour push and a master, then curves (a master
//! curve and one per channel) through points, smooth and never folding back (monotone cubic).
//! An offset wheel shifts the whole picture; temperature, tint and contrast sit beside them.
//! The curves are baked into a 256-step table the compositor reads.

use serde::{Deserialize, Serialize};

/// One wheel: a colour push (red, green, blue, each about −1..1) and a master (brightness).
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct Wheel {
    #[serde(default)]
    pub r: f32,
    #[serde(default)]
    pub g: f32,
    #[serde(default)]
    pub b: f32,
    #[serde(default)]
    pub master: f32,
}

impl Wheel {
    pub fn is_zero(&self) -> bool {
        *self == Wheel::default()
    }

    /// Each channel's amount: its push plus the master.
    pub fn channels(&self) -> [f32; 3] {
        [self.r + self.master, self.g + self.master, self.b + self.master]
    }
}

/// Curves through points (x, y in 0..1, in order of x); an empty curve leaves its channel as
/// it is. The master applies first, then each channel's.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Curves {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub master: Vec<(f32, f32)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub red: Vec<(f32, f32)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub green: Vec<(f32, f32)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blue: Vec<(f32, f32)>,
}

impl Curves {
    pub fn is_none(&self) -> bool {
        self.master.is_empty() && self.red.is_empty() && self.green.is_empty() && self.blue.is_empty()
    }
}

/// A clip's grade: the wheels, temperature, tint and contrast, then the curves. Keyable as
/// `grade.lift.r|g|b|master`, `grade.gamma.…`, `grade.gain.…`, `grade.offset.…`, and
/// `grade.temperature|tint|contrast` (each about −1..1).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Grade {
    #[serde(default, skip_serializing_if = "Wheel::is_zero")]
    pub lift: Wheel,
    #[serde(default, skip_serializing_if = "Wheel::is_zero")]
    pub gamma: Wheel,
    #[serde(default, skip_serializing_if = "Wheel::is_zero")]
    pub gain: Wheel,
    /// Shifts the whole picture's colour (and with its master, brightness) at once.
    #[serde(default, skip_serializing_if = "Wheel::is_zero")]
    pub offset: Wheel,
    /// Cooler (negative) to warmer (positive).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub temperature: f32,
    /// Towards green (negative) or magenta (positive).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub tint: f32,
    /// Darks darker and lights lighter (positive) around middle grey.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub contrast: f32,
    #[serde(default, skip_serializing_if = "Curves::is_none")]
    pub curves: Curves,
}

fn is_zero(v: &f32) -> bool {
    *v == 0.0
}

/// Middle grey in the space the wheels work in.
pub const PIVOT: f32 = 0.435;

impl Grade {
    pub fn is_none(&self) -> bool {
        self.lift.is_zero()
            && self.gamma.is_zero()
            && self.gain.is_zero()
            && self.offset.is_zero()
            && self.temperature == 0.0
            && self.tint == 0.0
            && self.contrast == 0.0
            && self.curves.is_none()
    }

    /// Each channel's gain from temperature (red against blue) and tint (green against magenta).
    pub fn balance(&self) -> [f32; 3] {
        let (t, m) = (self.temperature * 0.2, self.tint * 0.2);
        [(1.0 + t) * (1.0 + m * 0.5), 1.0 - m, (1.0 - t) * (1.0 + m * 0.5)]
    }

    /// A channel value (0..1) through the grade: offset, temperature and tint, then lifted (the
    /// blacks raised or lowered, white held), gained (white scaled, black held), gamma'd (the
    /// middle bent, both ends held), and last contrast around middle grey. The compositor's
    /// shader does the same.
    pub fn wheels(&self, c: usize, v: f32) -> f32 {
        let (l, g, gm) = (self.lift.channels()[c], self.gain.channels()[c], self.gamma.channels()[c]);
        let v = (v + self.offset.channels()[c]) * self.balance()[c];
        let v = v * (1.0 + g) + l * (1.0 - v);
        let v = v.max(0.0).powf(1.0 / (1.0 + gm).max(0.1));
        (v - PIVOT) * (1.0 + self.contrast) + PIVOT
    }
}

/// Curves baked: 256 steps of RGBA (alpha unused), each channel through the master curve then
/// its own.
#[derive(Debug, Clone, PartialEq)]
pub struct CurveTable {
    pub rgba: Vec<u8>,
    /// What it was made from (the same curves give the same number).
    pub id: u64,
}

/// The table for `curves`; `None` when they leave everything as it is.
pub fn table(curves: &Curves) -> Option<CurveTable> {
    use std::hash::{Hash, Hasher};
    if curves.is_none() {
        return None;
    }
    let master = Curve::new(&curves.master);
    let chans = [Curve::new(&curves.red), Curve::new(&curves.green), Curve::new(&curves.blue)];
    let mut rgba = Vec::with_capacity(256 * 4);
    for i in 0..256 {
        let v = master.at(i as f32 / 255.0);
        for ch in &chans {
            rgba.push((ch.at(v).clamp(0.0, 1.0) * 255.0).round() as u8);
        }
        rgba.push(255);
    }
    let mut h = std::collections::hash_map::DefaultHasher::new();
    rgba.hash(&mut h);
    Some(CurveTable { rgba, id: h.finish() })
}

/// A monotone cubic through points (Fritsch and Carlson's slopes): smooth, never overshooting
/// between points or folding back; from (0, 0) to (1, 1) unless points are put there. Without
/// points: straight through.
struct Curve {
    xs: Vec<f32>,
    ys: Vec<f32>,
    ms: Vec<f32>,
}

impl Curve {
    fn new(points: &[(f32, f32)]) -> Curve {
        let mut p: Vec<(f32, f32)> = points.iter().map(|(x, y)| (x.clamp(0.0, 1.0), y.clamp(0.0, 1.0))).collect();
        p.sort_by(|a, b| a.0.total_cmp(&b.0));
        p.dedup_by(|b, a| (a.0 - b.0).abs() < 1e-4);
        if p.is_empty() {
            p = vec![(0.0, 0.0), (1.0, 1.0)];
        }
        // black and white stay put unless the user moved them
        if p[0].0 > 1e-4 {
            p.insert(0, (0.0, 0.0));
        }
        if p.last().is_some_and(|l| l.0 < 1.0 - 1e-4) {
            p.push((1.0, 1.0));
        }
        let (xs, ys): (Vec<f32>, Vec<f32>) = p.into_iter().unzip();
        let n = xs.len();
        let d: Vec<f32> = (0..n - 1).map(|i| (ys[i + 1] - ys[i]) / (xs[i + 1] - xs[i]).max(1e-6)).collect();
        let mut ms = vec![0f32; n];
        if n == 2 {
            ms = vec![d[0], d[0]];
        } else {
            ms[0] = d[0];
            ms[n - 1] = d[n - 2];
            for i in 1..n - 1 {
                ms[i] = if d[i - 1] * d[i] <= 0.0 { 0.0 } else { (d[i - 1] + d[i]) / 2.0 };
            }
            for i in 0..n - 1 {
                if d[i] == 0.0 {
                    ms[i] = 0.0;
                    ms[i + 1] = 0.0;
                    continue;
                }
                let (a, b) = (ms[i] / d[i], ms[i + 1] / d[i]);
                let s = a * a + b * b;
                if s > 9.0 {
                    let t = 3.0 / s.sqrt();
                    ms[i] = t * a * d[i];
                    ms[i + 1] = t * b * d[i];
                }
            }
        }
        Curve { xs, ys, ms }
    }

    fn at(&self, x: f32) -> f32 {
        let x = x.clamp(0.0, 1.0);
        let i = self.xs.partition_point(|v| *v <= x).clamp(1, self.xs.len() - 1) - 1;
        let h = (self.xs[i + 1] - self.xs[i]).max(1e-6);
        let t = (x - self.xs[i]) / h;
        let (t2, t3) = (t * t, t * t * t);
        let (h00, h10, h01, h11) = (2.0 * t3 - 3.0 * t2 + 1.0, t3 - 2.0 * t2 + t, -2.0 * t3 + 3.0 * t2, t3 - t2);
        h00 * self.ys[i] + h10 * h * self.ms[i] + h01 * self.ys[i + 1] + h11 * h * self.ms[i + 1]
    }
}
