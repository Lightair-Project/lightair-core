//! How a screen zooms: in to where it's clicked or typed on, out again after a while, or in all
//! along, following the pointer. One set of rules for the live picture
//! (`lightair_host::pointer::Pointer`) and for a raw take's screen in the Editor, whose zooms are on
//! its clip (docs/plans/raw-takes-as-live.md, 1d).
//!
//! - **The camera** ([`Cam`]): its scale and centre move on critically damped springs; the view
//!   keeps the pointer inside it and never leaves the screen.
//! - **As it was live** ([`recorded`]): a take's screen zooms where `views.bin` says it did, each
//!   zoom a block that plays the recorded view itself.
//! - **Edited** ([`Path`]): a zoom that was changed or added moves on the same springs, as smoothly
//!   as its screen's look (or its own Motion) says, going on from wherever the picture is.
//! - **Made again** ([`made`]): with other settings than live, from the take's clicks and keys by the
//!   rules above; the ones the person edited, added or deleted stay so ([`remake`]).

use lightair_model::ScreenZoomPointer as Look;
use lightair_store::input_log::{Entry, Log};
use lightair_store::views::{self, Track};

use crate::edit::{Focus, LiveZoom, Zoom};
use crate::screen_draw::{Rect, WHOLE};

/// Nearer to all of the screen than this, it isn't zoomed.
const OUT: f32 = 1.001;
/// A zoom at least this long (ms).
pub const SHORTEST_MS: u64 = 300;

/// The follow-zoom's camera (in the screen's pixels, or shares of it).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Cam {
    pub scale: f32,
    pub scale_v: f32,
    pub center: (f32, f32),
    pub center_v: (f32, f32),
    /// Where it's heading (the pointer kept inside the view).
    pub aim: (f32, f32),
}

impl Cam {
    pub fn new(size: (f32, f32)) -> Cam {
        let c = (size.0 / 2.0, size.1 / 2.0);
        Cam { scale: 1.0, scale_v: 0.0, center: c, center_v: (0.0, 0.0), aim: c }
    }
}

/// Where the view heads: as it was while the pointer stays within its middle, else moved just
/// enough to bring it back in; kept inside the screen.
pub fn aim_at(aim: (f32, f32), pointer: (f32, f32), scale: f32, size: (f32, f32)) -> (f32, f32) {
    let scale = scale.max(1.0);
    let half = (size.0 / scale / 2.0, size.1 / scale / 2.0);
    // the middle 60% of the view
    let slack = (half.0 * 0.6, half.1 * 0.6);
    let follow = |a: f32, p: f32, s: f32| {
        if p > a + s {
            p - s
        } else if p < a - s {
            p + s
        } else {
            a
        }
    };
    let a = (follow(aim.0, pointer.0, slack.0), follow(aim.1, pointer.1, slack.1));
    (a.0.clamp(half.0, (size.0 - half.0).max(half.0)), a.1.clamp(half.1, (size.1 - half.1).max(half.1)))
}

/// The part of a screen of `size` shown (x, y, w, h) by a camera at `center`, `scale`.
pub fn view_rect(center: (f32, f32), scale: f32, size: (f32, f32)) -> Rect {
    let scale = scale.max(1.0);
    let (w, h) = (size.0 / scale, size.1 / scale);
    let x = (center.0 - w / 2.0).clamp(0.0, size.0 - w);
    let y = (center.1 - h / 2.0).clamp(0.0, size.1 - h);
    (x, y, w, h)
}

/// One step of a critically damped spring towards `target` (implicit, stable at any `dt`).
pub fn spring(x: f32, v: f32, target: f32, omega: f32, dt: f32) -> (f32, f32) {
    let f = 1.0 + 2.0 * dt * omega;
    let oo = omega * omega;
    let (hoo, hhoo) = (dt * oo, dt * dt * oo);
    let inv = 1.0 / (f + hhoo);
    ((f * x + dt * v + hhoo * target) * inv, (v + hoo * (target - x)) * inv)
}

/// One step of the camera towards `want_scale` and the pointer (`snap_aim`: right at it, not only
/// until it's inside the view); `motion` 0 quick .. 1 slow.
pub fn cam_step(
    cam: &mut Cam,
    want_scale: f32,
    pointer: (f32, f32),
    size: (f32, f32),
    motion: f32,
    dt: f32,
    snap_aim: bool,
) {
    cam.aim = if snap_aim {
        aim_at(pointer, pointer, want_scale, size)
    } else {
        aim_at(cam.aim, pointer, want_scale.max(cam.scale), size)
    };
    // when out, it heads back to the middle
    let aim = if want_scale <= OUT { (size.0 / 2.0, size.1 / 2.0) } else { cam.aim };
    let omega = 14.0 - 10.0 * motion.clamp(0.0, 1.0);
    (cam.scale, cam.scale_v) = spring(cam.scale, cam.scale_v, want_scale, omega, dt);
    let (x, vx) = spring(cam.center.0, cam.center_v.0, aim.0, omega, dt);
    let (y, vy) = spring(cam.center.1, cam.center_v.1, aim.1, omega, dt);
    cam.center = (x, y);
    cam.center_v = (vx, vy);
}

/// How far in `view` is (1: all of the screen).
pub fn scale_of(view: Rect) -> f32 {
    1.0 / view.2.max(1e-3)
}

// ---------------------------------------------------------------- as it was live

/// The zooms a screen did live, from the views recorded of it, in its medium's time (which starts
/// `start_ms` into the take, `duration_ms` long). `look`: how it zoomed then. One going in again
/// before it was all the way out is a zoom of its own from there.
pub fn recorded(track: &Track<views::Rect>, look: &Look, start_ms: u64, duration_ms: u64) -> Vec<Zoom> {
    struct Making {
        from: u64,
        peak: f32,
        /// It has begun to go out: when, and how far out it has got (and when).
        out: Option<(u64, f32, u64)>,
        /// Where its middle has been while all the way in, and where it was last.
        seen: Option<((f32, f32), (f32, f32))>,
        last: (f32, f32),
        scale: f32,
    }
    let us = |t: u64| (t / 1000).saturating_sub(start_ms).min(duration_ms);
    let mut out: Vec<Zoom> = Vec::new();
    let mut done = |m: Making, to: u64| {
        let (from, to) = (us(m.from), us(to));
        let end = m.out.map_or(to, |(t, ..)| us(t)).clamp(from, to);
        if to < from + 40 || m.peak < 1.02 {
            return;
        }
        let moved = m.seen.is_some_and(|(a, b)| (b.0 - a.0).max(b.1 - a.1) > 0.02);
        let focus = if moved { Focus::Pointer } else { Focus::Point { x: m.last.0, y: m.last.1 } };
        let scale = if (m.peak - look.zoom_scale).abs() < look.zoom_scale * 0.03 {
            look.zoom_scale
        } else {
            (m.peak * 100.0).round() / 100.0
        };
        let live = LiveZoom { start_ms: from, end_ms: end, to_ms: to, scale, focus };
        out.push(Zoom::as_live(live));
    };
    let mut now: Option<Making> = None;
    for (t, view) in &track.0 {
        if *view == WHOLE {
            if let Some(m) = now.take() {
                done(m, *t);
            }
            continue;
        }
        let s = scale_of(*view);
        let at = (view.0 + view.2 / 2.0, view.1 + view.3 / 2.0);
        let fresh = |t: u64, s: f32| Making { from: t, peak: s, out: None, seen: None, last: at, scale: s };
        let Some(m) = &mut now else {
            now = Some(fresh(*t, s));
            continue;
        };
        let step = 0.02 * (m.peak - 1.0).max(0.2);
        match &mut m.out {
            // going out, and in again: another zoom from where it turned
            Some((_, low, turned)) if s > *low + step => {
                let turned = *turned;
                if let Some(m) = now.take() {
                    done(m, turned);
                }
                now = Some(fresh(turned, s));
                continue;
            }
            Some((_, low, turned)) => {
                if s <= *low {
                    (*low, *turned) = (s, *t);
                }
            }
            None if s < m.scale - 1e-5 => m.out = Some((*t, s, *t)),
            None => {
                m.last = at;
                if s >= m.peak * 0.98 {
                    let ((x0, y0), (x1, y1)) = m.seen.unwrap_or((at, at));
                    m.seen = Some(((x0.min(at.0), y0.min(at.1)), (x1.max(at.0), y1.max(at.1))));
                }
            }
        }
        // (a hair out and back in is the view settling, not a way out)
        if m.out.is_some_and(|(_, low, _)| s > low && m.peak - low < step) {
            m.out = None;
        }
        m.peak = m.peak.max(s);
        m.scale = s;
    }
    if let Some(m) = now {
        done(m, (start_ms + duration_ms) * 1000);
    }
    out.sort_by_key(|z| z.start_ms);
    out
}

// ---------------------------------------------------------------- made from the clicks and keys

/// The zooms a screen with `look` makes of a take's clicks and keys (`log`, its own: positions on it,
/// its medium's time), by the live rules: in from a click on it (or typing, when that zooms) until
/// a while after the last one. Always in: one, all along. A key's are only known as they were live.
pub fn made(look: &Look, log: Option<&Log>, duration_ms: u64) -> Vec<Zoom> {
    let zoom = |a: u64, b: u64| Zoom {
        auto: true,
        ..Zoom::new(a, b.min(duration_ms), look.zoom_scale.max(1.0), Focus::Pointer)
    };
    match (look.zoom, log) {
        (Look::ZOOM_ALWAYS, _) => vec![zoom(0, duration_ms)],
        (Look::ZOOM_CLICKS, Some(log)) => {
            let hold = (look.zoom_hold_s.max(0.2) * 1000.0) as u64;
            let frame = crate::zoom::display(log);
            let here = |x: f32, y: f32| x >= frame.0 && y >= frame.1 && x < frame.0 + frame.2 && y < frame.1 + frame.3;
            let mut out: Vec<Zoom> = Vec::new();
            let mut pointer = None;
            for r in &log.records {
                let t = r.at.as_millis() as u64;
                let counts = match r.entry {
                    Entry::Move { x, y } => {
                        pointer = Some(here(x, y));
                        false
                    }
                    Entry::Down { x, y, .. } => {
                        pointer = Some(here(x, y));
                        here(x, y)
                    }
                    // (a shortcut isn't typing)
                    Entry::KeyDown { modifiers, .. } => {
                        use lightair_platform::input::modifiers::{COMMAND, CONTROL};
                        look.zoom_typing && modifiers & (COMMAND | CONTROL) == 0 && pointer == Some(true)
                    }
                    _ => false,
                };
                if !counts || t >= duration_ms {
                    continue;
                }
                match out.last_mut() {
                    Some(z) if t <= z.end_ms => z.end_ms = (t + hold).min(duration_ms),
                    _ => out.push(zoom(t, t + hold)),
                }
            }
            out.retain(|z| z.end_ms > z.start_ms);
            out
        }
        _ => Vec::new(),
    }
}

/// The zooms a take's screen has with `look`: as they were live (`recorded`) while what makes them is
/// as it was then (`live`), only as far in and as smooth as `look` says when that's what changed;
/// else made again from its clicks and keys.
pub fn zooms_for(
    look: Option<&Look>,
    live: Option<&Look>,
    recorded: &[Zoom],
    log: Option<&Log>,
    duration_ms: u64,
) -> Vec<Zoom> {
    let Some(look) = look else { return Vec::new() };
    let same_moments = live.is_some_and(|l| {
        l.zoom == look.zoom
            && (look.zoom != Look::ZOOM_CLICKS
                || l.zoom_hold_s == look.zoom_hold_s && l.zoom_typing == look.zoom_typing)
    });
    if !same_moments {
        // (a key's: where it had it in, whatever else changed)
        if look.zoom != Look::ZOOM_TOGGLE {
            return made(look, log, duration_ms);
        }
    }
    let same = live.is_some_and(|l| l.zoom_scale == look.zoom_scale && l.zoom_motion == look.zoom_motion);
    recorded
        .iter()
        .map(|z| match same {
            true => z.clone(),
            false => Zoom { as_live: false, scale: look.zoom_scale, ..z.clone() },
        })
        .collect()
}

/// `now`'s zooms with the ones the look makes (`new`) in place of those it made before: what the
/// person edited or added stays, and what they deleted (`gone`, stretches) doesn't come back. A new
/// one gives way where one that stays is.
pub fn remake(now: &[Zoom], new: Vec<Zoom>, gone: &[(u64, u64)]) -> Vec<Zoom> {
    let mut out: Vec<Zoom> = now.iter().filter(|z| !z.auto).cloned().collect();
    let kept: Vec<(u64, u64)> = out.iter().map(|z| (z.start_ms, z.end_ms)).collect();
    for z in new {
        // one the person deleted: the same moment, not only a stretch that touches it
        let deleted = gone.iter().any(|(a, b)| {
            let shared = z.end_ms.min(*b).saturating_sub(z.start_ms.max(*a));
            2 * shared > (z.end_ms - z.start_ms).min(b - a)
        });
        // (nor one that's mostly where one of the person's is: that's what became of it)
        let taken: u64 = kept.iter().map(|(a, b)| z.end_ms.min(*b).saturating_sub(z.start_ms.max(*a))).sum();
        if deleted || 2 * taken > z.end_ms - z.start_ms {
            continue;
        }
        let mut left = vec![(z.start_ms, z.end_ms)];
        for (a, b) in &kept {
            left =
                left.into_iter().flat_map(|(s, e)| [(s, e.min(*a)), (s.max(*b), e)]).filter(|(s, e)| e > s).collect();
        }
        for (a, b) in left {
            if (a, b) == (z.start_ms, z.end_ms) {
                out.push(z.clone());
            } else if b >= a + SHORTEST_MS {
                out.push(Zoom { start_ms: a, end_ms: b, as_live: false, live: None, ..z.clone() });
            }
        }
    }
    out.sort_by_key(|z| z.start_ms);
    out
}

// ---------------------------------------------------------------- playing them

/// The zoom of `zooms` (in time order) whose movement is under way at `t`: the last to begin.
pub fn under_way(zooms: &[Zoom], t: f64) -> Option<&Zoom> {
    zooms.iter().take_while(|z| z.start_ms as f64 <= t).last()
}

/// Whether the recorded view is what shows at `t`: a zoom as it was live is under way, or none has
/// begun or ended there.
pub fn is_recorded(zooms: &[Zoom], t: f64) -> bool {
    under_way(zooms, t).is_some_and(|z| z.as_live && z.live.as_ref().is_some_and(|l| t < l.to_ms as f64))
}

const HZ: f64 = 240.0;
/// An edited zoom's way out is over by now (ms).
const SETTLED_MS: u64 = 4_000;

/// The view through a stretch of a screen's clip where its zooms aren't as they were live, sampled
/// at 240 Hz.
#[derive(Debug, Clone, PartialEq)]
pub struct Path {
    from_ms: f64,
    /// Scale and centre (shares of the screen).
    samples: Vec<(f32, f32, f32)>,
}

impl Path {
    /// The way through `range` (the medium's ms); `None` when every zoom there is as it was live
    /// (or there's none). `motion`: the look's. `view_at` the recorded view, `pointer_at` the pointer
    /// (shares of the screen), at any time.
    pub fn of(
        zooms: &[Zoom],
        range: (u64, u64),
        motion: f32,
        view_at: impl Fn(f64) -> Option<Rect>,
        pointer_at: impl Fn(f64) -> Option<(f32, f32)>,
    ) -> Option<Path> {
        let edited = |z: &&Zoom| !z.as_live && z.start_ms < range.1 && z.end_ms + SETTLED_MS > range.0;
        // (one taken away in the middle of another's way out: that goes on by itself)
        let cut = |(z, next): (&Zoom, Option<&Zoom>)| {
            z.as_live && next.is_some_and(|n| !n.as_live && n.start_ms < z.end_ms + SETTLED_MS)
        };
        let any = zooms.iter().any(|z| edited(&z)) || zooms.iter().enumerate().any(|(i, z)| cut((z, zooms.get(i + 1))));
        if !any {
            return None;
        }
        // from before what's under way as the stretch begins
        let begun = zooms.iter().rev().find(|z| z.start_ms <= range.0 && z.end_ms + SETTLED_MS > range.0);
        let from = begun.map_or(range.0, |z| z.start_ms);
        let size = (1.0, 1.0);
        let dt = 1.0 / HZ;
        let mut cam = Cam::new(size);
        let mut samples = Vec::with_capacity(((range.1 - range.0) as f64 / 1000.0 * HZ) as usize + 2);
        let mut on: Option<u64> = None;
        let steps = ((range.1.saturating_sub(from)) as f64 / 1000.0 * HZ).ceil() as usize + 1;
        // (the samples kept: from the first at or before the stretch's start)
        let skip = ((range.0 - from) as f64 / 1000.0 * HZ).floor() as usize;
        for i in 0..=steps {
            let t = from as f64 + i as f64 * dt * 1000.0;
            let z = under_way(zooms, t);
            let live = z.filter(|_| is_recorded(zooms, t)).and_then(|_| view_at(t));
            if let Some(v) = live {
                let (s, c) = (scale_of(v), (v.0 + v.2 / 2.0, v.1 + v.3 / 2.0));
                let speed = |a: f32, b: f32| if i > 0 { (a - b) / dt as f32 } else { 0.0 };
                // (its speed goes on where the recording ends)
                cam.scale_v = speed(s, cam.scale);
                cam.center_v = (speed(c.0, cam.center.0), speed(c.1, cam.center.1));
                (cam.scale, cam.center, cam.aim) = (s, c, c);
                on = z.map(|z| z.start_ms);
            } else {
                let zooming = z.filter(|z| t < z.end_ms as f64 && z.loupe.is_none());
                let motion = z.and_then(|z| z.motion).unwrap_or(motion);
                let (want, at, first, fixed) = match zooming {
                    Some(z) => {
                        let (at, fixed) = match z.focus {
                            Focus::Point { x, y } => ((x, y), true),
                            Focus::Pointer => (pointer_at(t).unwrap_or(cam.aim), false),
                        };
                        (z.scale.max(1.0), at, on != Some(z.start_ms), fixed)
                    }
                    None => (1.0, cam.aim, false, false),
                };
                if let (Some(z), true) = (zooming, first) {
                    on = Some(z.start_ms);
                    // in from the medium's very start: there already
                    if z.start_ms == 0 && i == 0 {
                        cam.scale = want;
                        cam.center = aim_at(at, at, want, size);
                    }
                }
                cam_step(&mut cam, want, at, size, motion, dt as f32, first || fixed);
            }
            if i >= skip {
                samples.push((cam.scale, cam.center.0, cam.center.1));
            }
        }
        Some(Path { from_ms: from as f64 + skip as f64 * dt * 1000.0, samples })
    }

    /// The view at `t` (`None`: all of the screen).
    pub fn at(&self, t: f64) -> Option<Rect> {
        let f = ((t - self.from_ms) / 1000.0 * HZ).max(0.0);
        let i = (f.floor() as usize).min(self.samples.len().checked_sub(1)?);
        let (a, b) = (self.samples[i], *self.samples.get(i + 1).unwrap_or(&self.samples[i]));
        let k = (f - i as f64).clamp(0.0, 1.0) as f32;
        let mix = |a: f32, b: f32| a + (b - a) * k;
        let s = mix(a.0, b.0);
        (s > OUT).then(|| view_rect((mix(a.1, b.1), mix(a.2, b.2)), s, (1.0, 1.0)))
    }
}
