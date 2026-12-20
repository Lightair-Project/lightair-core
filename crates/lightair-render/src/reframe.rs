//! Auto-reframe (docs/plans/auto-reframe.md): a canvas copied to another shape keeps its
//! subject in the frame. A clip is studied once, the subject's place in the picture found a few
//! times a second and kept in the cache beside proxies and stabilisation's paths:
//!
//! - a video: the largest face, else a person, else what draws the eye (Apple's Vision on
//!   macOS, or Lightair's own motion and contrast study where Vision finds nothing and on other
//!   systems); a subject picked on the picture is followed by the motion tracker;
//! - a screen take: the pointer, from the take's input log (screen fractions).
//!
//! What's drawn comes from the study without studying again ([`plan`]): the place smoothed on
//! a critically damped follower (how slow, as asked), held still while the subject barely
//! moves, and cut to the new place (not panned) when it jumps. The renderer asks for each
//! frame's place ([`follow_at`]) and moves the picture under the frame so the subject is in it
//! ([`offset`]), never past the picture's edge.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::media::{self, MediaError};
use crate::sequence::{Clip, Media, MediaKind};

#[cfg(target_os = "macos")]
pub(crate) mod vision;

/// What a clip's frame follows.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Subject {
    /// The largest face in each shot, else the person, else what draws the eye.
    #[default]
    Auto,
    Person,
    Face,
    /// What was picked on the picture (x, y: fractions of it, at the clip's start).
    Pick(f32, f32),
}

impl Subject {
    /// What names its study in the cache.
    fn tag(&self) -> String {
        match self {
            Subject::Auto => "auto".into(),
            Subject::Person => "person".into(),
            Subject::Face => "face".into(),
            Subject::Pick(x, y) => format!("pick{:03}x{:03}", (x * 1000.0) as i32, (y * 1000.0) as i32),
        }
    }
}

/// A clip whose frame follows its subject, as the project keeps it (no `reframe`: the clip
/// is placed by its transform alone, fitted or filling).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Reframe {
    #[serde(default)]
    pub subject: Subject,
    /// 0 stays close to the subject .. 1 glides between places.
    #[serde(default = "Reframe::default_smoothness")]
    pub smoothness: f32,
    /// Where the subject sits from the top of the frame (0..1) when the picture is taller than
    /// the frame.
    #[serde(default = "Reframe::default_headroom")]
    pub headroom: f32,
    /// The stretch of the medium studied (source ms, from and to), once it has been: its study
    /// is in the cache ([`study_file`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub analysed: Option<(u64, u64)>,
}

impl Default for Reframe {
    fn default() -> Self {
        Reframe {
            subject: Subject::Auto,
            smoothness: Self::default_smoothness(),
            headroom: Self::default_headroom(),
            analysed: None,
        }
    }
}

impl Reframe {
    fn default_smoothness() -> f32 {
        0.6
    }

    fn default_headroom() -> f32 {
        0.35
    }

    /// Whether its study covers the stretch of the medium `clip` plays.
    pub fn covers(&self, clip: &Clip) -> bool {
        self.analysed.is_some_and(|(a, b)| a <= clip.in_ms && clip.out_ms <= b + 1)
    }
}

/// Whether reframing works on a clip: a video or a still (not made content, a compound or an
/// adjustment).
pub fn followable(clip: &Clip, media: Option<&Media>) -> bool {
    clip.content.is_none()
        && clip.compound.is_none()
        && !clip.adjustment
        && clip.angle.is_none()
        && media.is_some_and(|m| matches!(m.kind, MediaKind::Video | MediaKind::Image))
}

// ---------------------------------------------------------------------------------------------
// the study

/// Where the subject was at a moment of the medium.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Place {
    /// Source ms.
    pub at_ms: f64,
    /// Fractions of the picture (of the screen, for a pointer).
    pub x: f32,
    pub y: f32,
    /// Whether anything was found (a place carried over from before when not).
    pub found: bool,
}

/// The subject's places through a stretch of a medium.
#[derive(Debug, Clone, PartialEq)]
pub struct Study {
    /// The places are the pointer's, in fractions of the take's screen.
    pub screen: bool,
    pub places: Vec<Place>,
}

impl Study {
    /// Whether the subject was found often enough to follow (a fifth of the places or more).
    pub fn usable(&self) -> bool {
        let found = self.places.iter().filter(|p| p.found).count();
        found >= 1 && found * 5 >= self.places.len()
    }

    /// Written to `file` (small: 16 bytes a place).
    pub fn save(&self, file: &Path) -> std::io::Result<()> {
        let mut out = Vec::with_capacity(16 + self.places.len() * 17);
        out.extend_from_slice(b"LASUBJ1\0");
        out.extend_from_slice(&(self.screen as u32).to_le_bytes());
        out.extend_from_slice(&(self.places.len() as u32).to_le_bytes());
        for p in &self.places {
            out.extend_from_slice(&p.at_ms.to_le_bytes());
            out.extend_from_slice(&p.x.to_le_bytes());
            out.extend_from_slice(&p.y.to_le_bytes());
            out.push(p.found as u8);
        }
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = file.with_extension("part");
        std::fs::write(&tmp, out)?;
        std::fs::rename(tmp, file)
    }

    pub fn load(file: &Path) -> Option<Study> {
        let b = std::fs::read(file).ok()?;
        if b.len() < 16 || &b[..8] != b"LASUBJ1\0" {
            return None;
        }
        let screen = u32::from_le_bytes(b[8..12].try_into().ok()?) != 0;
        let n = u32::from_le_bytes(b[12..16].try_into().ok()?) as usize;
        if b.len() < 16 + n * 17 {
            return None;
        }
        let f32_at = |i: usize| f32::from_le_bytes(b[i..i + 4].try_into().unwrap());
        let places = (0..n)
            .map(|k| {
                let i = 16 + k * 17;
                Place {
                    at_ms: f64::from_le_bytes(b[i..i + 8].try_into().unwrap()),
                    x: f32_at(i + 8),
                    y: f32_at(i + 12),
                    found: b[i + 16] != 0,
                }
            })
            .collect();
        Some(Study { screen, places })
    }
}

/// Where the study of `media`'s stretch `range` (source ms) of `subject` is kept: named by the
/// file's content, so it's found again wherever the file goes.
pub fn study_file(media: &Media, (from, to): (u64, u64), subject: &Subject) -> PathBuf {
    let name = crate::sequence::content_name(&media.path).unwrap_or_else(|| {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        media.path.hash(&mut h);
        format!("{:016x}", h.finish())
    });
    crate::sound::cache().join("reframe").join(format!("{name}-{from}-{to}-{}.subject", subject.tag()))
}

/// Places a second a study makes.
const RATE: f64 = 6.0;
/// The widest frames are studied at.
const WIDTH: u32 = 640;

/// `media`'s stretch `range` studied for `subject`. `progress(fraction)` returns false to stop
/// (an error then).
pub fn analyse(
    media: &Media,
    range: (u64, u64),
    subject: Subject,
    mut progress: impl FnMut(f32) -> bool,
) -> Result<Study, MediaError> {
    if let Some(folder) = &media.studio_take {
        return pointer_study(folder, media, range, &mut progress);
    }
    let (mw, mh) = (media.width.max(1), media.height.max(1));
    let file = media.proxy().unwrap_or_else(|| media.path.clone());
    let k = (WIDTH as f32 / mw as f32).min(1.0);
    let size = (((mw as f32 * k) as u32).max(32) & !1, ((mh as f32 * k) as u32).max(32) & !1);
    let (w, h) = (size.0 as usize, size.1 as usize);
    let (from_ms, to_ms) = range;
    let period = 1000.0 / RATE;
    let span = (to_ms.saturating_sub(from_ms)).max(1) as f64;
    let mut reader = media::backend().video(&file, from_ms, RATE, size)?;
    let mut buf = Vec::new();
    let mut look = Looker::new(subject, (w, h));
    let mut places: Vec<Place> = Vec::new();
    let mut n = 0u64;
    while reader.next(&mut buf) {
        let at = from_ms as f64 + n as f64 * period;
        n += 1;
        if at > to_ms as f64 {
            break;
        }
        if buf.len() < w * h * 4 {
            continue;
        }
        let found = look.at(&buf);
        let (x, y, found) = match (found, places.last()) {
            (Some((x, y)), _) => (x, y, true),
            (None, Some(p)) => (p.x, p.y, false),
            (None, None) => (0.5, 0.5, false),
        };
        places.push(Place { at_ms: at, x, y, found });
        if !progress(((at - from_ms as f64) / span).clamp(0.0, 1.0) as f32) {
            return Err(MediaError::Failed("stopped".into()));
        }
        // a still has one frame
        if media.kind == MediaKind::Image {
            break;
        }
    }
    if places.is_empty() {
        return Err(MediaError::Unreadable(media.path.clone()));
    }
    Ok(Study { screen: false, places })
}

/// A take's pointer through the stretch, from its input log.
fn pointer_study(
    folder: &Path,
    media: &Media,
    (from_ms, to_ms): (u64, u64),
    progress: &mut dyn FnMut(f32) -> bool,
) -> Result<Study, MediaError> {
    let log = lightair_store::input_log::Log::read(&folder.join("input.bin"))
        .map_err(|_| MediaError::Unreadable(folder.join("input.bin")))?;
    let track = crate::pointer::Track::build(&log, media.duration_ms.max(to_ms), 0.4);
    let mut places = Vec::new();
    let step = 1000.0 / 30.0;
    let span = to_ms.saturating_sub(from_ms).max(1) as f64;
    let mut at = from_ms as f64;
    while at <= to_ms as f64 {
        match track.at_f(at, 1000.0) {
            Some(p) => places.push(Place { at_ms: at, x: p.x, y: p.y, found: true }),
            None => {
                let (x, y) = places.last().map_or((0.5, 0.5), |p: &Place| (p.x, p.y));
                places.push(Place { at_ms: at, x, y, found: false });
            }
        }
        at += step;
        if places.len() % 90 == 0 && !progress(((at - from_ms as f64) / span).clamp(0.0, 1.0) as f32) {
            return Err(MediaError::Failed("stopped".into()));
        }
    }
    if places.is_empty() {
        return Err(MediaError::Unreadable(folder.to_path_buf()));
    }
    Ok(Study { screen: true, places })
}

/// Finds the subject in each frame of a study, in order (it remembers the frame before and
/// where the subject was).
struct Looker {
    subject: Subject,
    size: (usize, usize),
    prev: Option<Vec<f32>>,
    last: Option<(f32, f32)>,
}

impl Looker {
    fn new(subject: Subject, size: (usize, usize)) -> Looker {
        Looker { subject, size, prev: None, last: None }
    }

    fn at(&mut self, rgba: &[u8]) -> Option<(f32, f32)> {
        let (w, h) = self.size;
        let grey = grey_of(rgba, w, h);
        let moved = self.prev.replace(grey.clone());
        let found = match self.subject {
            Subject::Pick(..) => return None,
            Subject::Face => self.faces(rgba).or_else(|| self.salient(rgba, &grey, moved.as_deref())),
            Subject::Person => self.people(rgba).or_else(|| self.salient(rgba, &grey, moved.as_deref())),
            Subject::Auto => {
                self.faces(rgba).or_else(|| self.people(rgba)).or_else(|| self.salient(rgba, &grey, moved.as_deref()))
            }
        };
        if found.is_some() {
            self.last = found;
        }
        found
    }

    #[cfg(target_os = "macos")]
    /// The box nearest to where the subject was among the large ones (so two people don't
    /// trade places), its centre and the point `up` of the way down it.
    fn choose(&self, boxes: &[[f32; 4]], down: f32) -> Option<(f32, f32)> {
        let biggest = boxes.iter().map(|b| b[2] * b[3]).fold(0.0f32, f32::max);
        if biggest <= 0.0 {
            return None;
        }
        let score = |b: &[f32; 4]| {
            let area = b[2] * b[3] / biggest;
            let near = self.last.map_or(0.0, |(x, y)| {
                1.0 - (((b[0] + b[2] / 2.0 - x).powi(2) + (b[1] + b[3] / 2.0 - y).powi(2)).sqrt() * 2.0).min(1.0)
            });
            area + 0.6 * near
        };
        let b = boxes.iter().max_by(|a, b| score(a).total_cmp(&score(b)))?;
        Some((b[0] + b[2] / 2.0, b[1] + b[3] * down))
    }

    #[cfg(target_os = "macos")]
    fn faces(&self, rgba: &[u8]) -> Option<(f32, f32)> {
        let boxes = vision::boxes(rgba, self.size.0, self.size.1, vision::Find::Faces);
        self.choose(&boxes, 0.5)
    }

    #[cfg(target_os = "macos")]
    fn people(&self, rgba: &[u8]) -> Option<(f32, f32)> {
        let boxes = vision::boxes(rgba, self.size.0, self.size.1, vision::Find::People);
        self.choose(&boxes, 0.35)
    }

    #[cfg(not(target_os = "macos"))]
    fn faces(&self, _rgba: &[u8]) -> Option<(f32, f32)> {
        None
    }

    #[cfg(not(target_os = "macos"))]
    fn people(&self, _rgba: &[u8]) -> Option<(f32, f32)> {
        None
    }

    /// What draws the eye: Vision's attention saliency on macOS, then Lightair's own study of
    /// motion and contrast.
    fn salient(&self, rgba: &[u8], grey: &[f32], prev: Option<&[f32]>) -> Option<(f32, f32)> {
        // something that clearly moves or stands out is Lightair's own to find (Vision's
        // saliency leans to the middle of the picture); otherwise Vision's
        let own = motion_and_contrast(rgba, grey, prev, self.size);
        if let Some((x, y, strength)) = own
            && strength >= CLEAR
        {
            return Some((x, y));
        }
        #[cfg(target_os = "macos")]
        if let Some(b) = vision::boxes(rgba, self.size.0, self.size.1, vision::Find::Salient).first() {
            return Some((b[0] + b[2] / 2.0, b[1] + b[3] / 2.0));
        }
        own.map(|(x, y, _)| (x, y))
    }
}

fn grey_of(rgba: &[u8], w: usize, h: usize) -> Vec<f32> {
    rgba.as_chunks::<4>().0[..w * h]
        .iter()
        .map(|p| (0.299 * p[0] as f32 + 0.587 * p[1] as f32 + 0.114 * p[2] as f32) / 255.0)
        .collect()
}

/// How strongly [`motion_and_contrast`] must find something for it to be trusted over Vision's
/// saliency.
const CLEAR: f32 = 0.3;

/// The place of most change and colour standing out from the rest of the picture, found on a
/// coarse grid: a cell scores by how far its colour is from the picture's average and, more,
/// by how much it changed since the frame before; the centre of the cells scoring at least
/// two thirds of the best (weighted) is the subject, with how strongly it stood out. `None`
/// when nothing does.
pub fn motion_and_contrast(
    rgba: &[u8],
    grey: &[f32],
    prev: Option<&[f32]>,
    (w, h): (usize, usize),
) -> Option<(f32, f32, f32)> {
    const GX: usize = 32;
    const GY: usize = 18;
    if w < GX || h < GY || rgba.len() < w * h * 4 {
        return None;
    }
    let mut colour = vec![[0.0f32; 3]; GX * GY];
    let mut motion = vec![0.0f32; GX * GY];
    let mut count = vec![0.0f32; GX * GY];
    // every second pixel is enough
    for y in (0..h).step_by(2) {
        let gy = y * GY / h;
        for x in (0..w).step_by(2) {
            let gx = x * GX / w;
            let c = gy * GX + gx;
            let p = &rgba[(y * w + x) * 4..(y * w + x) * 4 + 3];
            for k in 0..3 {
                colour[c][k] += p[k] as f32 / 255.0;
            }
            if let Some(pv) = prev {
                motion[c] += (grey[y * w + x] - pv[y * w + x]).abs();
            }
            count[c] += 1.0;
        }
    }
    let mut mean = [0.0f32; 3];
    for (c, n) in colour.iter_mut().zip(&count) {
        for k in 0..3 {
            c[k] /= n.max(1.0);
            mean[k] += c[k] / (GX * GY) as f32;
        }
    }
    let score: Vec<f32> = (0..GX * GY)
        .map(|c| {
            let d = (0..3).map(|k| (colour[c][k] - mean[k]).powi(2)).sum::<f32>().sqrt();
            let m = motion[c] / count[c].max(1.0);
            d * 0.6 + m * 6.0
        })
        .collect();
    let best = score.iter().copied().fold(0.0f32, f32::max);
    if best < 0.08 {
        return None;
    }
    let (mut sx, mut sy, mut sw) = (0.0f32, 0.0f32, 0.0f32);
    for (c, s) in score.iter().enumerate() {
        if *s >= best * 0.66 {
            let (gx, gy) = ((c % GX) as f32 + 0.5, (c / GX) as f32 + 0.5);
            sx += gx / GX as f32 * s;
            sy += gy / GY as f32 * s;
            sw += s;
        }
    }
    (sw > 0.0).then(|| (sx / sw, sy / sw, best))
}

/// A picked subject followed through the stretch by the motion tracker, as a study.
fn picked_study(
    media: &Media,
    (x, y): (f32, f32),
    range: (u64, u64),
    progress: impl FnMut(f32) -> bool,
) -> Result<Study, MediaError> {
    let step = (1000.0 / RATE) as u64;
    let points = crate::tracking::track(
        media,
        (x, y, 0.12, 0.12 * media.width as f32 / media.height.max(1) as f32),
        range,
        step,
        progress,
    )?;
    let places: Vec<Place> =
        points.iter().map(|p| Place { at_ms: p.at_ms as f64, x: p.x, y: p.y, found: p.confidence > 0.3 }).collect();
    if places.is_empty() {
        return Err(MediaError::Unreadable(media.path.clone()));
    }
    Ok(Study { screen: false, places })
}

/// As [`analyse`], and a picked subject (the motion tracker) too.
pub fn study(
    media: &Media,
    range: (u64, u64),
    subject: Subject,
    progress: impl FnMut(f32) -> bool,
) -> Result<Study, MediaError> {
    match subject {
        Subject::Pick(x, y) if media.studio_take.is_none() => picked_study(media, (x, y), range, progress),
        _ => analyse(media, range, subject, progress),
    }
}

// ---------------------------------------------------------------------------------------------
// the plan: the place, smoothed

/// The subject's place through a stretch as it's drawn: a place every [`DT`] ms.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    /// Source ms of the first place.
    pub from_ms: f64,
    pub screen: bool,
    pub at: Vec<(f32, f32)>,
    /// How many times the frame moved to a new place (a cut counts).
    pub moves: usize,
}

/// Plan resolution (ms).
const DT: f64 = 1000.0 / 30.0;

impl Plan {
    /// The place at source time `ms` (fractions), held at the ends.
    pub fn at(&self, ms: f64) -> (f32, f32) {
        let f = ((ms - self.from_ms) / DT).max(0.0);
        let i = (f as usize).min(self.at.len().saturating_sub(1));
        let k = (f - i as f64).clamp(0.0, 1.0) as f32;
        let a = self.at.get(i).copied().unwrap_or((0.5, 0.5));
        let b = self.at.get(i + 1).copied().unwrap_or(a);
        (a.0 + (b.0 - a.0) * k, a.1 + (b.1 - a.1) * k)
    }

    /// The path sampled every `step_ms` over the source stretch `from..to`, for baking.
    pub fn sample(&self, from: u64, to: u64, step_ms: u64) -> Vec<(u64, (f32, f32))> {
        let mut out = Vec::new();
        let mut t = from;
        while t <= to {
            out.push((t, self.at(t as f64)));
            t += step_ms.max(1);
        }
        out
    }
}

/// A jump between two places a study found this far apart (fractions) is a cut (another
/// shot, another person), not a movement.
const CUT: f32 = 0.3;

/// The study smoothed as `smoothness` asks (0..1): held where the subject barely moves, moved
/// to a place the subject left on a critically damped follower, cut at a jump.
pub fn plan(study: &Study, smoothness: f32) -> Plan {
    let s = smoothness.clamp(0.0, 1.0);
    let tau = (0.10 + 1.6 * s * s) as f64;
    let dead = 0.01 + 0.03 * s;
    let places = &study.places;
    let from = places.first().map_or(0.0, |p| p.at_ms);
    let to = places.last().map_or(0.0, |p| p.at_ms);
    let n = (((to - from) / DT).ceil() as usize + 1).max(1);
    // the raw place at each step: the found ones joined by straight lines (not across a cut or
    // a long gap, where it holds), the others carried
    let found: Vec<&Place> = places.iter().filter(|p| p.found).collect();
    let mut raw = vec![(0.5f32, 0.5f32); n];
    let mut cut = vec![false; n];
    if let Some(first) = found.first().copied().or(places.first()) {
        let mut j = 0usize;
        for (i, r) in raw.iter_mut().enumerate() {
            let t = from + i as f64 * DT;
            while j + 1 < found.len() && found[j + 1].at_ms <= t {
                j += 1;
            }
            *r = match (found.get(j), found.get(j + 1)) {
                (Some(a), Some(b)) if a.at_ms <= t => {
                    let jump = (b.x - a.x).abs().max((b.y - a.y).abs()) > CUT;
                    let gap = b.at_ms - a.at_ms;
                    if jump || gap > 1500.0 {
                        // hold, then cut when the next place is reached
                        (a.x, a.y)
                    } else {
                        let k = ((t - a.at_ms) / gap.max(1.0)) as f32;
                        (a.x + (b.x - a.x) * k, a.y + (b.y - a.y) * k)
                    }
                }
                (Some(a), _) if a.at_ms <= t => (a.x, a.y),
                _ => (first.x, first.y),
            };
        }
        // cuts: where the held place jumps
        for i in 1..n {
            let (a, b) = (raw[i - 1], raw[i]);
            cut[i] = (b.0 - a.0).abs().max((b.1 - a.1).abs()) > CUT * 0.9;
        }
    }
    // a little median to drop a wrong detection among right ones
    let med = |v: &mut Vec<(f32, f32)>| {
        let src = v.clone();
        for (i, slot) in v.iter_mut().enumerate().skip(2).take(src.len().saturating_sub(4)) {
            if (i - 2..=i + 2).any(|k| cut[k]) {
                continue;
            }
            let mut xs: Vec<f32> = (i - 2..=i + 2).map(|k| src[k].0).collect();
            let mut ys: Vec<f32> = (i - 2..=i + 2).map(|k| src[k].1).collect();
            xs.sort_by(f32::total_cmp);
            ys.sort_by(f32::total_cmp);
            *slot = (xs[2], ys[2]);
        }
    };
    med(&mut raw);
    // held while the subject stays within the dead zone of the held place
    let mut held = raw[0];
    let mut target = Vec::with_capacity(n);
    let mut moves = 1usize;
    let mut moving = false;
    for i in 0..n {
        let r = raw[i];
        if cut[i] {
            held = r;
            moves += 1;
            moving = false;
        } else {
            let (dx, dy) = (r.0 - held.0, r.1 - held.1);
            let dist = dx.abs().max(dy.abs());
            if dist > dead {
                if !moving {
                    moves += 1;
                    moving = true;
                }
                // follows at the zone's edge, not the subject's exact place
                let over = (dist - dead) / dist;
                held = (held.0 + dx * over, held.1 + dy * over);
            } else if dist < dead * 0.3 {
                moving = false;
            }
        }
        target.push((held, cut[i]));
    }
    // the follower: a critically damped one run forward and then backward over each stretch
    // between cuts, so it neither lags the subject nor runs ahead of it, and settles on the
    // subject's place as it holds still
    let dt = (DT / 1000.0) as f32;
    let omega = 1.0 / (tau as f32 * 0.35);
    let pass = |from: (f32, f32), aims: &mut dyn Iterator<Item = (f32, f32)>| -> Vec<(f32, f32)> {
        let (mut pos, mut vel) = (from, (0.0f32, 0.0f32));
        let mut out = Vec::new();
        for aim in aims {
            // sub-steps keep the spring accurate
            for _ in 0..4 {
                let h = dt / 4.0;
                let f = 1.0 + 2.0 * h * omega;
                let (hoo, hhoo) = (h * omega * omega, h * h * omega * omega);
                let inv = 1.0 / (f + hhoo);
                let step = |x: f32, v: f32, t: f32| ((f * x + h * v + hhoo * t) * inv, (v + hoo * (t - x)) * inv);
                (pos.0, vel.0) = step(pos.0, vel.0, aim.0);
                (pos.1, vel.1) = step(pos.1, vel.1, aim.1);
            }
            out.push(pos);
        }
        out
    };
    let mut at = Vec::with_capacity(n);
    let mut start = 0usize;
    while start < n {
        let end = (start + 1..n).find(|i| target[*i].1).unwrap_or(n);
        let seg: Vec<(f32, f32)> = target[start..end].iter().map(|t| t.0).collect();
        let fwd = pass(seg[0], &mut seg.iter().copied());
        let mut back = pass(fwd[fwd.len() - 1], &mut fwd.iter().rev().copied());
        back.reverse();
        at.extend(back);
        start = end;
    }
    Plan { from_ms: from, screen: study.screen, at, moves }
}

// ---------------------------------------------------------------------------------------------
// kept studies and plans

type PlanKey = (PathBuf, u32);

struct Kept {
    files: HashMap<(PathBuf, u64, u64, String), PathBuf>,
    studies: HashMap<PathBuf, Option<Arc<Study>>>,
    plans: HashMap<PlanKey, Arc<Plan>>,
}

static KEPT: Mutex<Option<Kept>> = Mutex::new(None);

fn with_kept<R>(f: impl FnOnce(&mut Kept) -> R) -> R {
    let mut g = KEPT.lock().unwrap_or_else(|e| e.into_inner());
    f(g.get_or_insert_with(|| Kept { files: HashMap::new(), studies: HashMap::new(), plans: HashMap::new() }))
}

/// A study written anew to `file`: read again when next needed.
pub fn forget(file: &Path) {
    with_kept(|k| {
        k.studies.remove(file);
        k.plans.retain(|key, _| key.0 != file);
    });
}

/// The plan for `clip` (reframed and studied) of `media`, worked out once per setting.
pub fn plan_for(clip: &Clip, media: &Media) -> Option<Arc<Plan>> {
    let r = clip.reframe.as_ref()?;
    let range = r.analysed?;
    let ident = (media.path.clone(), range.0, range.1, r.subject.tag());
    let file = with_kept(|k| k.files.get(&ident).cloned()).unwrap_or_else(|| {
        let f = study_file(media, range, &r.subject);
        with_kept(|k| k.files.insert(ident, f.clone()));
        f
    });
    let key: PlanKey = (file.clone(), r.smoothness.to_bits());
    if let Some(p) = with_kept(|k| k.plans.get(&key).cloned()) {
        return Some(p);
    }
    let study = match with_kept(|k| k.studies.get(&file).cloned()) {
        Some(s) => s,
        None => {
            let s = Study::load(&file).map(Arc::new);
            with_kept(|k| k.studies.insert(file.clone(), s.clone()));
            s
        }
    }?;
    let p = Arc::new(plan(&study, r.smoothness));
    with_kept(|k| {
        if k.plans.len() > 32 {
            k.plans.clear();
        }
        k.plans.insert(key, p.clone());
    });
    Some(p)
}

/// How many times `clip`'s frame moves (for the inspector's status), when it's studied.
pub fn moves_of(clip: &Clip, media: &Media) -> Option<usize> {
    plan_for(clip, media).map(|p| p.moves)
}

/// The subject's place for `clip` at source time `source_ms` (fractions of the picture, or of
/// the screen when `Plan::screen`), when it follows a subject and is studied.
pub fn follow_at(clip: &Clip, media: &Media, source_ms: u64) -> Option<((f32, f32), bool)> {
    let plan = plan_for(clip, media)?;
    Some((plan.at(source_ms as f64), plan.screen))
}

/// How far to move a picture drawn `draw` wide and tall, centred at `centre`, so the subject
/// at `at` (fractions of it) is in the middle of a `frame`, `headroom` of the way down it where
/// the picture has room to move up and down. The move never takes the picture's edge into the
/// frame; a picture no larger than the frame, across or down, doesn't move that way.
pub fn offset(at: (f32, f32), centre: (f32, f32), draw: (f32, f32), frame: (f32, f32), headroom: f32) -> (f32, f32) {
    let axis = |a: f32, c: f32, d: f32, f: f32, target: f32| {
        let d = d.abs();
        if d <= f + 0.5 {
            return 0.0;
        }
        // the subject now at c + (a − ½)·d; wanted at `target`
        let want = target - (c + (a - 0.5) * d);
        // keeping the frame inside the picture: c + m − d/2 ≤ 0 and c + m + d/2 ≥ f
        want.clamp(f - d / 2.0 - c, d / 2.0 - c)
    };
    (
        axis(at.0, centre.0, draw.0, frame.0, frame.0 * 0.5),
        axis(at.1, centre.1, draw.1, frame.1, frame.1 * headroom.clamp(0.1, 0.9)),
    )
}

/// How much to scale a picture of `aspect` (width over height) fitted in `frame` so it covers
/// the frame.
pub fn cover(aspect: f32, frame: (f32, f32)) -> f32 {
    let (_, _, fw, fh) = crate::compose::fit(aspect, 0.0, 0.0, frame.0, frame.1);
    (frame.0 / fw.max(1.0)).max(frame.1 / fh.max(1.0))
}
