//! Scene detection: where a video's picture changes from one scene to the next. A clip's frames
//! are read once at a small size (about 160 px wide, quicker than playing), and each frame is
//! scored against the one before it: how far the luma histogram moved, and how much of the
//! edges changed place. The scores are kept in the cache (like stabilisation's study), and the
//! sensitivity is applied to them afterwards ([`cuts`]), so moving it never reads the file
//! again. A scene is at least [`MIN_SCENE_MS`] long.

use std::path::{Path, PathBuf};

use crate::media::{self, MediaError};
use crate::sequence::Media;

/// The frames are read this wide (a proxy reads quicker, and its picture is the same).
const WIDTH: u32 = 160;
/// No scene is shorter.
pub const MIN_SCENE_MS: u64 = 500;
/// At most this many frames a second are read (a 60 fps file is read at 30).
const MAX_FPS: f64 = 30.0;
const BINS: usize = 32;

/// How much each frame differs from the one before it (0 to 1), over a stretch of a medium.
#[derive(Debug, Clone, PartialEq)]
pub struct Scores {
    /// The first frame's time on the medium (ms).
    pub start_ms: f64,
    /// A frame's length (ms).
    pub period_ms: f64,
    /// Frame `i`'s difference from frame `i - 1` (the first is 0).
    pub scores: Vec<f32>,
}

impl Scores {
    /// Written to `file` (4 bytes a frame).
    pub fn save(&self, file: &Path) -> std::io::Result<()> {
        let mut out = Vec::with_capacity(28 + self.scores.len() * 4);
        out.extend_from_slice(b"LASCN1\0\0");
        out.extend_from_slice(&self.start_ms.to_le_bytes());
        out.extend_from_slice(&self.period_ms.to_le_bytes());
        out.extend_from_slice(&(self.scores.len() as u32).to_le_bytes());
        for s in &self.scores {
            out.extend_from_slice(&s.to_le_bytes());
        }
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = file.with_extension("part");
        std::fs::write(&tmp, out)?;
        std::fs::rename(tmp, file)
    }

    pub fn load(file: &Path) -> Option<Scores> {
        let b = std::fs::read(file).ok()?;
        if b.len() < 28 || &b[..8] != b"LASCN1\0\0" {
            return None;
        }
        let n = u32::from_le_bytes(b[24..28].try_into().ok()?) as usize;
        if b.len() < 28 + n * 4 {
            return None;
        }
        Some(Scores {
            start_ms: f64::from_le_bytes(b[8..16].try_into().ok()?),
            period_ms: f64::from_le_bytes(b[16..24].try_into().ok()?),
            scores: (0..n).map(|k| f32::from_le_bytes(b[28 + k * 4..32 + k * 4].try_into().unwrap())).collect(),
        })
    }
}

/// Where the scores of `media`'s stretch `range` (source ms) are kept, named by the file's
/// content.
pub fn scores_file(media: &Media, (from, to): (u64, u64)) -> PathBuf {
    let name = crate::sequence::content_name(&media.path).unwrap_or_else(|| {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        media.path.hash(&mut h);
        format!("{:016x}", h.finish())
    });
    crate::sound::cache().join("scenes").join(format!("{name}-{from}-{to}.scores"))
}

/// A frame as its luma histogram (normalised) and its edge map.
struct Look {
    hist: [f32; BINS],
    edges: Vec<bool>,
}

fn look(rgba: &[u8], w: usize, h: usize) -> Look {
    let px = &rgba.as_chunks::<4>().0[..w * h];
    let grey: Vec<f32> = px.iter().map(|p| (0.299 * p[0] as f32 + 0.587 * p[1] as f32 + 0.114 * p[2] as f32) / 255.0).collect();
    let mut hist = [0f32; BINS];
    for g in &grey {
        hist[((g * BINS as f32) as usize).min(BINS - 1)] += 1.0;
    }
    let n = (w * h) as f32;
    hist.iter_mut().for_each(|v| *v /= n);
    let mut edges = vec![false; w * h];
    for y in 0..h.saturating_sub(1) {
        for x in 0..w.saturating_sub(1) {
            let i = y * w + x;
            let g = (grey[i] - grey[i + 1]).abs() + (grey[i] - grey[i + w]).abs();
            edges[i] = g > 0.12;
        }
    }
    Look { hist, edges }
}

/// How far `b` is from `a`: the histogram's distance (half the L1 distance, 0 to 1) and the share
/// of edge pixels that are in only one of them, weighed together.
fn distance(a: &Look, b: &Look) -> f32 {
    let hist: f32 = a.hist.iter().zip(&b.hist).map(|(x, y)| (x - y).abs()).sum::<f32>() / 2.0;
    let (mut either, mut both) = (0u32, 0u32);
    for (x, y) in a.edges.iter().zip(&b.edges) {
        if *x || *y {
            either += 1;
            if *x && *y {
                both += 1;
            }
        }
    }
    // (a still picture with few edges: the histogram decides)
    let edge = if either < 12 { hist } else { 1.0 - both as f32 / either as f32 };
    0.6 * hist + 0.4 * edge
}

/// The frames of `media` from `from_ms` to `to_ms` scored. `progress(fraction)` returns false to
/// stop (an error then).
pub fn analyse(media: &Media, (from_ms, to_ms): (u64, u64), mut progress: impl FnMut(f32) -> bool) -> Result<Scores, MediaError> {
    let (mw, mh) = (media.width.max(1), media.height.max(1));
    let file = media.proxy().unwrap_or_else(|| media.path.clone());
    let fps = media::probe(&media.path).map(|p| p.fps).ok().filter(|f| *f > 1.0 && *f < 241.0).unwrap_or(30.0).min(MAX_FPS);
    let k = (WIDTH as f32 / mw as f32).min(1.0);
    let size = (((mw as f32 * k) as u32).max(32) & !1, ((mh as f32 * k) as u32).max(32) & !1);
    let period = 1000.0 / fps;
    let start = ((from_ms as f64 / period).floor() * period).max(0.0);
    let span = (to_ms as f64 - start).max(1.0);
    let mut reader = media::backend().video(&file, start.round() as u64, fps, size)?;
    let (w, h) = (size.0 as usize, size.1 as usize);
    let mut buf = Vec::new();
    let mut prev: Option<Look> = None;
    let mut scores = Vec::new();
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
        let cur = look(&buf, w, h);
        scores.push(prev.as_ref().map_or(0.0, |p| distance(p, &cur)));
        prev = Some(cur);
        if !progress(((at - start) / span).clamp(0.0, 1.0) as f32) {
            return Err(MediaError::Failed("stopped".into()));
        }
    }
    if scores.is_empty() {
        return Err(MediaError::Unreadable(media.path.clone()));
    }
    Ok(Scores { start_ms: start, period_ms: period, scores })
}

/// The times (medium ms) the picture changes scene, at `sensitivity` (0 to 100: higher finds more,
/// softer ones too). A change counts when its score is high on its own and stands out from the
/// frames around it; of changes closer than [`MIN_SCENE_MS`] the strongest stays.
pub fn cuts(s: &Scores, sensitivity: u32) -> Vec<u64> {
    let f = sensitivity.min(100) as f32 / 100.0;
    let floor = 0.55 - 0.43 * f;
    let ratio = 6.0 - 3.5 * f;
    let n = s.scores.len();
    let reach = ((250.0 / s.period_ms).round() as usize).max(2);
    let mut found: Vec<(usize, f32)> = Vec::new();
    for i in 1..n {
        let v = s.scores[i];
        if v < floor {
            continue;
        }
        let (lo, hi) = (i.saturating_sub(reach), (i + reach + 1).min(n));
        let around = (lo..hi).filter(|j| *j != i);
        let (sum, cnt) = around.clone().fold((0.0, 0u32), |(a, c), j| (a + s.scores[j], c + 1));
        let mean = if cnt == 0 { 0.0 } else { sum / cnt as f32 };
        let top = around.map(|j| s.scores[j]).fold(0.0, f32::max);
        if v > ratio * mean.max(0.01) && v >= top {
            found.push((i, v));
        }
    }
    found.sort_by(|a, b| b.1.total_cmp(&a.1));
    let min = MIN_SCENE_MS as f64;
    let time = |i: usize| s.start_ms + i as f64 * s.period_ms;
    let last = time(n.saturating_sub(1));
    let mut kept: Vec<usize> = Vec::new();
    for (i, _) in found {
        let t = time(i);
        if t - s.start_ms < min || last - t < min {
            continue;
        }
        if kept.iter().all(|k| (time(*k) - t).abs() >= min) {
            kept.push(i);
        }
    }
    kept.sort();
    kept.into_iter().map(|i| time(i).round() as u64).collect()
}
