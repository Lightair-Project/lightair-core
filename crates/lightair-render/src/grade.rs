//! Colour grading as colourists do it: three wheels (lift for the shadows, gamma for the
//! midtones, gain for the highlights), each a colour push and a master, then curves (a master
//! curve and one per channel) through points, smooth and never folding back (monotone cubic).
//! An offset wheel shifts the whole picture; temperature, tint and contrast sit beside them.
//! The curves are baked into a 256-step table the compositor reads. Three more curves work on
//! colour: hue against hue (a colour moved towards another), hue against saturation and
//! brightness against saturation; their centre line, 0.5, changes nothing. A grade's curves can be
//! keyed as a whole set (`curve_keys`), blended point by point between keys.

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
    /// Hue (x, a turn round the colour wheel, red at both ends) against how far it is moved (y,
    /// 0.5 none, 0 half a turn one way, 1 half a turn the other).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hue_hue: Vec<(f32, f32)>,
    /// Hue against saturation (y 0.5 none, 0 takes the colour out, 1 doubles it).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hue_sat: Vec<(f32, f32)>,
    /// Brightness against saturation (y as above).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lum_sat: Vec<(f32, f32)>,
}

impl Curves {
    pub fn is_none(&self) -> bool {
        self.master.is_empty()
            && self.red.is_empty()
            && self.green.is_empty()
            && self.blue.is_empty()
            && !self.has_colour()
    }

    /// Any of the three colour curves is set.
    pub fn has_colour(&self) -> bool {
        !(self.hue_hue.is_empty() && self.hue_sat.is_empty() && self.lum_sat.is_empty())
    }

    /// Any of the brightness curves (master, red, green, blue) is set.
    pub fn has_rgb(&self) -> bool {
        !(self.master.is_empty() && self.red.is_empty() && self.green.is_empty() && self.blue.is_empty())
    }

    fn lists(&self) -> [(&Vec<(f32, f32)>, Kind); 7] {
        [
            (&self.master, Kind::Brightness),
            (&self.red, Kind::Brightness),
            (&self.green, Kind::Brightness),
            (&self.blue, Kind::Brightness),
            (&self.hue_hue, Kind::Hue),
            (&self.hue_sat, Kind::Hue),
            (&self.lum_sat, Kind::Level),
        ]
    }

    fn lists_mut(&mut self) -> [(&mut Vec<(f32, f32)>, Kind); 7] {
        [
            (&mut self.master, Kind::Brightness),
            (&mut self.red, Kind::Brightness),
            (&mut self.green, Kind::Brightness),
            (&mut self.blue, Kind::Brightness),
            (&mut self.hue_hue, Kind::Hue),
            (&mut self.hue_sat, Kind::Hue),
            (&mut self.lum_sat, Kind::Level),
        ]
    }
}

/// What a curve's points mean: brightness in and out (straight through when empty), a colour's
/// hue (going round) or a level, either against an amount (flat at 0.5 when empty).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Brightness,
    Hue,
    Level,
}

/// A set of curves at a moment in the clip (ms from its start).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CurveKey {
    pub at_ms: u64,
    pub curves: Curves,
}

/// What a grade touches: everything, the pixels of a colour range (a window on hue, saturation and
/// brightness, soft at its edges), or the inside of one of the clip's masks. The rest of the
/// picture is left as it was.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Limit {
    #[default]
    None,
    /// Hue (a turn, red at 0: a `lo` past `hi` goes round through red), saturation and
    /// brightness windows (each 0..1); `soft` (0..1) widens each window's edges; `invert` takes
    /// what's outside. `show` (never saved, drawn only by a renderer asked to show views) puts
    /// the matte on the stage, white where the grade applies.
    Range {
        hue: (f32, f32),
        sat: (f32, f32),
        lum: (f32, f32),
        #[serde(default)]
        soft: f32,
        #[serde(default)]
        invert: bool,
        #[serde(skip)]
        show: bool,
    },
    /// The clip's mask `mask` (by its id; the mask then limits the grade and does not cut the
    /// picture), its edge as soft as the mask's feather; `invert` takes what's outside it.
    Mask {
        mask: lightair_model::Id,
        #[serde(default)]
        invert: bool,
        #[serde(skip)]
        show: bool,
    },
}

impl Limit {
    pub fn is_none(&self) -> bool {
        matches!(self, Limit::None)
    }

    /// A range around a colour (r, g, b in 0..1): its hue, saturation and brightness with some
    /// room either side.
    pub fn around(rgb: [f32; 3]) -> Limit {
        let (mx, mn) = (rgb[0].max(rgb[1]).max(rgb[2]), rgb[0].min(rgb[1]).min(rgb[2]));
        let d = mx - mn;
        let mut h = if d < 1e-5 {
            0.0
        } else if mx == rgb[0] {
            ((rgb[1] - rgb[2]) / d).rem_euclid(6.0)
        } else if mx == rgb[1] {
            2.0 + (rgb[2] - rgb[0]) / d
        } else {
            4.0 + (rgb[0] - rgb[1]) / d
        };
        h /= 6.0;
        let s = if mx > 1e-5 { d / mx } else { 0.0 };
        let l = 0.299 * rgb[0] + 0.587 * rgb[1] + 0.114 * rgb[2];
        let w = |c: f32, r: f32| ((c - r).max(0.0), (c + r).min(1.0));
        Limit::Range {
            hue: ((h - 0.06).rem_euclid(1.0), (h + 0.06).rem_euclid(1.0)),
            sat: w(s, 0.35),
            lum: w(l, 0.4),
            soft: 0.3,
            invert: false,
            show: false,
        }
    }

    /// The same without its viewing aid.
    pub fn without_view(&self) -> Limit {
        match self.clone() {
            Limit::Range { hue, sat, lum, soft, invert, .. } => {
                Limit::Range { hue, sat, lum, soft, invert, show: false }
            }
            Limit::Mask { mask, invert, .. } => Limit::Mask { mask, invert, show: false },
            Limit::None => Limit::None,
        }
    }

    /// The matte view is on.
    pub fn shown(&self) -> bool {
        matches!(self, Limit::Range { show: true, .. } | Limit::Mask { show: true, .. })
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
    /// The curves keyed: sets of them at moments, blended between (when there are any they
    /// replace `curves`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub curve_keys: Vec<CurveKey>,
    /// What it touches.
    #[serde(default, skip_serializing_if = "Limit::is_none")]
    pub limit: Limit,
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
            && self.curve_keys.is_empty()
            && self.limit.is_none()
    }

    /// This grade with its curves as they are `at_ms` into the clip: the keyed sets blended (the
    /// first before the first key, the last after the last).
    pub fn at(&self, at_ms: u64) -> Grade {
        let mut g = self.clone();
        if let Some(c) = curves_at(&self.curve_keys, at_ms) {
            g.curves = c;
        }
        g.curve_keys.clear();
        g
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

/// Curves baked: two rows of 256 steps of RGBA. The first is each channel through the master
/// curve then its own (alpha unused); the second holds the colour curves: red the hue shift and
/// green the saturation change by hue, blue the saturation change by brightness (0.5: none).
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
    let mut rgba = Vec::with_capacity(256 * 8);
    for i in 0..256 {
        let v = master.at(i as f32 / 255.0);
        for ch in &chans {
            rgba.push((ch.at(v).clamp(0.0, 1.0) * 255.0).round() as u8);
        }
        rgba.push(255);
    }
    let colour = [
        Curve::of(&curves.hue_hue, Kind::Hue),
        Curve::of(&curves.hue_sat, Kind::Hue),
        Curve::of(&curves.lum_sat, Kind::Level),
    ];
    for i in 0..256 {
        for c in &colour {
            rgba.push((c.at(i as f32 / 255.0).clamp(0.0, 1.0) * 255.0).round() as u8);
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
        Curve::through(xs, ys)
    }

    /// A curve of `kind` through `points`: brightness as [`Curve::new`]; a colour curve is flat
    /// at 0.5 without points, a hue curve carries on round the ends (it is a circle), a level
    /// curve holds its end values.
    fn of(points: &[(f32, f32)], kind: Kind) -> Curve {
        if kind == Kind::Brightness {
            return Curve::new(points);
        }
        let mut p: Vec<(f32, f32)> = points.iter().map(|(x, y)| (x.clamp(0.0, 1.0), y.clamp(0.0, 1.0))).collect();
        p.sort_by(|a, b| a.0.total_cmp(&b.0));
        p.dedup_by(|b, a| (a.0 - b.0).abs() < 1e-4);
        if p.is_empty() {
            return Curve::through(vec![0.0, 1.0], vec![0.5, 0.5]);
        }
        if kind == Kind::Hue {
            let mut round: Vec<(f32, f32)> = p.iter().map(|(x, y)| (x - 1.0, *y)).collect();
            round.extend(p.iter().copied());
            round.extend(p.iter().map(|(x, y)| (x + 1.0, *y)));
            let (xs, ys) = round.into_iter().unzip();
            return Curve::through(xs, ys);
        }
        if p[0].0 > 1e-4 {
            p.insert(0, (0.0, p[0].1));
        }
        if p.last().is_some_and(|l| l.0 < 1.0 - 1e-4) {
            let y = p.last().unwrap().1;
            p.push((1.0, y));
        }
        let (xs, ys) = p.into_iter().unzip();
        Curve::through(xs, ys)
    }

    /// The monotone cubic through these points (x ascending).
    fn through(xs: Vec<f32>, ys: Vec<f32>) -> Curve {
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
        let x = x.clamp(self.xs[0].min(0.0), self.xs[self.xs.len() - 1].max(1.0));
        let i = self.xs.partition_point(|v| *v <= x).clamp(1, self.xs.len() - 1) - 1;
        let h = (self.xs[i + 1] - self.xs[i]).max(1e-6);
        let t = (x - self.xs[i]) / h;
        let (t2, t3) = (t * t, t * t * t);
        let (h00, h10, h01, h11) = (2.0 * t3 - 3.0 * t2 + 1.0, t3 - 2.0 * t2 + t, -2.0 * t3 + 3.0 * t2, t3 - t2);
        h00 * self.ys[i] + h10 * h * self.ms[i] + h01 * self.ys[i + 1] + h11 * h * self.ms[i + 1]
    }
}

/// The curves `at_ms` into the clip from its keyed sets: the one before blended with the one
/// after (point by point), or the first or last held outside them. `None` without keys.
pub fn curves_at(keys: &[CurveKey], at_ms: u64) -> Option<Curves> {
    let mut sorted: Vec<&CurveKey> = keys.iter().collect();
    sorted.sort_by_key(|k| k.at_ms);
    let first = *sorted.first()?;
    let last = *sorted.last()?;
    if at_ms <= first.at_ms {
        return Some(first.curves.clone());
    }
    if at_ms >= last.at_ms {
        return Some(last.curves.clone());
    }
    let i = sorted.partition_point(|k| k.at_ms <= at_ms) - 1;
    let (a, b) = (sorted[i], sorted[i + 1]);
    let t = (at_ms - a.at_ms) as f32 / (b.at_ms - a.at_ms).max(1) as f32;
    let mut out = a.curves.clone();
    let from = a.curves.lists();
    let to = b.curves.lists();
    for (n, (slot, kind)) in out.lists_mut().into_iter().enumerate() {
        *slot = blend(from[n].0, to[n].0, kind, t);
    }
    Some(out)
}

/// One curve blended into another: an empty one counts as the curve that changes nothing, the
/// one with fewer points gets points put on it until both have as many, then each point moves
/// from its place to the other's.
fn blend(a: &[(f32, f32)], b: &[(f32, f32)], kind: Kind, t: f32) -> Vec<(f32, f32)> {
    if a.is_empty() && b.is_empty() {
        return Vec::new();
    }
    let neutral = |kind| match kind {
        Kind::Brightness => vec![(0.0, 0.0), (1.0, 1.0)],
        _ => vec![(0.0, 0.5), (1.0, 0.5)],
    };
    let mut a = if a.is_empty() { neutral(kind) } else { a.to_vec() };
    let mut b = if b.is_empty() { neutral(kind) } else { b.to_vec() };
    a.sort_by(|p, q| p.0.total_cmp(&q.0));
    b.sort_by(|p, q| p.0.total_cmp(&q.0));
    fill(&mut a, b.len(), kind);
    fill(&mut b, a.len(), kind);
    a.iter().zip(&b).map(|(p, q)| (p.0 + (q.0 - p.0) * t, p.1 + (q.1 - p.1) * t)).collect()
}

/// Puts points on `points` (on the curve they make, in the widest gaps) until there are `n`.
fn fill(points: &mut Vec<(f32, f32)>, n: usize, kind: Kind) {
    while points.len() < n {
        let curve = Curve::of(points, kind);
        let mut best = (0usize, -1.0f32);
        for i in 0..points.len().saturating_sub(1) {
            let gap = points[i + 1].0 - points[i].0;
            if gap > best.1 {
                best = (i, gap);
            }
        }
        if best.1 <= 0.0 {
            // one point: another beside it
            let x = if points[0].0 < 0.5 { 1.0 } else { 0.0 };
            let y = curve.at(x);
            points.push((x, y));
            points.sort_by(|p, q| p.0.total_cmp(&q.0));
            continue;
        }
        let x = (points[best.0].0 + points[best.0 + 1].0) / 2.0;
        points.insert(best.0 + 1, (x, curve.at(x)));
    }
}
