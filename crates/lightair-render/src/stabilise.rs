//! Stabilisation: camera shake taken out of a video clip. A clip is studied once: every frame of
//! its stretch of the medium is read small, in grey; corners are found in one frame (the
//! strongest in each cell of a grid, so they're spread over the picture) and followed into the
//! next by Lucas–Kanade on an image pyramid, from a first guess found by matching the whole
//! picture at the coarsest level; a similarity (move, turn, zoom) is fitted to them with RANSAC,
//! so what moves on its own (a person walking through) is outvoted by the scene. The motions,
//! added up, are the camera's path; it's kept in the cache beside proxies and waveforms, named
//! by the medium's content and the stretch studied.
//!
//! What's drawn comes from the path without studying again: the path smoothed (a Gaussian as
//! wide as the smoothness asks), the difference taken out in proportion to the strength, and the
//! picture zoomed in just enough that no edge shows ([`plan`]). The renderer asks for each
//! frame's correction ([`warp_at`]) and draws the picture through it: its window into the
//! picture moved and narrowed, and turned ([`Warp::apply`]).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::media::{self, MediaError};
use crate::sequence::{Clip, Media};

/// A clip's stabilisation, as the project keeps it.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Stabilise {
    /// How much of the shake is taken out (0..1).
    #[serde(default = "Stabilise::default_strength")]
    pub strength: f32,
    /// How long a movement can be before it's kept (ms): the smoothing's width.
    #[serde(default = "Stabilise::default_smoothness")]
    pub smoothness_ms: u32,
    #[serde(default)]
    pub crop: StabiliseCrop,
    /// The stretch of the medium studied (source ms, from and to), once it has been: its path
    /// is in the cache ([`path_file`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub analysed: Option<(u64, u64)>,
}

impl Default for Stabilise {
    fn default() -> Self {
        Stabilise {
            strength: Self::default_strength(),
            smoothness_ms: Self::default_smoothness(),
            crop: StabiliseCrop::Auto,
            analysed: None,
        }
    }
}

impl Stabilise {
    fn default_strength() -> f32 {
        0.7
    }

    fn default_smoothness() -> u32 {
        800
    }

    /// Whether the study covers `clip`'s stretch of its medium (else it's out of date: the clip
    /// was trimmed out past it).
    pub fn covers(&self, clip: &Clip) -> bool {
        self.analysed.is_some_and(|(a, b)| a <= clip.in_ms + 1 && clip.out_ms <= b + 1)
    }
}

/// How the picture is zoomed so its moving edges don't show.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StabiliseCrop {
    /// Just enough for the whole clip (at most [`MAX_ZOOM`]); the correction held back where
    /// even that isn't enough.
    #[default]
    Auto,
    /// This much (a fraction: 0.06 zooms in 6%) for the whole clip, the correction held back to
    /// what it hides.
    Fixed(f32),
    /// None: the edges move.
    None,
}

/// The most Auto zooms in.
pub const MAX_ZOOM: f32 = 1.25;

/// The widest frames are studied at.
const WIDTH: u32 = 480;

/// One frame studied: when it's shown and how the picture moved since the frame before.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Step {
    /// Source time of the frame (ms).
    pub at_ms: f64,
    /// The scene's move since the frame before, in fractions of the picture's width (both).
    pub dx: f32,
    pub dy: f32,
    /// Its turn (radians, clockwise on screen) and zoom (log of the scale), about the centre.
    pub turn: f32,
    pub zoom: f32,
    /// The share of the followed points that agreed (0: lost, nothing could be followed).
    pub sure: f32,
}

/// The camera's path through a stretch of a medium: a step a frame.
#[derive(Debug, Clone, PartialEq)]
pub struct CameraPath {
    /// The picture's height over its width (the units steps are in).
    pub aspect: f32,
    pub steps: Vec<Step>,
}

/// Under this share of agreeing points a frame counts as lost.
const SURE: f32 = 0.25;

impl CameraPath {
    /// Whether enough of it could be followed to be worth using (a fifth or less lost).
    pub fn trackable(&self) -> bool {
        let lost = self.steps.iter().skip(1).filter(|s| s.sure < SURE).count();
        self.steps.len() >= 2 && lost * 5 <= self.steps.len()
    }

    /// Written to `file` (small: 28 bytes a frame).
    pub fn save(&self, file: &Path) -> std::io::Result<()> {
        let mut out = Vec::with_capacity(16 + self.steps.len() * 28);
        out.extend_from_slice(b"LASTAB1\0");
        out.extend_from_slice(&self.aspect.to_le_bytes());
        out.extend_from_slice(&(self.steps.len() as u32).to_le_bytes());
        for s in &self.steps {
            out.extend_from_slice(&s.at_ms.to_le_bytes());
            for v in [s.dx, s.dy, s.turn, s.zoom, s.sure] {
                out.extend_from_slice(&v.to_le_bytes());
            }
        }
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        // written whole, then put in place: a reader never sees half of it
        let tmp = file.with_extension("part");
        std::fs::write(&tmp, out)?;
        std::fs::rename(tmp, file)
    }

    pub fn load(file: &Path) -> Option<CameraPath> {
        let b = std::fs::read(file).ok()?;
        if b.len() < 16 || &b[..8] != b"LASTAB1\0" {
            return None;
        }
        let f32_at = |i: usize| f32::from_le_bytes(b[i..i + 4].try_into().unwrap());
        let n = u32::from_le_bytes(b[12..16].try_into().ok()?) as usize;
        if b.len() < 16 + n * 28 {
            return None;
        }
        let steps = (0..n)
            .map(|k| {
                let i = 16 + k * 28;
                Step {
                    at_ms: f64::from_le_bytes(b[i..i + 8].try_into().unwrap()),
                    dx: f32_at(i + 8),
                    dy: f32_at(i + 12),
                    turn: f32_at(i + 16),
                    zoom: f32_at(i + 20),
                    sure: f32_at(i + 24),
                }
            })
            .collect();
        Some(CameraPath { aspect: f32_at(8), steps })
    }
}

/// Where the path of `media`'s stretch `range` (source ms) is kept: named by the file's content,
/// so it's found again wherever the file goes.
pub fn path_file(media: &Media, (from, to): (u64, u64)) -> PathBuf {
    let name = crate::sequence::content_name(&media.path).unwrap_or_else(|| {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        media.path.hash(&mut h);
        format!("{:016x}", h.finish())
    });
    crate::sound::cache().join("stabilise").join(format!("{name}-{from}-{to}.path"))
}

/// The frames of `media` from `from_ms` to `to_ms` studied, a step a frame (at the file's own
/// rate). `progress(fraction)` returns false to stop (an error then).
pub fn analyse(
    media: &Media,
    (from_ms, to_ms): (u64, u64),
    mut progress: impl FnMut(f32) -> bool,
) -> Result<CameraPath, MediaError> {
    let (mw, mh) = (media.width.max(1), media.height.max(1));
    // a proxy reads quicker, and its picture is the same
    let file = media.proxy().unwrap_or_else(|| media.path.clone());
    let fps = media::probe(&media.path).map(|p| p.fps).ok().filter(|f| *f > 1.0 && *f < 241.0).unwrap_or(30.0);
    let k = (WIDTH as f32 / mw as f32).min(1.0);
    let size = (((mw as f32 * k) as u32).max(32) & !1, ((mh as f32 * k) as u32).max(32) & !1);
    let period = 1000.0 / fps;
    // read on the frames' own times (a file's frames are at whole periods from 0), so each step
    // is one frame of the file, the one the player shows at that time
    let start = ((from_ms as f64 / period).floor() * period).max(0.0);
    let span = (to_ms as f64 - start).max(1.0);
    let mut reader = media::backend().video(&file, start.round() as u64, fps, size)?;
    let (w, h) = (size.0 as usize, size.1 as usize);
    let mut buf = Vec::new();
    let mut prev: Option<Pyramid> = None;
    let mut steps = Vec::new();
    let mut n = 0u64;
    while reader.next(&mut buf) {
        let at = start + n as f64 * period;
        n += 1;
        if at > to_ms as f64 {
            break;
        }
        if buf.len() < w * h * 4 {
            continue;
        }
        let cur = Pyramid::of(&grey(&buf, w, h), w, h);
        let (m, sure) = match &prev {
            None => (Similarity::IDENTITY, 1.0),
            Some(p) => motion(p, &cur),
        };
        steps.push(Step {
            at_ms: at,
            dx: m.tx / w as f32,
            dy: m.ty / w as f32,
            turn: m.b.atan2(m.a),
            zoom: (m.a * m.a + m.b * m.b).sqrt().max(1e-3).ln(),
            sure,
        });
        prev = Some(cur);
        if !progress(((at - start) / span).clamp(0.0, 1.0) as f32) {
            return Err(MediaError::Failed("stopped".into()));
        }
    }
    if steps.is_empty() {
        return Err(MediaError::Unreadable(media.path.clone()));
    }
    Ok(CameraPath { aspect: h as f32 / w as f32, steps })
}

// ---------------------------------------------------------------------------------------------
// following the picture from one frame to the next

/// A frame's grey (0..1) from RGBA.
fn grey(rgba: &[u8], w: usize, h: usize) -> Vec<f32> {
    rgba.as_chunks::<4>().0[..w * h]
        .iter()
        .map(|p| (0.299 * p[0] as f32 + 0.587 * p[1] as f32 + 0.114 * p[2] as f32) / 255.0)
        .collect()
}

#[derive(Clone)]
struct Image {
    w: usize,
    h: usize,
    px: Vec<f32>,
}

impl Image {
    fn at(&self, x: usize, y: usize) -> f32 {
        self.px[y * self.w + x]
    }

    /// Between pixels, clamped at the edge.
    fn sample(&self, x: f32, y: f32) -> f32 {
        let x = x.clamp(0.0, (self.w - 1) as f32);
        let y = y.clamp(0.0, (self.h - 1) as f32);
        let (x0, y0) = (x.floor() as usize, y.floor() as usize);
        let (x1, y1) = ((x0 + 1).min(self.w - 1), (y0 + 1).min(self.h - 1));
        let (fx, fy) = (x - x0 as f32, y - y0 as f32);
        let top = self.at(x0, y0) * (1.0 - fx) + self.at(x1, y0) * fx;
        let bottom = self.at(x0, y1) * (1.0 - fx) + self.at(x1, y1) * fx;
        top * (1.0 - fy) + bottom * fy
    }

    /// Half the size, a 2×2 average (on a light blur, so nothing aliases).
    fn half(&self) -> Image {
        let (w, h) = (self.w / 2, self.h / 2);
        let mut px = Vec::with_capacity(w * h);
        for y in 0..h {
            for x in 0..w {
                let (sx, sy) = (x * 2, y * 2);
                let mut sum = 0.0;
                let mut n = 0.0;
                for dy in -1i32..=2 {
                    for dx in -1i32..=2 {
                        let wt = if (0..=1).contains(&dx) && (0..=1).contains(&dy) { 2.0 } else { 1.0 };
                        let xx = (sx as i32 + dx).clamp(0, self.w as i32 - 1) as usize;
                        let yy = (sy as i32 + dy).clamp(0, self.h as i32 - 1) as usize;
                        sum += self.at(xx, yy) * wt;
                        n += wt;
                    }
                }
                px.push(sum / n);
            }
        }
        Image { w, h, px }
    }
}

/// A frame at full, half, quarter and eighth size.
struct Pyramid {
    levels: Vec<Image>,
}

const LEVELS: usize = 4;

impl Pyramid {
    fn of(px: &[f32], w: usize, h: usize) -> Pyramid {
        let mut levels = vec![Image { w, h, px: px.to_vec() }];
        while levels.len() < LEVELS && levels.last().is_some_and(|l| l.w >= 40 && l.h >= 24) {
            let next = levels.last().unwrap().half();
            levels.push(next);
        }
        Pyramid { levels }
    }
}

/// A point and where it went.
type Pair = ((f32, f32), (f32, f32));

/// q = [a −b; b a]·p + t, about the picture's centre (pixels of the full level).
#[derive(Debug, Clone, Copy, PartialEq)]
struct Similarity {
    a: f32,
    b: f32,
    tx: f32,
    ty: f32,
}

impl Similarity {
    const IDENTITY: Similarity = Similarity { a: 1.0, b: 0.0, tx: 0.0, ty: 0.0 };

    fn map(&self, (x, y): (f32, f32)) -> (f32, f32) {
        (self.a * x - self.b * y + self.tx, self.b * x + self.a * y + self.ty)
    }

    /// From two points and where they went (None: the two are one).
    fn through(p: [(f32, f32); 2], q: [(f32, f32); 2]) -> Option<Similarity> {
        let (px, py) = (p[1].0 - p[0].0, p[1].1 - p[0].1);
        let (qx, qy) = (q[1].0 - q[0].0, q[1].1 - q[0].1);
        let d = px * px + py * py;
        if d < 4.0 {
            return None;
        }
        // (a + ib) = (qx + i qy) / (px + i py)
        let a = (qx * px + qy * py) / d;
        let b = (qy * px - qx * py) / d;
        let tx = q[0].0 - (a * p[0].0 - b * p[0].1);
        let ty = q[0].1 - (b * p[0].0 + a * p[0].1);
        Some(Similarity { a, b, tx, ty })
    }

    /// The least-squares fit to pairs.
    fn fit(pairs: &[Pair]) -> Option<Similarity> {
        let n = pairs.len() as f32;
        if pairs.len() < 2 {
            return None;
        }
        let (mut px, mut py, mut qx, mut qy) = (0.0, 0.0, 0.0, 0.0);
        for (p, q) in pairs {
            px += p.0;
            py += p.1;
            qx += q.0;
            qy += q.1;
        }
        let (px, py, qx, qy) = (px / n, py / n, qx / n, qy / n);
        let (mut num_a, mut num_b, mut den) = (0.0, 0.0, 0.0);
        for (p, q) in pairs {
            let (ux, uy, vx, vy) = (p.0 - px, p.1 - py, q.0 - qx, q.1 - qy);
            num_a += ux * vx + uy * vy;
            num_b += ux * vy - uy * vx;
            den += ux * ux + uy * uy;
        }
        if den < 1e-3 {
            return None;
        }
        let (a, b) = (num_a / den, num_b / den);
        Some(Similarity { a, b, tx: qx - (a * px - b * py), ty: qy - (b * px + a * py) })
    }

    /// Whether it's a camera's shake (not a wild fit): under a tenth's zoom, 15° of turn.
    fn plausible(&self) -> bool {
        let s = (self.a * self.a + self.b * self.b).sqrt();
        (0.9..1.1).contains(&s) && self.b.atan2(self.a).abs() < 0.26
    }
}

/// Corners worth following: the strongest (least eigenvalue of the structure tensor) in each
/// cell of a grid, away from the edges.
fn corners(img: &Image) -> Vec<(f32, f32)> {
    let (w, h) = (img.w, img.h);
    const BORDER: usize = 10;
    if w < BORDER * 3 || h < BORDER * 3 {
        return Vec::new();
    }
    // gradients
    let mut gx = vec![0.0f32; w * h];
    let mut gy = vec![0.0f32; w * h];
    for y in 1..h - 1 {
        for x in 1..w - 1 {
            gx[y * w + x] = (img.at(x + 1, y) - img.at(x - 1, y)) * 0.5;
            gy[y * w + x] = (img.at(x, y + 1) - img.at(x, y - 1)) * 0.5;
        }
    }
    let (cols, rows) = (20usize, 12usize);
    let mut best: Vec<(f32, (f32, f32))> = vec![(0.0, (0.0, 0.0)); cols * rows];
    let mut strongest = 0.0f32;
    for y in (BORDER..h - BORDER).step_by(2) {
        for x in (BORDER..w - BORDER).step_by(2) {
            let (mut xx, mut xy, mut yy) = (0.0, 0.0, 0.0);
            for dy in -2i32..=2 {
                for dx in -2i32..=2 {
                    let i = (y as i32 + dy) as usize * w + (x as i32 + dx) as usize;
                    xx += gx[i] * gx[i];
                    xy += gx[i] * gy[i];
                    yy += gy[i] * gy[i];
                }
            }
            let tr = (xx + yy) * 0.5;
            let least = tr - ((xx - yy) * (xx - yy) * 0.25 + xy * xy).sqrt();
            strongest = strongest.max(least);
            let cell = (y * rows / h) * cols + x * cols / w;
            if least > best[cell].0 {
                best[cell] = (least, (x as f32, y as f32));
            }
        }
    }
    // weak ones (flat sky, a wall) are noise
    let floor = (strongest * 0.02).max(2e-5);
    best.into_iter().filter(|(v, _)| *v > floor).map(|(_, p)| p).collect()
}

/// The whole picture's move at the coarsest level: the shift (in its pixels) that matches the
/// middle of `a` to `b` best.
fn coarse_shift(a: &Image, b: &Image) -> (f32, f32) {
    const R: i32 = 6;
    let (w, h) = (a.w as i32, a.h as i32);
    let (x0, x1, y0, y1) = (w / 6 + R, w - w / 6 - R, h / 6 + R, h - h / 6 - R);
    if x1 <= x0 || y1 <= y0 {
        return (0.0, 0.0);
    }
    let mut best = (f32::MAX, (0, 0));
    for dy in -R..=R {
        for dx in -R..=R {
            let mut sad = 0.0;
            for y in y0..y1 {
                for x in x0..x1 {
                    sad += (a.at(x as usize, y as usize) - b.at((x + dx) as usize, (y + dy) as usize)).abs();
                }
            }
            // a small preference for no move (a flat picture matches anywhere)
            let sad = sad * (1.0 + 0.002 * (dx * dx + dy * dy) as f32);
            if sad < best.0 {
                best = (sad, (dx, dy));
            }
        }
    }
    (best.1.0 as f32, best.1.1 as f32)
}

/// `p` (full-level pixels) followed from `a` into `b` by Lucas–Kanade down the pyramid, from
/// `guess` (its move at the full level). Where it went, or None when it can't be told.
fn follow(a: &Pyramid, b: &Pyramid, p: (f32, f32), guess: (f32, f32)) -> Option<(f32, f32)> {
    const HALF: i32 = 4;
    let top = a.levels.len().min(b.levels.len()) - 1;
    let mut d = (guess.0 / (1 << top) as f32, guess.1 / (1 << top) as f32);
    for level in (0..=top).rev() {
        let (ia, ib) = (&a.levels[level], &b.levels[level]);
        let k = 1.0 / (1 << level) as f32;
        let (px, py) = (p.0 * k, p.1 * k);
        // the window's look and gradients in `a`
        let mut look = Vec::with_capacity(81);
        let (mut gxx, mut gxy, mut gyy) = (0.0f32, 0.0f32, 0.0f32);
        for dy in -HALF..=HALF {
            for dx in -HALF..=HALF {
                let (x, y) = (px + dx as f32, py + dy as f32);
                let ix = (ia.sample(x + 1.0, y) - ia.sample(x - 1.0, y)) * 0.5;
                let iy = (ia.sample(x, y + 1.0) - ia.sample(x, y - 1.0)) * 0.5;
                look.push((ia.sample(x, y), ix, iy));
                gxx += ix * ix;
                gxy += ix * iy;
                gyy += iy * iy;
            }
        }
        let det = gxx * gyy - gxy * gxy;
        if det < 1e-7 {
            return None;
        }
        for _ in 0..10 {
            let (mut bx, mut by) = (0.0, 0.0);
            let mut i = 0;
            for dy in -HALF..=HALF {
                for dx in -HALF..=HALF {
                    let (v, ix, iy) = look[i];
                    i += 1;
                    let diff = v - ib.sample(px + dx as f32 + d.0, py + dy as f32 + d.1);
                    bx += diff * ix;
                    by += diff * iy;
                }
            }
            let (sx, sy) = ((gyy * bx - gxy * by) / det, (gxx * by - gxy * bx) / det);
            d = (d.0 + sx, d.1 + sy);
            if sx * sx + sy * sy < 0.0009 {
                break;
            }
        }
        if level > 0 {
            d = (d.0 * 2.0, d.1 * 2.0);
        }
    }
    let q = (p.0 + d.0, p.1 + d.1);
    let full = &b.levels[0];
    if q.0 < 1.0 || q.1 < 1.0 || q.0 > (full.w - 2) as f32 || q.1 > (full.h - 2) as f32 {
        return None;
    }
    // what it found must look like what it followed
    let ia = &a.levels[0];
    let mut err = 0.0;
    for dy in -HALF..=HALF {
        for dx in -HALF..=HALF {
            err += (ia.sample(p.0 + dx as f32, p.1 + dy as f32) - full.sample(q.0 + dx as f32, q.1 + dy as f32)).abs();
        }
    }
    (err / 81.0 < 0.06).then_some(q)
}

/// How the picture moved from `a` to `b`, and the share of points that agreed (0: lost).
fn motion(a: &Pyramid, b: &Pyramid) -> (Similarity, f32) {
    let full = &a.levels[0];
    let (cx, cy) = (full.w as f32 / 2.0, full.h as f32 / 2.0);
    let top = a.levels.len().min(b.levels.len()) - 1;
    let shift = coarse_shift(&a.levels[top], &b.levels[top]);
    let guess = (shift.0 * (1 << top) as f32, shift.1 * (1 << top) as f32);
    let pairs: Vec<Pair> = corners(full)
        .into_iter()
        .filter_map(|p| {
            // followed there and back: a point that doesn't come back where it started was lost
            // on the way (a repeating pattern, something passing in front)
            let q = follow(a, b, p, guess)?;
            let back = follow(b, a, q, (p.0 - q.0, p.1 - q.1))?;
            ((back.0 - p.0).powi(2) + (back.1 - p.1).powi(2) < 0.5).then_some(((p.0 - cx, p.1 - cy), (q.0 - cx, q.1 - cy)))
        })
        .collect();
    // too few to fit a turn to: the move most of them made (or, with none, the whole picture's),
    // counted as lost
    let fallback = |pairs: &[Pair]| {
        if pairs.len() < 3 {
            return Similarity { tx: guess.0, ty: guess.1, ..Similarity::IDENTITY };
        }
        let mut dx: Vec<f32> = pairs.iter().map(|(p, q)| q.0 - p.0).collect();
        let mut dy: Vec<f32> = pairs.iter().map(|(p, q)| q.1 - p.1).collect();
        dx.sort_by(f32::total_cmp);
        dy.sort_by(f32::total_cmp);
        Similarity { tx: dx[dx.len() / 2], ty: dy[dy.len() / 2], ..Similarity::IDENTITY }
    };
    if pairs.len() < 8 {
        return (fallback(&pairs), 0.0);
    }
    // RANSAC: the move most points agree on (to a pixel and a half), from pairs of them
    let mut seed = 0x9E37_79B9_7F4A_7C15u64 ^ pairs.len() as u64;
    let mut rand = |n: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % n as u64) as usize
    };
    const NEAR: f32 = 1.5 * 1.5;
    let agree = |m: &Similarity| {
        pairs
            .iter()
            .filter(|(p, q)| {
                let r = m.map(*p);
                (r.0 - q.0).powi(2) + (r.1 - q.1).powi(2) < NEAR
            })
            .count()
    };
    let mut best = (0usize, Similarity::IDENTITY);
    for _ in 0..200 {
        let (i, j) = (rand(pairs.len()), rand(pairs.len()));
        if i == j {
            continue;
        }
        let Some(m) = Similarity::through([pairs[i].0, pairs[j].0], [pairs[i].1, pairs[j].1]) else { continue };
        if !m.plausible() {
            continue;
        }
        let n = agree(&m);
        if n > best.0 {
            best = (n, m);
        }
    }
    if best.0 < 8 {
        return (fallback(&pairs), 0.0);
    }
    // refitted to all that agree (twice: the refit may gather a few more)
    let mut m = best.1;
    for _ in 0..2 {
        let inliers: Vec<_> = pairs
            .iter()
            .copied()
            .filter(|(p, q)| {
                let r = m.map(*p);
                (r.0 - q.0).powi(2) + (r.1 - q.1).powi(2) < NEAR
            })
            .collect();
        match Similarity::fit(&inliers) {
            Some(f) if f.plausible() => m = f,
            _ => break,
        }
    }
    let sure = agree(&m) as f32 / pairs.len() as f32;
    if sure < SURE { (fallback(&pairs), sure) } else { (m, sure) }
}

// ---------------------------------------------------------------------------------------------
// from the path to what's drawn

/// A frame's correction: the picture moved (fractions of its width), turned (radians) and scaled
/// about its centre, then the whole zoomed in by `zoom`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Warp {
    pub dx: f32,
    pub dy: f32,
    pub turn: f32,
    pub scale: f32,
    pub zoom: f32,
}

impl Warp {
    const NONE: Warp = Warp { dx: 0.0, dy: 0.0, turn: 0.0, scale: 1.0, zoom: 1.0 };

    /// Where a point of the stabilised, zoomed picture comes from in the original (both centred,
    /// in widths).
    fn source_of(&self, (x, y): (f32, f32)) -> (f32, f32) {
        let (x, y) = (x / self.zoom - self.dx, y / self.zoom - self.dy);
        let (s, c) = (-self.turn).sin_cos();
        ((c * x - s * y) / self.scale, (s * x + c * y) / self.scale)
    }

    /// The window `uv` (x, y, w, h: fractions of the stabilised picture, as a clip's crop gives
    /// it) into a picture `size` pixels big, as the window into the original to draw, and the
    /// turn the compositor gives it about the window's centre.
    pub fn apply(&self, uv: (f32, f32, f32, f32), size: (u32, u32)) -> ((f32, f32, f32, f32), f32) {
        let aspect = size.1.max(1) as f32 / size.0.max(1) as f32;
        let centre = ((uv.0 + uv.2 / 2.0 - 0.5), (uv.1 + uv.3 / 2.0 - 0.5) * aspect);
        let (sx, sy) = self.source_of(centre);
        let (cx, cy) = (sx + 0.5, sy / aspect + 0.5);
        let k = 1.0 / (self.zoom * self.scale);
        let (w, h) = (uv.2 * k, uv.3 * k);
        ((cx - w / 2.0, cy - h / 2.0, w, h), -self.turn)
    }

    /// The least zoom (from 1 up to 4) at which the whole frame stays inside the picture, for a
    /// picture `aspect` (height over width) high.
    fn least_zoom(mut self, aspect: f32) -> f32 {
        let inside = |w: &Warp| {
            [(-0.5, -0.5), (0.5, -0.5), (-0.5, 0.5), (0.5, 0.5)].iter().all(|(x, y)| {
                let (sx, sy) = w.source_of((x * 1.0, y * aspect));
                sx.abs() <= 0.5 + 1e-5 && sy.abs() <= aspect * 0.5 + 1e-5
            })
        };
        self.zoom = 1.0;
        if inside(&self) {
            return 1.0;
        }
        let (mut lo, mut hi) = (1.0f32, 4.0f32);
        self.zoom = hi;
        if !inside(&self) {
            return f32::INFINITY;
        }
        for _ in 0..24 {
            let mid = (lo + hi) / 2.0;
            self.zoom = mid;
            if inside(&self) {
                hi = mid;
            } else {
                lo = mid;
            }
        }
        hi
    }
}

/// The corrections for a path with a clip's settings: a zoom for the whole clip, and per frame
/// (by source time) the move, turn and scale.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub zoom: f32,
    at: Vec<f64>,
    each: Vec<[f32; 4]>,
}

impl Plan {
    /// How much it crops (Auto's "6%"): the zoom past 1, as a fraction.
    pub fn crop(&self) -> f32 {
        self.zoom - 1.0
    }

    /// The correction for the frame shown at source time `ms` (the latest frame at or before it,
    /// `slack` ms early counting as at).
    pub fn at(&self, ms: f64, slack: f64) -> Warp {
        if self.at.is_empty() {
            return Warp::NONE;
        }
        let i = self.at.partition_point(|a| *a <= ms + slack).saturating_sub(1);
        let [dx, dy, turn, zoom] = self.each[i];
        Warp { dx, dy, turn, scale: zoom.exp(), zoom: self.zoom }
    }
}

/// `v` smoothed by a Gaussian of `sigma` samples, its ends mirrored (so a drift at an end
/// carries on through it instead of bending back).
fn smooth(v: &[f32], sigma: f32) -> Vec<f32> {
    let n = v.len();
    if n < 3 || sigma < 0.3 {
        return v.to_vec();
    }
    let r = (sigma * 3.0).ceil() as i64;
    let kernel: Vec<f32> = (-r..=r).map(|i| (-(i * i) as f32 / (2.0 * sigma * sigma)).exp()).collect();
    let sum: f32 = kernel.iter().sum();
    let at = |i: i64| -> f32 {
        if i < 0 {
            2.0 * v[0] - v[((-i) as usize).min(n - 1)]
        } else if i >= n as i64 {
            let j = (2 * (n as i64 - 1) - i).max(0) as usize;
            2.0 * v[n - 1] - v[j]
        } else {
            v[i as usize]
        }
    };
    (0..n as i64).map(|i| (-r..=r).zip(&kernel).map(|(o, k)| at(i + o) * k).sum::<f32>() / sum).collect()
}

/// The corrections for `path` with settings `s`.
pub fn plan(path: &CameraPath, s: &Stabilise) -> Plan {
    let n = path.steps.len();
    if n == 0 {
        return Plan { zoom: 1.0, at: Vec::new(), each: Vec::new() };
    }
    let period = if n > 1 { (path.steps[n - 1].at_ms - path.steps[0].at_ms) / (n - 1) as f64 } else { 33.3 }.max(1.0);
    // a movement shorter than the smoothness is taken out (a Gaussian passes periods of about
    // 7.5 sigma); its width in frames
    let sigma = (s.smoothness_ms as f64 / period / 3.0) as f32;
    // how much is taken out: eased, so the default (70%) already takes out most of the jitter
    // (91%), and the last stretch of the slider goes on to all of it
    let strength = 1.0 - (1.0 - s.strength.clamp(0.0, 1.0)).powi(2);
    // the camera's path: each channel's steps added up
    let mut raw = [vec![0.0f32; n], vec![0.0f32; n], vec![0.0f32; n], vec![0.0f32; n]];
    for (k, st) in path.steps.iter().enumerate().skip(1) {
        for (c, v) in [st.dx, st.dy, st.turn, st.zoom].into_iter().enumerate() {
            raw[c][k] = raw[c][k - 1] + v;
        }
    }
    let smoothed: Vec<Vec<f32>> = raw.iter().map(|r| smooth(r, sigma)).collect();
    let mut each: Vec<[f32; 4]> =
        (0..n).map(|k| [0, 1, 2, 3].map(|c| strength * (smoothed[c][k] - raw[c][k]))).collect();
    let aspect = path.aspect;
    let warp =
        |d: &[f32; 4], f: f32| Warp { dx: d[0] * f, dy: d[1] * f, turn: d[2] * f, scale: (d[3] * f).exp(), zoom: 1.0 };
    let zoom = match s.crop {
        StabiliseCrop::None => return Plan { zoom: 1.0, at: path.steps.iter().map(|s| s.at_ms).collect(), each },
        StabiliseCrop::Fixed(f) => 1.0 + f.clamp(0.0, 0.5),
        StabiliseCrop::Auto => each.iter().map(|d| warp(d, 1.0).least_zoom(aspect)).fold(1.0, f32::max).min(MAX_ZOOM),
    };
    // where a frame's correction needs more zoom than there is, it's held back (by the most that
    // fits), the holding back eased over the smoothness so it doesn't jump
    let fit: Vec<f32> = each
        .iter()
        .map(|d| {
            if warp(d, 1.0).least_zoom(aspect) <= zoom + 1e-4 {
                return 1.0;
            }
            let (mut lo, mut hi) = (0.0f32, 1.0f32);
            for _ in 0..16 {
                let mid = (lo + hi) / 2.0;
                if warp(d, mid).least_zoom(aspect) <= zoom { lo = mid } else { hi = mid }
            }
            lo
        })
        .collect();
    if fit.iter().any(|f| *f < 1.0) {
        let r = (sigma * 2.0).ceil().max(1.0) as usize;
        let least: Vec<f32> =
            (0..n).map(|k| fit[k.saturating_sub(r)..(k + r + 1).min(n)].iter().copied().fold(1.0, f32::min)).collect();
        let eased = smooth(&least, sigma.max(1.0));
        for (k, d) in each.iter_mut().enumerate() {
            let f = eased[k].min(fit[k]);
            *d = d.map(|v| v * f);
        }
    }
    Plan { zoom, at: path.steps.iter().map(|s| s.at_ms).collect(), each }
}

// ---------------------------------------------------------------------------------------------
// for the renderer: paths read once, plans worked out once per setting

type PlanKey = (PathBuf, u32, u32, u8, u32);

struct Kept {
    /// A medium's stretch → where its path is (naming it reads the file's start: once).
    files: HashMap<(PathBuf, u64, u64), PathBuf>,
    paths: HashMap<PathBuf, Option<Arc<CameraPath>>>,
    plans: HashMap<PlanKey, Arc<Plan>>,
}

static KEPT: Mutex<Option<Kept>> = Mutex::new(None);

fn with_kept<R>(f: impl FnOnce(&mut Kept) -> R) -> R {
    let mut g = KEPT.lock().unwrap_or_else(|e| e.into_inner());
    f(g.get_or_insert_with(|| Kept { files: HashMap::new(), paths: HashMap::new(), plans: HashMap::new() }))
}

/// A path written anew to `file`: read again when next needed.
pub fn forget(file: &Path) {
    with_kept(|k| {
        k.paths.remove(file);
        k.plans.retain(|key, _| key.0 != file);
    });
}

/// The plan for `clip` (stabilised and studied) of `media`, worked out once per setting.
pub fn plan_for(clip: &Clip, media: &Media) -> Option<Arc<Plan>> {
    let s = clip.stabilise.as_ref()?;
    let range = s.analysed?;
    let file = with_kept(|k| k.files.get(&(media.path.clone(), range.0, range.1)).cloned()).unwrap_or_else(|| {
        let f = path_file(media, range);
        with_kept(|k| k.files.insert((media.path.clone(), range.0, range.1), f.clone()));
        f
    });
    let (crop_kind, crop_v) = match s.crop {
        StabiliseCrop::Auto => (0, 0),
        StabiliseCrop::Fixed(f) => (1, f.to_bits()),
        StabiliseCrop::None => (2, 0),
    };
    let key: PlanKey = (file.clone(), s.strength.to_bits(), s.smoothness_ms, crop_kind, crop_v);
    if let Some(p) = with_kept(|k| k.plans.get(&key).cloned()) {
        return Some(p);
    }
    let path = match with_kept(|k| k.paths.get(&file).cloned()) {
        Some(p) => p,
        None => {
            let p = CameraPath::load(&file).map(Arc::new);
            with_kept(|k| k.paths.insert(file.clone(), p.clone()));
            p
        }
    }?;
    let p = Arc::new(plan(&path, s));
    with_kept(|k| {
        // a slider dragged makes many: only the latest few are kept
        if k.plans.len() > 32 {
            k.plans.clear();
        }
        k.plans.insert(key, p.clone());
    });
    Some(p)
}

/// The correction for `clip` at source time `source_ms` (the frame the player shows there, at
/// `fps`), when it's stabilised and studied.
pub fn warp_at(clip: &Clip, media: &Media, source_ms: u64, fps: f64) -> Option<Warp> {
    let plan = plan_for(clip, media)?;
    Some(plan.at(source_ms as f64, 1000.0 / fps.max(1.0) / 8.0))
}
