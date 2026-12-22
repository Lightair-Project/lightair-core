//! Keyframes per property (CapCut's ◇ on every field): a clip's transform, filter, crop and
//! effect settings each change over time on keys of their own, eased between. A property
//! without keys keeps its one value. (Volume has its own keys, `Clip::volume_keys`.)
//!
//! Property names: "x", "y", "scale", "rotation", "opacity"; "brightness", "contrast",
//! "saturation", "temperature", "vignette", "blur"; "crop.l", "crop.t", "crop.r", "crop.b";
//! "fx.<id>.<setting>" (the clip's effect with that id); "key.similarity", "key.smoothness",
//! "key.spill", "key.low", "key.high", "key.softness" (its key); "mask.<id>.x", ".y", ".w",
//! ".h", ".rotation", ".feather", ".opacity" (its mask with that id); "tilt.x", "tilt.y" (its 3D
//! tilt); "speed" (a speed ramp); "grade.lift|gamma|gain|offset.r|g|b|master" (its grade's wheels) and "grade.temperature|tint|contrast";
//! text and shape properties
//! ([`Clip::content_at`]). Each key says how the value moves on to the next ([`Ease`]).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::sequence::{Clip, ClipEffect, Filter, Transform};

/// A property's value at a moment of a clip (ms from its start, timeline time), and how it
/// moves from there to the next key.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct Key {
    pub at_ms: u64,
    pub v: f32,
    #[serde(default, skip_serializing_if = "Ease::is_smooth")]
    pub ease: Ease,
}

impl Key {
    pub fn new(at_ms: u64, v: f32) -> Key {
        Key { at_ms, v, ease: Ease::Smooth }
    }
}

/// How a value moves from one key to the next.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Ease {
    /// Slow out of the key and slow into the next (what every key did before).
    #[default]
    Smooth,
    /// At an even pace.
    Linear,
    /// Holds its value, then jumps to the next key's.
    Hold,
    /// Slow out of the key, fast into the next.
    In,
    /// Fast out, slow into the next.
    Out,
    /// Slow out and slow in, more than `Smooth`.
    InOut,
    /// A curve through two handles, as CSS's `cubic-bezier`: time `x1`, `x2` in 0..1, the value's
    /// share `y1`, `y2` free (past 0..1 it overshoots).
    Bezier { x1: f32, y1: f32, x2: f32, y2: f32 },
}

impl Ease {
    pub const ALL: [(&'static str, Ease); 6] = [
        ("Smooth", Ease::Smooth),
        ("Linear", Ease::Linear),
        ("Hold", Ease::Hold),
        ("Ease in", Ease::In),
        ("Ease out", Ease::Out),
        ("Ease in and out", Ease::InOut),
    ];

    pub fn is_smooth(&self) -> bool {
        *self == Ease::Smooth
    }

    /// The value's share at time share `k` (both 0 at this key, 1 at the next).
    pub fn apply(self, k: f32) -> f32 {
        let k = k.clamp(0.0, 1.0);
        match self {
            Ease::Smooth => ease(k),
            Ease::Linear => k,
            Ease::Hold => {
                if k >= 1.0 {
                    1.0
                } else {
                    0.0
                }
            }
            Ease::In => bezier(0.42, 0.0, 1.0, 1.0, k),
            Ease::Out => bezier(0.0, 0.0, 0.58, 1.0, k),
            Ease::InOut => bezier(0.42, 0.0, 0.58, 1.0, k),
            Ease::Bezier { x1, y1, x2, y2 } => bezier(x1.clamp(0.0, 1.0), y1, x2.clamp(0.0, 1.0), y2, k),
        }
    }

    /// Its two handles, as a bezier (what an editor draws; `Hold` has none).
    pub fn handles(self) -> Option<(f32, f32, f32, f32)> {
        match self {
            Ease::Smooth => Some((0.333, 0.0, 0.667, 1.0)),
            Ease::Linear => Some((0.0, 0.0, 1.0, 1.0)),
            Ease::Hold => None,
            Ease::In => Some((0.42, 0.0, 1.0, 1.0)),
            Ease::Out => Some((0.0, 0.0, 0.58, 1.0)),
            Ease::InOut => Some((0.42, 0.0, 0.58, 1.0)),
            Ease::Bezier { x1, y1, x2, y2 } => Some((x1, y1, x2, y2)),
        }
    }
}

/// A cubic bezier from (0, 0) to (1, 1) through (x1, y1), (x2, y2): its y where its x is `x`.
fn bezier(x1: f32, y1: f32, x2: f32, y2: f32, x: f32) -> f32 {
    let t = bezier_t(x1 as f64, x2 as f64, x as f64);
    cubic(y1 as f64, y2 as f64, t) as f32
}

/// One coordinate of the curve at `t` (its ends at 0 and 1, its handles at `a` and `b`).
fn cubic(a: f64, b: f64, t: f64) -> f64 {
    let u = 1.0 - t;
    3.0 * u * u * t * a + 3.0 * u * t * t * b + t * t * t
}

/// The curve's t where its x (handles `x1`, `x2`) is `x`: Newton's steps, then halving if they
/// wander.
fn bezier_t(x1: f64, x2: f64, x: f64) -> f64 {
    let slope = |t: f64| {
        let u = 1.0 - t;
        3.0 * u * u * x1 + 6.0 * u * t * (x2 - x1) + 3.0 * t * t * (1.0 - x2)
    };
    let mut t = x;
    for _ in 0..12 {
        let d = cubic(x1, x2, t) - x;
        if d.abs() < 1e-9 {
            return t;
        }
        let s = slope(t);
        if s.abs() < 1e-9 {
            break;
        }
        t = (t - d / s).clamp(0.0, 1.0);
    }
    let (mut lo, mut hi) = (0.0f64, 1.0f64);
    t = x;
    for _ in 0..60 {
        let v = cubic(x1, x2, t);
        if (v - x).abs() < 1e-10 {
            break;
        }
        if v < x {
            lo = t;
        } else {
            hi = t;
        }
        t = (lo + hi) / 2.0;
    }
    t
}

impl Ease {
    /// It as a bezier's handles, exactly (`Smooth` is the cubic 3k² − 2k³: handles at a third
    /// and two thirds, level then level); `None` for `Linear` and `Hold`, which split as they are.
    fn exact_bezier(self) -> Option<(f64, f64, f64, f64)> {
        match self {
            Ease::Linear | Ease::Hold => None,
            Ease::Smooth => Some((1.0 / 3.0, 0.0, 2.0 / 3.0, 1.0)),
            Ease::In => Some((0.42, 0.0, 1.0, 1.0)),
            Ease::Out => Some((0.0, 0.0, 0.58, 1.0)),
            Ease::InOut => Some((0.42, 0.0, 0.58, 1.0)),
            Ease::Bezier { x1, y1, x2, y2 } => {
                Some((x1.clamp(0.0, 1.0) as f64, y1 as f64, x2.clamp(0.0, 1.0) as f64, y2 as f64))
            }
        }
    }

    /// The move cut at time share `at` (0..1): the eases of its two halves, each over its own
    /// span and values, that together trace exactly what it did (the curve split in two where it
    /// passes `at`, each half scaled to its own box).
    pub fn split(self, at: f32) -> (Ease, Ease) {
        let Some((x1, y1, x2, y2)) = self.exact_bezier() else { return (self, self) };
        let u = (at as f64).clamp(1e-6, 1.0 - 1e-6);
        let t = bezier_t(x1, x2, u);
        let lerp = |a: (f64, f64), b: (f64, f64)| (a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t);
        let (p0, p1, p2, p3) = ((0.0, 0.0), (x1, y1), (x2, y2), (1.0, 1.0));
        let (p01, p12, p23) = (lerp(p0, p1), lerp(p1, p2), lerp(p2, p3));
        let (p012, p123) = (lerp(p01, p12), lerp(p12, p23));
        let mid = lerp(p012, p123);
        // each half in its own box: x over its span, y over the values it moves between
        let boxed = |a: (f64, f64), b: (f64, f64), from: (f64, f64), to: (f64, f64)| -> Ease {
            let (w, h) = (to.0 - from.0, to.1 - from.1);
            if w.abs() < 1e-9 || h.abs() < 1e-6 {
                // (a half that ends where it starts: its own shape can't be scaled to a box)
                return Ease::Linear;
            }
            Ease::Bezier {
                x1: ((a.0 - from.0) / w) as f32,
                y1: ((a.1 - from.1) / h) as f32,
                x2: ((b.0 - from.0) / w) as f32,
                y2: ((b.1 - from.1) / h) as f32,
            }
        };
        (boxed(p01, p012, p0, mid), boxed(p123, p23, mid, p3))
    }
}

/// Keys by property.
pub type Anim = BTreeMap<String, Vec<Key>>;

pub const TRANSFORM: [&str; 5] = ["x", "y", "scale", "rotation", "opacity"];
pub const FILTER: [&str; 6] = ["brightness", "contrast", "saturation", "temperature", "vignette", "blur"];
pub const CROP: [&str; 4] = ["crop.l", "crop.t", "crop.r", "crop.b"];

/// Two keys this close (ms) are one.
const NEAR: u64 = 40;

fn ease(k: f32) -> f32 {
    let k = k.clamp(0.0, 1.0);
    k * k * (3.0 - 2.0 * k)
}

/// The value of `keys` at `at` (ms from the clip's start): held before the first and after the
/// last, between two keys by the first one's ease.
pub fn value(keys: &[Key], at: u64) -> Option<f32> {
    let (first, last) = (keys.first()?, keys.last()?);
    if at <= first.at_ms {
        return Some(first.v);
    }
    if at >= last.at_ms {
        return Some(last.v);
    }
    let i = keys.partition_point(|k| k.at_ms <= at);
    let (a, b) = (&keys[i - 1], &keys[i]);
    let k = a.ease.apply((at - a.at_ms) as f32 / (b.at_ms - a.at_ms).max(1) as f32);
    Some(a.v + (b.v - a.v) * k)
}

impl Clip {
    fn rel(&self, t: u64) -> u64 {
        t.saturating_sub(self.start_ms).min(self.len_ms())
    }

    /// The keys of property `p`.
    pub fn keys_of(&self, p: &str) -> &[Key] {
        self.anim.get(p).map_or(&[], Vec::as_slice)
    }

    /// Property `p` at timeline time `t`: its keys there, else `base`.
    pub fn prop_at(&self, p: &str, t: u64, base: f32) -> f32 {
        value(self.keys_of(p), t.saturating_sub(self.start_ms)).unwrap_or(base)
    }

    /// Whether property `p` has a key at `t`.
    pub fn has_key(&self, p: &str, t: u64) -> bool {
        let at = self.rel(t);
        self.keys_of(p).iter().any(|k| k.at_ms.abs_diff(at) < NEAR)
    }

    /// Sets property `p` at `t`: its key there (made if needed) when it has keys; false when it
    /// has none (the caller sets its one value).
    pub fn set_key(&mut self, p: &str, t: u64, v: f32) -> bool {
        self.migrate_keyframes();
        let at = self.rel(t);
        let Some(keys) = self.anim.get_mut(p).filter(|k| !k.is_empty()) else { return false };
        match keys.iter_mut().find(|k| k.at_ms.abs_diff(at) < NEAR) {
            Some(k) => k.v = v,
            None => {
                keys.push(Key::new(at, v));
                keys.sort_by_key(|k| k.at_ms);
            }
        }
        true
    }

    /// How property `p` moves on from its key at `t`; false when it has no key there.
    pub fn set_ease(&mut self, p: &str, t: u64, ease: Ease) -> bool {
        let at = self.rel(t);
        match self.anim.get_mut(p).and_then(|keys| keys.iter_mut().find(|k| k.at_ms.abs_diff(at) < NEAR)) {
            Some(k) => {
                k.ease = ease;
                true
            }
            None => false,
        }
    }

    /// A key for property `p` at `t` (its value there), or the one there taken away. Its value
    /// without keys is `base`; when the last key goes, that's the value it keeps.
    pub fn toggle_key(&mut self, p: &str, t: u64, base: &mut f32) {
        self.migrate_keyframes();
        let at = self.rel(t);
        let now = self.prop_at(p, t, *base);
        let keys = self.anim.entry(p.to_string()).or_default();
        match keys.iter().position(|k| k.at_ms.abs_diff(at) < NEAR) {
            Some(i) => {
                let gone = keys.remove(i);
                if keys.is_empty() {
                    *base = gone.v;
                    self.anim.remove(p);
                }
            }
            None => {
                keys.push(Key::new(at, now));
                keys.sort_by_key(|k| k.at_ms);
            }
        }
    }

    /// Where its keys are (ms from its start): every property's, its volume's.
    pub fn key_times(&self) -> Vec<u64> {
        let mut v: Vec<u64> =
            self.anim.values().flatten().map(|k| k.at_ms).chain(self.keyframes.iter().map(|k| k.at_ms)).collect();
        v.sort();
        v.dedup_by(|a, b| a.abs_diff(*b) < NEAR);
        v
    }

    /// Keyframes of the whole transform (the older kind) as keys per property.
    pub fn migrate_keyframes(&mut self) {
        if self.keyframes.is_empty() {
            return;
        }
        for (i, p) in TRANSFORM.iter().enumerate() {
            let keys = self.keyframes.iter().map(|k| Key::new(k.at_ms, transform_field(&k.transform, i))).collect();
            self.anim.insert(p.to_string(), keys);
        }
        if let Some(first) = self.keyframes.first() {
            self.transform = first.transform;
        }
        self.keyframes.clear();
    }

    /// Its filter at `t` (keyed settings at their values there).
    pub fn filter_at(&self, t: u64) -> Filter {
        let f = self.filter;
        Filter {
            brightness: self.prop_at("brightness", t, f.brightness),
            contrast: self.prop_at("contrast", t, f.contrast),
            saturation: self.prop_at("saturation", t, f.saturation),
            temperature: self.prop_at("temperature", t, f.temperature),
            vignette: self.prop_at("vignette", t, f.vignette),
            blur: self.prop_at("blur", t, f.blur),
        }
    }

    /// Its crop at `t`.
    pub fn crop_at(&self, t: u64) -> (f32, f32, f32, f32) {
        let c = self.crop;
        (
            self.prop_at("crop.l", t, c.0),
            self.prop_at("crop.t", t, c.1),
            self.prop_at("crop.r", t, c.2),
            self.prop_at("crop.b", t, c.3),
        )
    }

    /// Its grade at `t` (the wheels keyed at their values there).
    pub fn grade_at(&self, t: u64) -> Option<crate::grade::Grade> {
        // (its keyed sets of curves blended to now)
        let mut g = self.grade.as_ref()?.at(t.saturating_sub(self.start_ms));
        for (name, w) in
            [("lift", &mut g.lift), ("gamma", &mut g.gamma), ("gain", &mut g.gain), ("offset", &mut g.offset)]
        {
            w.r = self.prop_at(&format!("grade.{name}.r"), t, w.r);
            w.g = self.prop_at(&format!("grade.{name}.g"), t, w.g);
            w.b = self.prop_at(&format!("grade.{name}.b"), t, w.b);
            w.master = self.prop_at(&format!("grade.{name}.master"), t, w.master);
        }
        g.temperature = self.prop_at("grade.temperature", t, g.temperature);
        g.tint = self.prop_at("grade.tint", t, g.tint);
        g.contrast = self.prop_at("grade.contrast", t, g.contrast);
        Some(g)
    }

    /// Its 3D tilt at `t` (degrees).
    pub fn tilt_at(&self, t: u64) -> (f32, f32) {
        (self.prop_at("tilt.x", t, self.tilt.0), self.prop_at("tilt.y", t, self.tilt.1))
    }

    /// Its key at `t` (keyed numbers at their values there).
    pub fn key_at(&self, t: u64) -> Option<crate::sequence::Keyer> {
        use crate::sequence::Keyer;
        Some(match self.key? {
            Keyer::Chroma { color, similarity, smoothness, spill, wrap, clip_black, clip_white, view } => {
                Keyer::Chroma {
                    color,
                    similarity: self.prop_at("key.similarity", t, similarity),
                    smoothness: self.prop_at("key.smoothness", t, smoothness),
                    spill: self.prop_at("key.spill", t, spill),
                    wrap: self.prop_at("key.wrap", t, wrap),
                    clip_black: self.prop_at("key.clip_black", t, clip_black),
                    clip_white: self.prop_at("key.clip_white", t, clip_white),
                    view,
                }
            }
            Keyer::Luma { low, high, softness } => Keyer::Luma {
                low: self.prop_at("key.low", t, low),
                high: self.prop_at("key.high", t, high),
                softness: self.prop_at("key.softness", t, softness),
            },
        })
    }

    /// Its masks at `t` (keyed numbers at their values there).
    pub fn masks_at(&self, t: u64) -> Vec<crate::sequence::Mask> {
        let mut out = self.masks.clone();
        for m in &mut out {
            let p = |f: &str| format!("mask.{}.{f}", m.id);
            m.x = self.prop_at(&p("x"), t, m.x);
            m.y = self.prop_at(&p("y"), t, m.y);
            m.w = self.prop_at(&p("w"), t, m.w);
            m.h = self.prop_at(&p("h"), t, m.h);
            m.rotation = self.prop_at(&p("rotation"), t, m.rotation);
            m.feather = self.prop_at(&p("feather"), t, m.feather);
            m.opacity = self.prop_at(&p("opacity"), t, m.opacity);
        }
        out
    }

    /// What it draws at `t` (text and shape properties keyed at their values there): a text's
    /// `text.size`, `text.width`, `text.color.r|g|b` (0..255), `text.background` (the box's
    /// opacity); a shape's `shape.width`, `shape.height`, `shape.radius`, `shape.fill` (its
    /// opacity), `shape.fill.r|g|b`, `shape.stroke` (its width), `shape.stroke.r|g|b`.
    pub fn content_at(&self, t: u64) -> Option<crate::sequence::Content> {
        use crate::sequence::Content;
        let colour = |name: &str, c: u32| -> u32 {
            let ch = |k: &str, shift: u32| {
                self.prop_at(&format!("{name}.{k}"), t, ((c >> shift) & 255) as f32).round().clamp(0.0, 255.0) as u32
            };
            (ch("r", 16) << 16) | (ch("g", 8) << 8) | ch("b", 0)
        };
        Some(match self.content.clone()? {
            Content::Text(mut s) => {
                s.size = self.prop_at("text.size", t, s.size).max(1.0);
                s.width = self.prop_at("text.width", t, s.width).max(1.0);
                s.color = colour("text.color", s.color);
                if let Some((c, a)) = s.background {
                    s.background = Some((c, self.prop_at("text.background", t, a).clamp(0.0, 1.0)));
                }
                Content::Text(s)
            }
            Content::Shape(mut s) => {
                s.width = self.prop_at("shape.width", t, s.width).max(1.0);
                s.height = self.prop_at("shape.height", t, s.height).max(1.0);
                s.radius = self.prop_at("shape.radius", t, s.radius).max(0.0);
                if let Some((c, a)) = s.fill {
                    s.fill = Some((colour("shape.fill", c), self.prop_at("shape.fill", t, a).clamp(0.0, 1.0)));
                }
                if let Some((c, w)) = s.stroke {
                    s.stroke = Some((colour("shape.stroke", c), self.prop_at("shape.stroke", t, w).max(0.0)));
                }
                Content::Shape(s)
            }
        })
    }

    /// Its effects at `t` (keyed settings at their values there).
    pub fn effects_at(&self, t: u64) -> Vec<ClipEffect> {
        let mut out = self.effects.clone();
        for e in out.iter_mut() {
            let prefix = format!("fx.{}.", e.id);
            for (p, keys) in self.anim.range(prefix.clone()..) {
                let Some(setting) = p.strip_prefix(&prefix) else { break };
                if let Some(v) = value(keys, t.saturating_sub(self.start_ms)) {
                    e.settings.insert(setting.to_string(), serde_json::json!(v));
                }
            }
        }
        out
    }

    /// Its keys moved by `by` ms (its start moved the other way: they stay put on the timeline).
    pub(crate) fn shift_keys(&mut self, by: i64) {
        for keys in self.anim.values_mut() {
            for k in keys.iter_mut() {
                k.at_ms = (k.at_ms as i64 + by).max(0) as u64;
            }
        }
    }

    /// Its keys cut at `cut` (ms from its start): those before, and those after (from the cut),
    /// each side with a key at the cut holding the value there.
    pub(crate) fn split_keys(&self, cut: u64) -> (Anim, Anim) {
        let (mut before, mut after) = (Anim::new(), Anim::new());
        for (p, keys) in &self.anim {
            let here = value(keys, cut).unwrap_or(0.0);
            let mut b: Vec<Key> = keys.iter().filter(|k| k.at_ms < cut).copied().collect();
            // the move the cut falls in, split so both halves trace it exactly
            let next = keys.iter().find(|k| k.at_ms > cut);
            let (left, right) = match (b.last(), next) {
                (Some(a), Some(n)) => a.ease.split((cut - a.at_ms) as f32 / (n.at_ms - a.at_ms) as f32),
                _ => (Ease::Smooth, keys.iter().find(|k| k.at_ms == cut).map_or(Ease::Smooth, |k| k.ease)),
            };
            if let (Some(last), Some(_)) = (b.last_mut(), next) {
                last.ease = left;
            }
            // a key on the cut itself carries on as it did
            let right = keys.iter().find(|k| k.at_ms == cut).map_or(right, |k| k.ease);
            b.push(Key::new(cut, here));
            let mut a = vec![Key { at_ms: 0, v: here, ease: right }];
            a.extend(keys.iter().filter(|k| k.at_ms > cut).map(|k| Key { at_ms: k.at_ms - cut, ..*k }));
            before.insert(p.clone(), b);
            after.insert(p.clone(), a);
        }
        (before, after)
    }
}

/// The slowest and fastest a clip plays (pictures and sound alike).
pub const SPEED_MIN: f32 = 0.1;
pub const SPEED_MAX: f32 = 16.0;

impl Clip {
    /// Whether its speed changes along it (keys on `speed`, timeline ms from its start, eased
    /// as any key): a speed ramp. Its length then follows from the curve.
    pub fn speed_ramped(&self) -> bool {
        !self.keys_of("speed").is_empty()
    }

    /// Its speed `rel` ms into it.
    pub fn speed_at_rel(&self, rel: f64) -> f64 {
        let keys = self.keys_of("speed");
        let clamp = |v: f32| v.clamp(SPEED_MIN, SPEED_MAX) as f64;
        match (keys.first(), keys.last()) {
            (None, _) | (_, None) => clamp(self.speed),
            (Some(f), _) if rel <= f.at_ms as f64 => clamp(f.v),
            (_, Some(l)) if rel >= l.at_ms as f64 => clamp(l.v),
            _ => {
                let i = keys.partition_point(|k| (k.at_ms as f64) <= rel);
                let (a, b) = (&keys[i - 1], &keys[i]);
                let k = a.ease.apply(((rel - a.at_ms as f64) / (b.at_ms - a.at_ms).max(1) as f64) as f32);
                clamp(a.v + (b.v - a.v) * k)
            }
        }
    }

    /// How far its medium has played (ms) `rel` ms into it.
    pub fn advance(&self, rel: f64) -> f64 {
        let rel = rel.max(0.0);
        if !self.speed_ramped() {
            return rel * self.speed.max(0.05) as f64;
        }
        let keys = self.keys_of("speed");
        // constant before the first key and after the last; between keys, Simpson's rule
        let mut edges: Vec<f64> = vec![0.0];
        edges.extend(keys.iter().map(|k| k.at_ms as f64).filter(|t| *t > 0.0 && *t < rel));
        edges.push(rel);
        edges
            .windows(2)
            .map(|w| {
                let (a, b) = (w[0], w[1]);
                const N: usize = 64;
                let h = (b - a) / N as f64;
                (0..=N)
                    .map(|i| {
                        let wgt = if i == 0 || i == N {
                            1.0
                        } else if i % 2 == 1 {
                            4.0
                        } else {
                            2.0
                        };
                        wgt * self.speed_at_rel(a + h * i as f64)
                    })
                    .sum::<f64>()
                    * h
                    / 3.0
            })
            .sum()
    }

    /// How far into it (ms) its medium has played `src` ms (the inverse of [`Clip::advance`]).
    pub fn rel_of(&self, src: f64) -> f64 {
        if !self.speed_ramped() {
            return src / self.speed.max(0.05) as f64;
        }
        let (mut lo, mut hi) = (0.0f64, src.max(0.0) / SPEED_MIN as f64 + 1.0);
        for _ in 0..48 {
            let mid = (lo + hi) / 2.0;
            if self.advance(mid) < src {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        (lo + hi) / 2.0
    }
}

/// A transform's field by its place in [`TRANSFORM`].
pub fn transform_field(t: &Transform, i: usize) -> f32 {
    match i {
        0 => t.x,
        1 => t.y,
        2 => t.scale,
        3 => t.rotation,
        _ => t.opacity,
    }
}

pub fn set_transform_field(t: &mut Transform, i: usize, v: f32) {
    match i {
        0 => t.x = v,
        1 => t.y = v,
        2 => t.scale = v,
        3 => t.rotation = v,
        _ => t.opacity = v,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[allow(unused_imports)]
    use crate::sequence::Project;
    use lightair_model::Id;

    #[test]
    fn properties_key_on_their_own() {
        let mut c = Clip::new(Id::nil(), 1_000, 4_000);
        // scale keyed: 1 at the start, 2 at 2 s in; x isn't
        let mut base = c.transform.scale;
        c.toggle_key("scale", 1_000, &mut base);
        assert!(c.set_key("scale", 3_000, 2.0));
        assert!(!c.set_key("x", 3_000, 50.0), "x has no keys: it keeps one value");
        assert_eq!(c.transform_at(2_000).scale, 1.5, "halfway, eased");
        assert_eq!(c.transform_at(4_000).scale, 2.0);
        assert!(c.has_key("scale", 3_000) && !c.has_key("scale", 2_000));
        // the brightness keyed apart from it
        let mut b = c.filter.brightness;
        c.toggle_key("brightness", 1_000, &mut b);
        c.set_key("brightness", 5_000, 0.5);
        assert!((c.filter_at(3_000).brightness - 0.25).abs() < 1e-6);
        assert_eq!(c.key_times(), vec![0, 2_000, 4_000]);
        // the last key taken away: its value stays
        let mut s = c.transform.scale;
        c.toggle_key("scale", 3_000, &mut s);
        c.toggle_key("scale", 1_000, &mut s);
        assert!(c.keys_of("scale").is_empty() && s == 1.0);
    }

    #[test]
    fn effect_keys_stay_with_their_effect() {
        use crate::sequence::{ClipEffect, Track, TrackKind};
        let mut c = Clip::new(Id::nil(), 0, 4_000);
        c.effects = vec![ClipEffect::new("fx.a", Default::default()), ClipEffect::new("fx.b", Default::default())];
        let key = format!("fx.{}.amount", c.effects[1].id);
        let mut base = 0.0;
        c.toggle_key(&key, 0, &mut base);
        c.set_key(&key, 4_000, 1.0);
        // moved first: its keys go with it
        c.effects.swap(0, 1);
        let at = |c: &Clip| {
            c.effects_at(4_000)
                .iter()
                .map(|e| (e.kind.clone(), e.settings.get("amount").and_then(|v| v.as_f64())))
                .collect::<Vec<_>>()
        };
        assert_eq!(at(&c), vec![("fx.b".to_string(), Some(1.0)), ("fx.a".to_string(), None)]);
        // keys from before effects had ids ("fx.<place>.…") are named for theirs
        let mut old = Clip::new(Id::nil(), 0, 4_000);
        old.effects = c.effects.clone();
        old.anim.insert("fx.0.amount".into(), vec![Key { at_ms: 0, v: 0.5, ease: Default::default() }]);
        let mut seq_project = Project::new("", (640, 360), 30);
        let mut seq = seq_project.first_mut();
        seq.tracks = vec![Track { clips: vec![old], ..Track::empty(TrackKind::Video) }];
        seq.name_effect_keys();
        let named = format!("fx.{}.amount", seq.tracks[0].clips[0].effects[0].id);
        assert!(seq.tracks[0].clips[0].anim.contains_key(&named));
    }

    #[test]
    fn whole_transform_keyframes_become_keys() {
        use crate::sequence::Keyframe;
        let mut c = Clip::new(Id::nil(), 0, 4_000);
        c.keyframes = vec![
            Keyframe { at_ms: 0, transform: Transform { x: 0.0, ..Transform::default() } },
            Keyframe { at_ms: 4_000, transform: Transform { x: 400.0, ..Transform::default() } },
        ];
        let before = c.transform_at(1_000);
        c.migrate_keyframes();
        assert!(c.keyframes.is_empty());
        assert_eq!(c.transform_at(1_000), before);
    }
}
