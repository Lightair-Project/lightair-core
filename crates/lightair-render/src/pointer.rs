//! The pointer through a take, from its input log: smoothed on a spring stepped on a fixed clock
//! (the same path every render), its shape, its tilt from its speed, and the clicks to draw.

use lightair_store::input_log::{Entry, Log};

use crate::compose::PointerDraw;

const HZ: f64 = 240.0;
/// How long a click's effect lasts.
pub const CLICK_MS: u64 = 450;

pub struct Track {
    /// (x, y) as fractions of the screen, and the x velocity (fractions/s), at 240 Hz.
    samples: Vec<(f32, f32, f32)>,
    shapes: Vec<(u64, u8)>,
    clicks: Vec<(u64, f32, f32)>,
    /// Times the pointer moved by a visible amount (ms), and keys went down.
    moved: Vec<u64>,
    keys: Vec<u64>,
    idle_hide: bool,
    idle_ms: u64,
    hide_typing: bool,
    tilts: bool,
    /// Stretches (source ms) where the pointer and its clicks are hidden by choice.
    hidden: Vec<(u64, u64)>,
}

/// Still this long (ms) and the pointer starts to fade, over [`FADE_MS`].
const IDLE_MS: u64 = 2_000;
const FADE_MS: u64 = 300;
/// The pointer comes back over this long (ms) after a stretch hidden by choice.
const HIDE_FADE_MS: u64 = 160;
/// A key held the pointer away for this long after it (ms).
const TYPING_MS: u64 = 1_200;

fn spring(x: f32, v: f32, target: f32, omega: f32, dt: f32) -> (f32, f32) {
    let f = 1.0 + 2.0 * dt * omega;
    let oo = omega * omega;
    let (hoo, hhoo) = (dt * oo, dt * dt * oo);
    let inv = 1.0 / (f + hhoo);
    ((f * x + dt * v + hhoo * target) * inv, (v + hoo * (target - x)) * inv)
}

impl Track {
    /// The pointer of a take `duration_ms` long; `smoothing` 0 exact .. 1 a slow glide.
    pub fn build(log: &Log, duration_ms: u64, smoothing: f32) -> Track {
        Self::build_with(log, duration_ms, &crate::edit::Pointer { smoothing, ..Default::default() })
    }

    /// The pointer as the take's pointer settings say (smoothing, hiding when idle or typing).
    pub fn build_with(log: &Log, duration_ms: u64, settings: &crate::edit::Pointer) -> Track {
        let smoothing = settings.smoothing;
        let (mut ox, mut oy, mut w, mut h) = (0.0, 0.0, 1.0, 1.0);
        for r in &log.records {
            match r.entry {
                Entry::Display { x, y } => (ox, oy) = (x, y),
                Entry::DisplaySize { w: dw, h: dh } => (w, h) = (dw.max(1.0), dh.max(1.0)),
                _ => {}
            }
        }
        let norm = |x: f32, y: f32| ((x - ox) / w, (y - oy) / h);
        let mut shapes = Vec::new();
        let mut clicks = Vec::new();
        let mut moved = Vec::new();
        let mut keys = Vec::new();
        let mut last = (f32::NAN, f32::NAN);
        for r in &log.records {
            let t = r.at.as_millis() as u64;
            match r.entry {
                Entry::Move { x, y } => {
                    // the hand's tremor isn't movement: a few points or more is
                    if !last.0.is_finite() || (x - last.0).abs() + (y - last.1).abs() > 3.0 {
                        moved.push(t);
                        last = (x, y);
                    }
                }
                Entry::KeyDown { .. } => keys.push(t),
                Entry::Shape(s) => shapes.push((t, s)),
                Entry::Down { x, y, .. } => {
                    let p = norm(x, y);
                    clicks.push((t, p.0, p.1));
                }
                _ => {}
            }
        }
        let omega = 60.0 - 52.0 * smoothing.clamp(0.0, 1.0);
        let n = (duration_ms as f64 / 1000.0 * HZ).ceil() as usize + 1;
        let dt = (1.0 / HZ) as f32;
        let mut samples = Vec::with_capacity(n);
        let moves: Vec<(f64, f32, f32)> = log
            .records
            .iter()
            .filter_map(|r| match r.entry {
                Entry::Move { x, y } => Some((r.at.as_secs_f64(), x, y)),
                _ => None,
            })
            .collect();
        let mut next = 0;
        let mut state: Option<(f32, f32, f32, f32)> = None;
        for i in 0..n {
            let at = i as f64 / HZ;
            // the moves either side of this moment (one walk through the log)
            while next < moves.len() && moves[next].0 <= at {
                next += 1;
            }
            let Some(before) = next.checked_sub(1).map(|k| moves[k]) else {
                samples.push((f32::NAN, f32::NAN, 0.0));
                continue;
            };
            let raw = match moves.get(next) {
                Some(after) if after.0 > before.0 => {
                    let k = ((at - before.0) / (after.0 - before.0)) as f32;
                    (before.1 + (after.1 - before.1) * k, before.2 + (after.2 - before.2) * k)
                }
                _ => (before.1, before.2),
            };
            let (tx, ty) = norm(raw.0, raw.1);
            let (x, y, vx, vy) = state.unwrap_or((tx, ty, 0.0, 0.0));
            let (nx, nvx) = spring(x, vx, tx, omega, dt);
            let (ny, nvy) = spring(y, vy, ty, omega, dt);
            state = Some((nx, ny, nvx, nvy));
            samples.push((nx, ny, nvx));
        }
        Track {
            samples,
            shapes,
            clicks,
            moved,
            keys,
            idle_hide: settings.idle_hide,
            idle_ms: if settings.idle_s > 0.0 { (settings.idle_s * 1000.0) as u64 } else { IDLE_MS },
            hide_typing: settings.hide_typing,
            tilts: settings.tilt,
            hidden: Vec::new(),
        }
    }

    /// The pointer hidden for these stretches (source ms): gone from each one's start, back
    /// shortly after its end. It is still followed by zooms and loupes (its position stays).
    pub fn with_hidden(mut self, ranges: &[(u64, u64)]) -> Track {
        self.hidden = ranges.iter().copied().filter(|r| r.1 > r.0).collect();
        self
    }

    /// Whether `t_ms` is inside a stretch hidden by choice.
    pub fn hidden_at(&self, t_ms: u64) -> bool {
        self.hidden.iter().any(|&(a, b)| a <= t_ms && t_ms < b)
    }

    /// 1 shown .. 0 hidden through the stretches hidden by choice, quickly eased at the edges.
    pub(crate) fn chosen_opacity(&self, t_ms: u64) -> f32 {
        let mut o = 1.0f32;
        for &(a, b) in &self.hidden {
            if t_ms >= a && t_ms < b {
                return 0.0;
            }
            if t_ms >= b && t_ms < b + HIDE_FADE_MS {
                o = o.min((t_ms - b) as f32 / HIDE_FADE_MS as f32);
            }
        }
        o
    }

    /// The pointer at source time `t_ms` (`None` before it's known). `screen_w_px`: the screen's
    /// width in the result, for the tilt (which follows on-screen speed).
    pub fn at(&self, t_ms: u64, screen_w_px: f32) -> Option<PointerDraw> {
        let i = ((t_ms as f64 / 1000.0 * HZ) as usize).min(self.samples.len().checked_sub(1)?);
        let (x, y, vx) = self.samples[i];
        if x.is_nan() {
            return None;
        }
        let shape = self.shapes.iter().rev().find(|(t, _)| *t <= t_ms).map_or(0, |s| s.1);
        let tilt = if self.tilts { (vx * screen_w_px * 0.012).clamp(-14.0, 14.0) } else { 0.0 };
        Some(PointerDraw { x, y, shape, opacity: self.opacity_at(t_ms) * self.chosen_opacity(t_ms), tilt })
    }

    /// Where the pointer is at source time `t_ms`, to a fraction of a millisecond, between the
    /// 240 Hz samples (motion blur's samples): as [`Track::at`], its position only.
    pub fn at_f(&self, t_ms: f64, screen_w_px: f32) -> Option<PointerDraw> {
        let f = t_ms.max(0.0) / 1000.0 * HZ;
        let last = self.samples.len().checked_sub(1)?;
        let (i, k) = ((f as usize).min(last), (f - f.floor()) as f32);
        let a = self.samples[i];
        let b = self.samples[(i + 1).min(last)];
        if a.0.is_nan() || b.0.is_nan() {
            return self.at(t_ms as u64, screen_w_px);
        }
        let mut p = self.at(t_ms as u64, screen_w_px)?;
        p.x = a.0 + (b.0 - a.0) * k;
        p.y = a.1 + (b.1 - a.1) * k;
        Some(p)
    }

    /// 1 shown .. 0 hidden: faded out once it has been still a while (clicks count as activity),
    /// or while keys are pressed (unless it has moved since).
    fn opacity_at(&self, t_ms: u64) -> f32 {
        let last = |v: &[u64]| v.partition_point(|&t| t <= t_ms).checked_sub(1).map(|i| v[i]);
        let mut o = 1.0f32;
        let active =
            [last(&self.moved), self.clicks.iter().rev().map(|c| c.0).find(|&t| t <= t_ms)].into_iter().flatten().max();
        if self.idle_hide {
            let since = active.map_or(t_ms, |a| t_ms - a);
            o = o.min(1.0 - (since.saturating_sub(self.idle_ms) as f32 / FADE_MS as f32).clamp(0.0, 1.0));
        }
        if self.hide_typing
            && let Some(k) = last(&self.keys)
            && !active.is_some_and(|a| a > k)
        {
            let since = t_ms - k;
            let fade_in = since.saturating_sub(TYPING_MS) as f32 / FADE_MS as f32;
            let fade_out = (since as f32 / 120.0).min(1.0);
            o = o.min(1.0 - fade_out * (1.0 - fade_in.clamp(0.0, 1.0)));
        }
        o
    }

    /// The stretches (source ms) the pointer is hidden by its own rules, While typing and Hide
    /// when idle (not those hidden by choice): where it's mostly faded away.
    pub fn auto_hidden(&self, duration_ms: u64) -> Vec<(u64, u64)> {
        let mut out: Vec<(u64, u64)> = Vec::new();
        let mut t = 0;
        let mut open: Option<u64> = None;
        while t <= duration_ms {
            let gone = self.samples.get((t as f64 / 1000.0 * HZ) as usize).is_some_and(|s| !s.0.is_nan())
                && self.opacity_at(t) < 0.5;
            match (gone, open) {
                (true, None) => open = Some(t),
                (false, Some(a)) => {
                    out.push((a, t));
                    open = None;
                }
                _ => {}
            }
            t += 50;
        }
        if let Some(a) = open {
            out.push((a, duration_ms));
        }
        out.retain(|r| r.1 - r.0 >= 200);
        out
    }

    /// Clicks to draw at `t_ms`: where, and how far along their effect (0..1).
    pub fn clicks_at(&self, t_ms: u64) -> Vec<(f32, f32, f32)> {
        self.clicks
            .iter()
            .filter(|(t, ..)| *t <= t_ms && t_ms < t + CLICK_MS && !self.hidden_at(*t) && !self.hidden_at(t_ms))
            .map(|&(t, x, y)| (x, y, (t_ms - t) as f32 / CLICK_MS as f32))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lightair_store::input_log::Record;
    use std::time::Duration;

    #[test]
    fn the_path_glides_to_where_the_pointer_went_and_clicks_fade() {
        let ms = Duration::from_millis;
        let log = Log {
            listening: true,
            records: vec![
                Record { at: ms(0), entry: Entry::DisplaySize { w: 1000.0, h: 500.0 } },
                Record { at: ms(0), entry: Entry::Move { x: 100.0, y: 100.0 } },
                Record { at: ms(100), entry: Entry::Move { x: 900.0, y: 400.0 } },
                Record { at: ms(1_000), entry: Entry::Down { button: 0, x: 900.0, y: 400.0 } },
                Record { at: ms(1_200), entry: Entry::Shape(1) },
            ],
        };
        let t = Track::build(&log, 3_000, 0.5);
        let early = t.at(60, 1000.0).unwrap();
        assert!(early.x > 0.1 && early.x < 0.9, "on its way: {early:?}");
        let late = t.at(2_000, 1000.0).unwrap();
        assert!((late.x - 0.9).abs() < 0.01 && (late.y - 0.8).abs() < 0.01, "{late:?}");
        assert_eq!(late.shape, 1);
        assert_eq!(t.clicks_at(1_100).len(), 1);
        assert!(t.clicks_at(2_000).is_empty());
        let again = Track::build(&log, 3_000, 0.5);
        assert_eq!(again.at(777, 1000.0), t.at(777, 1000.0), "the same every time");
    }
}
