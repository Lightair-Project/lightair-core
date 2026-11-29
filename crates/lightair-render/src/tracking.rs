//! Motion tracking: a region of a video followed from frame to frame, so a mask, a title or a
//! blur can stay on what moves. Frames are read small (at most 640 wide), in colour; the
//! region's picture is looked for where its speed says it should be, by normalised
//! cross-correlation per channel (brighter, dimmer or tinted, the best match is the same), a
//! look-alike far from the prediction ranked below the subject near it: first on frames at half
//! size over a wide window, then at full size around that, then to a fraction of a pixel (a
//! parabola through the peak). It scores against both the first frame's look and a template
//! learnt slowly from clear matches, so it follows changes in light and pose without drifting
//! off the subject.

use crate::media::{self, MediaError};
use crate::sequence::{Clip, Media, SeqMut};

/// Where the tracked region's centre was at a moment of the medium.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TrackPoint {
    /// Source ms.
    pub at_ms: u64,
    /// Fractions of the picture.
    pub x: f32,
    pub y: f32,
    /// How well it matched (−1..1; under about 0.5 it's probably lost).
    pub confidence: f32,
}

/// The widest frames are read at.
const WIDTH: u32 = 640;

/// A frame in colour (RGB, 0..255).
struct Frame {
    w: usize,
    h: usize,
    px: Vec<[f32; 3]>,
}

impl Frame {
    fn of(rgba: &[u8], w: usize, h: usize) -> Frame {
        Frame { w, h, px: rgba.as_chunks::<4>().0.iter().map(|p| [p[0] as f32, p[1] as f32, p[2] as f32]).collect() }
    }

    fn half(&self) -> Frame {
        let (w, h) = (self.w / 2, self.h / 2);
        let mut px = Vec::with_capacity(w * h);
        for y in 0..h {
            for x in 0..w {
                let at = |dx: usize, dy: usize| self.px[(y * 2 + dy) * self.w + x * 2 + dx];
                let (a, b, c, d) = (at(0, 0), at(1, 0), at(0, 1), at(1, 1));
                px.push([0, 1, 2].map(|k| (a[k] + b[k] + c[k] + d[k]) / 4.0));
            }
        }
        Frame { w, h, px }
    }

    /// The `tw`×`th` patch with its top left at (x, y) (inside the frame).
    fn patch(&self, x: usize, y: usize, tw: usize, th: usize) -> Vec<[f32; 3]> {
        (0..th).flat_map(|r| self.px[(y + r) * self.w + x..(y + r) * self.w + x + tw].iter().copied()).collect()
    }
}

/// A patch made zero-mean in each channel and unit-length (what normalised correlation
/// compares: colour and contrast, not brightness or a colour cast).
fn normalised(p: &[[f32; 3]]) -> Vec<f32> {
    let n = p.len().max(1) as f32;
    let mean = [0, 1, 2].map(|k| p.iter().map(|v| v[k]).sum::<f32>() / n);
    let centred: Vec<f32> = p.iter().flat_map(|v| [v[0] - mean[0], v[1] - mean[1], v[2] - mean[2]]).collect();
    let len = centred.iter().map(|v| v * v).sum::<f32>().sqrt().max(1e-3);
    centred.into_iter().map(|v| v / len).collect()
}

/// What a place scores: its likeness to the template the tracker has learnt and to the first
/// frame's look, together.
fn likeness(f: &Frame, learnt: &[f32], anchor: &[f32], x: usize, y: usize, tw: usize, th: usize) -> f32 {
    let p = normalised(&f.patch(x, y, tw, th));
    let dot = |t: &[f32]| p.iter().zip(t).map(|(a, b)| a * b).sum::<f32>();
    0.6 * dot(learnt) + 0.4 * dot(anchor)
}

/// The best place for templates (`size`) in `f` within `radius` of the predicted top left
/// (cx, cy): its likeness less a mild cost for straying from the prediction (a look-alike far
/// off loses to the subject where it should be). Its top left and its likeness.
fn search(
    f: &Frame,
    (learnt, anchor): (&[f32], &[f32]),
    (tw, th): (usize, usize),
    (cx, cy): (isize, isize),
    radius: isize,
) -> (isize, isize, f32) {
    let (mx, my) = ((f.w - tw) as isize, (f.h - th) as isize);
    let (cx, cy) = (cx.clamp(0, mx), cy.clamp(0, my));
    let mut best = (cx, cy, f32::MIN, f32::MIN);
    for y in (cy - radius).max(0)..=(cy + radius).min(my) {
        for x in (cx - radius).max(0)..=(cx + radius).min(mx) {
            let s = likeness(f, learnt, anchor, x as usize, y as usize, tw, th);
            let d = (((x - cx).pow(2) + (y - cy).pow(2)) as f32).sqrt() / radius.max(1) as f32;
            let ranked = s - 0.15 * d * d;
            if ranked > best.3 {
                best = (x, y, s, ranked);
            }
        }
    }
    (best.0, best.1, best.2)
}

/// Follows `region` (centre x, y and size w, h, fractions of the picture) of a video from
/// `from_ms` to `to_ms` of the medium (backward when `to_ms` comes first: tracking back from the
/// middle of a clip), a point every `step_ms`. `progress(fraction)` returns false to stop (what
/// was tracked so far comes back).
pub fn track(
    media: &Media,
    region: (f32, f32, f32, f32),
    range: (u64, u64),
    step_ms: u64,
    mut progress: impl FnMut(f32) -> bool,
) -> Result<Vec<TrackPoint>, MediaError> {
    track_each(media, region, range, step_ms, |_, fraction| progress(fraction))
}

/// As [`track`], each point handed to `each` as it's found (with how far it's got), so a path
/// can be drawn as it grows; `each` returns false to stop. The points come in the order tracked
/// (backward, latest first).
pub fn track_each(
    media: &Media,
    region: (f32, f32, f32, f32),
    (from_ms, to_ms): (u64, u64),
    step_ms: u64,
    mut each: impl FnMut(&TrackPoint, f32) -> bool,
) -> Result<Vec<TrackPoint>, MediaError> {
    let (mw, mh) = (media.width.max(1), media.height.max(1));
    let k = (WIDTH as f32 / mw as f32).min(1.0);
    let size = (((mw as f32 * k) as u32).max(16) & !1, ((mh as f32 * k) as u32).max(16) & !1);
    let step_ms = step_ms.max(10);
    let fps = 1000.0 / step_ms as f64;
    let span = from_ms.abs_diff(to_ms).max(1);
    let mut tracker = Tracker::new(region, (size.0 as usize, size.1 as usize));
    let mut out = Vec::new();
    let mut buf = Vec::new();
    // a frame tracked; false to stop
    let mut take = |tracker: &mut Tracker, rgba: &[u8], at: u64, out: &mut Vec<TrackPoint>| -> bool {
        let p = tracker.step(rgba, at);
        out.push(p);
        each(&p, (at.abs_diff(from_ms) as f32 / span as f32).min(1.0))
    };
    if to_ms >= from_ms {
        let mut reader = media::backend().video(&media.path, from_ms, fps, size)?;
        while reader.next(&mut buf) {
            let at = reader.next_ms().saturating_sub(step_ms).max(from_ms);
            if at > to_ms || !take(&mut tracker, &buf, at, &mut out) {
                break;
            }
        }
        return Ok(out);
    }
    // backward: video only reads forward, so stretches of 30 frames are read from the end back,
    // each tracked latest first
    let chunk = step_ms * 30;
    let mut end = from_ms;
    let mut first = true;
    loop {
        let start = end.saturating_sub(chunk).max(to_ms);
        let mut reader = media::backend().video(&media.path, start, fps, size)?;
        let mut frames: Vec<(u64, Vec<u8>)> = Vec::new();
        while reader.next(&mut buf) {
            let at = reader.next_ms().saturating_sub(step_ms).max(start);
            // (the stretch's end belongs to the stretch after it, but for the very first)
            if at > end || (at == end && !first) {
                break;
            }
            frames.push((at, std::mem::take(&mut buf)));
        }
        first = false;
        for (at, rgba) in frames.iter().rev() {
            if !take(&mut tracker, rgba, *at, &mut out) {
                return Ok(out);
            }
        }
        if start <= to_ms || frames.is_empty() {
            break;
        }
        end = start;
    }
    Ok(out)
}

/// The tracker's state from frame to frame: where the region is, how fast it's moving, the first
/// frame's look and what it has learnt since.
struct Tracker {
    w: usize,
    h: usize,
    tw: usize,
    th: usize,
    x: isize,
    y: isize,
    vx: f32,
    vy: f32,
    radius: isize,
    anchor: Vec<f32>,
    learnt: Vec<f32>,
}

impl Tracker {
    fn new(region: (f32, f32, f32, f32), (w, h): (usize, usize)) -> Tracker {
        let tw = ((region.2 * w as f32) as usize).clamp(8, w - 2) & !1;
        let th = ((region.3 * h as f32) as usize).clamp(8, h - 2) & !1;
        Tracker {
            w,
            h,
            tw,
            th,
            x: ((region.0 * w as f32) as isize - tw as isize / 2).clamp(0, (w - tw) as isize),
            y: ((region.1 * h as f32) as isize - th as isize / 2).clamp(0, (h - th) as isize),
            vx: 0.0,
            vy: 0.0,
            // how far it may have moved past the prediction: the region's size, at least a tenth
            // of the frame
            radius: (tw.max(th) as isize).max((w / 10) as isize),
            anchor: Vec::new(),
            learnt: Vec::new(),
        }
    }

    /// The region found in the next frame (RGBA), at `at` ms of the medium.
    fn step(&mut self, rgba: &[u8], at: u64) -> TrackPoint {
        let (w, h, tw, th) = (self.w, self.h, self.tw, self.th);
        let frame = Frame::of(rgba, w, h);
        let centre = |x: f32, y: f32| ((x + tw as f32 / 2.0) / w as f32, (y + th as f32 / 2.0) / h as f32);
        if self.anchor.is_empty() {
            self.anchor = normalised(&frame.patch(self.x as usize, self.y as usize, tw, th));
            self.learnt = self.anchor.clone();
            let (x, y) = centre(self.x as f32, self.y as f32);
            return TrackPoint { at_ms: at, x, y, confidence: 1.0 };
        }
        let (px, py) = (self.x + self.vx.round() as isize, self.y + self.vy.round() as isize);
        // coarse: half size, over the whole window
        let small = frame.half();
        let (sl, sa) = (half_template(&self.learnt, tw, th), half_template(&self.anchor, tw, th));
        let (cx, cy, _) = search(&small, (&sl, &sa), (tw / 2, th / 2), (px / 2, py / 2), self.radius / 2);
        // fine: full size around it
        let (bx, by, score) = search(&frame, (&self.learnt, &self.anchor), (tw, th), (cx * 2, cy * 2), 3);
        // a fraction of a pixel: a parabola through the scores either side
        let sub = |a: f32, b: f32, c: f32| {
            let d = a - 2.0 * b + c;
            if d.abs() > 1e-6 { (0.5 * (a - c) / d).clamp(-0.5, 0.5) } else { 0.0 }
        };
        let at_xy = |dx: isize, dy: isize| {
            let (qx, qy) = (bx + dx, by + dy);
            if qx < 0 || qy < 0 || qx as usize + tw > w || qy as usize + th > h {
                score
            } else {
                likeness(&frame, &self.learnt, &self.anchor, qx as usize, qy as usize, tw, th)
            }
        };
        let fx = sub(at_xy(-1, 0), score, at_xy(1, 0));
        let fy = sub(at_xy(0, -1), score, at_xy(0, 1));
        self.vx = 0.6 * self.vx + 0.4 * (bx - self.x) as f32;
        self.vy = 0.6 * self.vy + 0.4 * (by - self.y) as f32;
        (self.x, self.y) = (bx, by);
        // learn only from a clear match, held to the first frame's look
        if score > 0.9 {
            let now = normalised(&frame.patch(self.x as usize, self.y as usize, tw, th));
            let blend: Vec<f32> =
                self.learnt.iter().zip(&now).zip(&self.anchor).map(|((t, n), a)| 0.8 * t + 0.1 * n + 0.1 * a).collect();
            let len = blend.iter().map(|v| v * v).sum::<f32>().sqrt().max(1e-6);
            self.learnt = blend.into_iter().map(|v| v / len).collect();
        }
        let (x, y) = centre(self.x as f32 + fx, self.y as f32 + fy);
        TrackPoint { at_ms: at, x, y, confidence: score }
    }
}

/// A normalised template (three channels a pixel) at half size, normalised again.
fn half_template(t: &[f32], tw: usize, th: usize) -> Vec<f32> {
    let (w, h) = (tw / 2, th / 2);
    let mut out = Vec::with_capacity(w * h * 3);
    for y in 0..h {
        for x in 0..w {
            for k in 0..3 {
                let at = |dx: usize, dy: usize| t[((y * 2 + dy) * tw + x * 2 + dx) * 3 + k];
                out.push((at(0, 0) + at(1, 0) + at(0, 1) + at(1, 1)) / 4.0);
            }
        }
    }
    let len = out.iter().map(|v| v * v).sum::<f32>().sqrt().max(1e-6);
    out.into_iter().map(|v| v / len).collect()
}

impl Clip {
    /// Makes one of its masks follow `points` (tracked on this clip's medium, forward or back):
    /// keys on the mask's centre at each point's moment on the timeline (those outside the clip
    /// left out), keeping the mask where it is now relative to where tracking started. False without that mask
    /// or any point inside the clip.
    pub fn mask_follow(&mut self, mask: lightair_model::Id, points: &[TrackPoint]) -> bool {
        let Some(m) = self.masks.iter().find(|m| m.id == mask).cloned() else { return false };
        let mut inside: Vec<&TrackPoint> =
            points.iter().filter(|p| p.at_ms >= self.in_ms && p.at_ms < self.out_ms).collect();
        // (where tracking started: the first point given, forward or back)
        let Some(&first) = inside.first() else { return false };
        let (ox, oy) = (m.x - first.x, m.y - first.y);
        inside.sort_by_key(|p| p.at_ms);
        let (px, py) = (format!("mask.{mask}.x"), format!("mask.{mask}.y"));
        let keys = |f: &dyn Fn(&TrackPoint) -> f32| -> Vec<crate::keys::Key> {
            inside
                .iter()
                .map(|p| crate::keys::Key::new(self.rel_of((p.at_ms - self.in_ms) as f64).round() as u64, f(p)))
                .collect()
        };
        let (kx, ky) = (keys(&|p| p.x + ox), keys(&|p| p.y + oy));
        self.anim.insert(px, kx);
        self.anim.insert(py, ky);
        true
    }
}

impl SeqMut<'_> {
    /// Makes clip `follower` (a title, a picture) move with `points` tracked on clip `tracked`'s
    /// medium: keys on its position at each point's moment, keeping where it is now relative to
    /// the tracked spot. Positions go through the tracked clip's place on the canvas at the
    /// time (its position and scale, the picture fitted to the frame; its turn and crop aside).
    /// False when either clip is missing or no point falls inside the tracked clip.
    pub fn follow(&mut self, follower: lightair_model::Id, tracked: lightair_model::Id, points: &[TrackPoint]) -> bool {
        let Some(src) = self.clip(tracked).cloned() else { return false };
        let Some(m) = self.media(src.media).cloned() else { return false };
        let (fw, fh) = (self.size.0 as f32, self.size.1 as f32);
        let (_, _, bw, bh) = crate::compose::fit(m.width.max(1) as f32 / m.height.max(1) as f32, 0.0, 0.0, fw, fh);
        // where a point of the tracked picture is on the canvas (offset from the centre, pixels)
        let on_canvas = |p: &TrackPoint, t: u64| {
            let tr = src.transform_at(t);
            ((p.x - 0.5) * bw * tr.scale + tr.x, (p.y - 0.5) * bh * tr.scale + tr.y)
        };
        let moments: Vec<(u64, (f32, f32))> = points
            .iter()
            .filter(|p| p.at_ms >= src.in_ms && p.at_ms < src.out_ms)
            .map(|p| {
                let t = src.start_ms + src.rel_of((p.at_ms - src.in_ms) as f64).round() as u64;
                (t, on_canvas(p, t))
            })
            .collect();
        // (where tracking started: the first point given, forward or back)
        let Some(&(t0, first)) = moments.first() else { return false };
        let mut moments = moments;
        moments.sort_by_key(|(t, _)| *t);
        let Some(c) = self.clip_mut(follower) else { return false };
        let now = c.transform_at(t0);
        let (ox, oy) = (now.x - first.0, now.y - first.1);
        let rel = |t: u64| t.saturating_sub(c.start_ms).min(c.len_ms());
        let kx = moments.iter().map(|(t, p)| crate::keys::Key::new(rel(*t), p.0 + ox)).collect();
        let ky = moments.iter().map(|(t, p)| crate::keys::Key::new(rel(*t), p.1 + oy)).collect();
        c.migrate_keyframes();
        c.anim.insert("x".into(), kx);
        c.anim.insert("y".into(), ky);
        true
    }
}
