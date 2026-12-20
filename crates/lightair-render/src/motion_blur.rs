//! Motion blur for a take's zoom camera, pans and pointer (docs/plans/screen-studio.md, 4.3).
//!
//! A frame is drawn as a camera with a shutter, like film: the view and the pointer are sampled
//! at several moments across the time the shutter is open (180° of a frame by default, centred
//! on the frame's time) and the samples are averaged. [`plan`] works out those samples from the
//! camera and the pointer; [`crate::compose::Compositor::render_with_blur`] draws the screen once
//! per sample, each blended in as a running average, and the pointer as a streak of copies.
//!
//! It costs nothing while nothing moves: a camera that has settled and a pointer that is still
//! give no plan, and the frame is drawn as it always was.

use crate::compose::PointerDraw;
use crate::zoom::View;

/// The shutter: whether motion blur is on, and how long it stays open as degrees of a frame
/// (360 the whole frame time, 180 the film standard).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Shutter {
    pub on: bool,
    pub degrees: f32,
}

/// One moment across the shutter.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Sub {
    pub view: View,
    pub pointer: Option<PointerDraw>,
}

/// A frame's samples through its shutter, oldest first.
#[derive(Debug, Clone, PartialEq)]
pub struct Blur {
    pub subs: Vec<Sub>,
    /// The picture itself moves (the camera zooms or pans); else only the pointer does, and the
    /// screen is drawn once.
    pub screen_moving: bool,
}

/// Samples are about this many result pixels apart.
const STEP_PX: f32 = 3.0;
/// At most this many samples (the screen is drawn once for each).
const MAX_SAMPLES: usize = 24;
/// Less movement than this (result pixels across the shutter) isn't blurred.
const MIN_PX: f32 = 0.6;

/// Where a point of the screen (fractions) is in the result (pixels), through `view`; `bx` is the
/// screen's box in the result.
fn place(view: View, bx: (f32, f32, f32, f32), x: f32, y: f32) -> (f32, f32) {
    let (vx, vy, vw, vh) = view.rect();
    (bx.0 + (x - vx) / vw * bx.2, bx.1 + (y - vy) / vh * bx.3)
}

fn dist(a: (f32, f32), b: (f32, f32)) -> f32 {
    ((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2)).sqrt()
}

/// The window the shutter is open across for the frame at `t_ms`: (start, end) in ms, centred on
/// the frame; `None` with the shutter off.
pub fn window(shutter: Shutter, fps: f64, t_ms: f64) -> Option<(f64, f64)> {
    if !shutter.on || shutter.degrees < 1.0 || fps <= 0.0 {
        return None;
    }
    let open = shutter.degrees.clamp(1.0, 720.0) as f64 / 360.0 * 1000.0 / fps;
    Some((t_ms - open / 2.0, t_ms + open / 2.0))
}

/// How many samples a move of `d` result pixels across the shutter wants, about `step` pixels
/// apart, at most `max` (`None`: it moves too little to show).
pub fn sample_count(d: f32, step: f32, max: usize) -> Option<usize> {
    (d >= MIN_PX).then(|| ((d / step.max(0.5)).ceil() as usize).clamp(2, max.max(2)))
}

/// The samples for the frame at `t_ms` (source time) `fps` frames a second, or `None` when
/// nothing moves enough to show. `view_at` and `pointer_at` give the camera and the pointer at
/// any time (ms); `bx` is the screen's box in the result (pixels).
pub fn plan(
    shutter: Shutter,
    fps: f64,
    t_ms: f64,
    bx: (f32, f32, f32, f32),
    view_at: &dyn Fn(f64) -> View,
    pointer_at: &dyn Fn(f64) -> Option<PointerDraw>,
) -> Option<Blur> {
    if !shutter.on || shutter.degrees < 1.0 || fps <= 0.0 {
        return None;
    }
    let open = shutter.degrees.clamp(1.0, 720.0) as f64 / 360.0 * 1000.0 / fps;
    let (a, b) = (t_ms - open / 2.0, t_ms + open / 2.0);
    let (va, vb) = (view_at(a), view_at(b));
    let screen_d = [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)]
        .into_iter()
        .map(|(x, y)| dist(place(va, bx, x, y), place(vb, bx, x, y)))
        .fold(0.0f32, f32::max);
    let pointer_d = match (pointer_at(a), pointer_at(b)) {
        (Some(pa), Some(pb)) => dist(place(va, bx, pa.x, pa.y), place(vb, bx, pb.x, pb.y)),
        _ => 0.0,
    };
    let d = screen_d.max(pointer_d);
    if d < MIN_PX {
        return None;
    }
    let n = ((d / STEP_PX).ceil() as usize).clamp(2, MAX_SAMPLES);
    // the pointer's fade is the frame's own, not the samples'
    let opacity = pointer_at(t_ms).map(|p| p.opacity);
    let subs = (0..n)
        .map(|i| {
            let at = a + (b - a) * (i as f64 + 0.5) / n as f64;
            let pointer = pointer_at(at).map(|p| PointerDraw { opacity: opacity.unwrap_or(p.opacity), ..p });
            Sub { view: view_at(at), pointer }
        })
        .collect();
    Some(Blur { subs, screen_moving: screen_d >= MIN_PX })
}

/// The weight of sample `i` of `n` in the pointer's streak: 1 across the middle of the shutter
/// (on average over the samples), falling to about a fifth at its two ends.
pub fn tent(i: usize, n: usize) -> f32 {
    let x = (i as f32 + 0.5) / n.max(1) as f32;
    // a tent from 0.2 at the ends to 1.8 in the middle (mean 1)
    0.2 + 1.6 * (1.0 - (2.0 * x - 1.0).abs())
}

/// Each copy's opacity in the pointer's streak, so the streak's brightness is the share of the
/// shutter the pointer spent over a point: `size_px` the pointer's size, `path_px` the length of
/// the streak, `n` the copies. A pointer that moved less than its own size stays solid.
pub fn pointer_alpha(size_px: f32, path_px: f32, n: usize) -> f32 {
    let w = (size_px * 0.7).max(1.0);
    let cover = (w / path_px.max(1e-3)).min(1.0) * 0.8;
    let overlap = (n as f32 * cover).clamp(1.0, n.max(1) as f32);
    1.0 - (1.0 - cover).powf(1.0 / overlap)
}
