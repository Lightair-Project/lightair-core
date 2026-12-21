//! A take camera's person matte: where the person is in each frame, so the renderer can blur or
//! remove what's behind them (`Clip::background`, docs/plans/screen-studio-leftovers.md, SS2-4).
//!
//! A clip is studied once, in the background ([`analyse`]): each frame of its stretch read at
//! [`WIDTH`] wide, the person found by Apple's person segmentation at its most careful, the
//! edge snapped to the picture's own edges with a guided filter (hair and fingers follow the
//! picture, not the segmentation's coarse grid), and steadied over time where the picture
//! itself holds still (no flicker on a still background, no lag where the person moves). The
//! mattes are kept in the cache beside proxies and waveforms, named by the file's content and
//! the stretch, one deflated frame after another, and read back as the playhead needs them
//! ([`cached`]), so playing and exporting cost a small read and no segmentation.
//!
//! Until a clip is studied, [`person`] finds the person in the one frame being drawn (quicker
//! and coarser, with no steadying), so a change shows at once. Where nothing can segment (off
//! macOS) there's no matte and the camera is drawn as it is.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::media::{self, MediaError};
use crate::sequence::{Clip, Media};

/// A matte as the renderer gets it: its bytes (255 the person), size, and a name for what it is.
pub type Found = (Arc<Vec<u8>>, (u32, u32), u64);

/// Refined mattes are made and kept this wide (the height keeps the picture's shape).
pub const WIDTH: u32 = 640;

/// Live finds the person in the camera's picture scaled to this on its short side (the Effect
/// Stack tracker's analysis size).
pub const LIVE_SHORT: u32 = 720;

/// How a camera's person is found: as Live does (Vision's sequence at the effect's quality on
/// the picture at [`LIVE_SHORT`], its mask as it comes), or the Editor's careful way.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Mode {
    Live(u32),
    Refined,
}

impl Mode {
    pub fn of(look: &crate::cam_background::Look) -> Mode {
        if look.refine { Mode::Refined } else { Mode::Live(look.quality.min(2)) }
    }

    /// The size frames are read at for this mode.
    pub fn read_size(self, size: (u32, u32)) -> (u32, u32) {
        match self {
            Mode::Refined => size_of(size),
            Mode::Live(_) => {
                let (w, h) = (size.0.max(2), size.1.max(2));
                let k = (LIVE_SHORT as f32 / w.min(h) as f32).min(1.0);
                (((w as f32 * k) as u32).max(2) & !1, ((h as f32 * k) as u32).max(2) & !1)
            }
        }
    }
}

/// A matte file's first bytes.
const MAGIC: &[u8; 8] = b"LAMATTE2";

/// The matte's size for a picture of `size`: [`WIDTH`] wide at most, even sides.
pub fn size_of(size: (u32, u32)) -> (u32, u32) {
    let (w, h) = (size.0.max(2), size.1.max(2));
    let k = (WIDTH as f32 / w as f32).min(1.0);
    (((w as f32 * k) as u32).max(2) & !1, ((h as f32 * k) as u32).max(2) & !1)
}

// ---------------------------------------------------------------------------------------------
// one frame

/// One frame's matte as it's made: the picture's grey and the person's coverage (0..1), kept
/// to steady the next frame against.
pub struct Made {
    w: usize,
    h: usize,
    grey: Vec<f32>,
    pub matte: Vec<f32>,
}

impl Made {
    /// The coverage as bytes (255 the person).
    pub fn bytes(&self) -> Vec<u8> {
        self.matte.iter().map(|v| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8).collect()
    }
}

/// The person in `rgba` (`w`×`h`, already at the matte's size): segmented, its edge refined
/// against the picture, and steadied against `prev` (the frame before, studied the same way).
/// `None` where nothing can segment.
pub fn find(rgba: &[u8], w: usize, h: usize, careful: bool, prev: Option<&Made>) -> Option<Made> {
    if w == 0 || h == 0 || rgba.len() < w * h * 4 {
        return None;
    }
    let coarse = segment(rgba, w, h, careful)?;
    let grey: Vec<f32> = rgba.as_chunks::<4>().0[..w * h]
        .iter()
        .map(|p| (0.299 * p[0] as f32 + 0.587 * p[1] as f32 + 0.114 * p[2] as f32) / 255.0)
        .collect();
    // the segmentation's soft, blocky edge snapped to the picture's (He, Sun and Tang's guided
    // filter, the grey picture the guide): a window of about 1/120 of the width
    let r = (w / 120).max(2);
    let mut matte = guided(&grey, &coarse, w, h, r, 2e-3);
    // steadied: where this pixel of the picture is as it was, part of the last frame's matte is
    // kept (a still background doesn't flicker); where it changed, this frame's alone
    if let Some(p) = prev.filter(|p| p.w == w && p.h == h) {
        for (i, m) in matte.iter_mut().enumerate() {
            let d = (grey[i] - p.grey[i]) / 0.035;
            let keep = 0.6 * (-d * d).exp();
            *m = *m * (1.0 - keep) + p.matte[i] * keep;
        }
    }
    Some(Made { w, h, grey, matte })
}

/// The segmentation's coverage (0..1) at `w`×`h`.
#[cfg(target_os = "macos")]
fn segment(rgba: &[u8], w: usize, h: usize, careful: bool) -> Option<Vec<f32>> {
    use crate::reframe::vision::Care;
    let care = if careful { Care::Accurate } else { Care::Balanced };
    let (m, mw, mh) = crate::reframe::vision::person_matte(rgba, w, h, care)?;
    let mut person = resample(&m, mw, mh, w, h);
    if careful {
        keep_what_they_hold(rgba, w, h, &mut person);
    }
    Some(person)
}

/// What the person holds or has in front of them (a microphone, a mug, a product held up) kept
/// with them: the foreground's separate things (Apple's subject lifting) that reach into the
/// person, added to their coverage. Person segmentation alone counts them as background, so a
/// microphone in front of the face would be cut away or blurred.
#[cfg(target_os = "macos")]
fn keep_what_they_hold(rgba: &[u8], w: usize, h: usize, person: &mut [f32]) {
    let things = crate::reframe::vision::foreground_instances(rgba, w, h);
    if things.is_empty() {
        return;
    }
    // near the person: within about a fortieth of the width of where they are
    let solid: Vec<f32> = person.iter().map(|v| if *v > 0.5 { 1.0 } else { 0.0 }).collect();
    let near = box_mean(&solid, w, h, (w / 40).max(2));
    let body: usize = solid.iter().filter(|v| **v > 0.0).count().max(1);
    for (m, mw, mh) in things {
        let bytes: Vec<u8> = m.iter().map(|v| (v * 255.0 + 0.5) as u8).collect();
        let thing = resample(&bytes, mw, mh, w, h);
        let (mut size, mut touching, mut over) = (0usize, 0usize, 0usize);
        for i in 0..w * h {
            if thing[i] > 0.5 {
                size += 1;
                if near[i] > 0.0 {
                    touching += 1;
                }
                if solid[i] > 0.0 {
                    over += 1;
                }
            }
        }
        // kept: it reaches into the person, and isn't a big thing behind them (most of it is
        // the person, or it's small next to them)
        let reaches = touching * 10 >= size.max(1);
        let modest = size <= body * 2 || over * 2 >= size;
        if size > 0 && reaches && modest {
            for (p, t) in person.iter_mut().zip(&thing) {
                *p = p.max(*t);
            }
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn segment(_rgba: &[u8], _w: usize, _h: usize, _careful: bool) -> Option<Vec<f32>> {
    None
}

/// A one-byte mask resampled to `w`×`h`, as bytes.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn resample_bytes(src: &[u8], sw: usize, sh: usize, w: usize, h: usize) -> Vec<u8> {
    resample(src, sw, sh, w, h).iter().map(|v| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8).collect()
}

/// `src` (one byte a pixel) scaled to `w`×`h`, bilinear, as 0..1.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn resample(src: &[u8], sw: usize, sh: usize, w: usize, h: usize) -> Vec<f32> {
    let mut out = vec![0f32; w * h];
    if sw == 0 || sh == 0 {
        return out;
    }
    for y in 0..h {
        let fy = ((y as f32 + 0.5) * sh as f32 / h as f32 - 0.5).clamp(0.0, (sh - 1) as f32);
        let (y0, ty) = (fy as usize, fy.fract());
        let y1 = (y0 + 1).min(sh - 1);
        for x in 0..w {
            let fx = ((x as f32 + 0.5) * sw as f32 / w as f32 - 0.5).clamp(0.0, (sw - 1) as f32);
            let (x0, tx) = (fx as usize, fx.fract());
            let x1 = (x0 + 1).min(sw - 1);
            let p = |xx: usize, yy: usize| src[yy * sw + xx] as f32;
            let top = p(x0, y0) + (p(x1, y0) - p(x0, y0)) * tx;
            let bottom = p(x0, y1) + (p(x1, y1) - p(x0, y1)) * tx;
            out[y * w + x] = (top + (bottom - top) * ty) / 255.0;
        }
    }
    out
}

/// The mean over a `(2r+1)²` window around each pixel (the window clipped at the edges).
fn box_mean(a: &[f32], w: usize, h: usize, r: usize) -> Vec<f32> {
    // a summed-area table, in f64 so long sums keep their precision
    let mut sat = vec![0f64; (w + 1) * (h + 1)];
    for y in 0..h {
        let mut row = 0f64;
        for x in 0..w {
            row += a[y * w + x] as f64;
            sat[(y + 1) * (w + 1) + x + 1] = sat[y * (w + 1) + x + 1] + row;
        }
    }
    let mut out = vec![0f32; w * h];
    for y in 0..h {
        let (y0, y1) = (y.saturating_sub(r), (y + r + 1).min(h));
        for x in 0..w {
            let (x0, x1) = (x.saturating_sub(r), (x + r + 1).min(w));
            let s = sat[y1 * (w + 1) + x1] - sat[y0 * (w + 1) + x1] - sat[y1 * (w + 1) + x0] + sat[y0 * (w + 1) + x0];
            out[y * w + x] = (s / ((y1 - y0) * (x1 - x0)) as f64) as f32;
        }
    }
    out
}

/// The guided filter: `p` filtered with `guide`'s edges (both `w`×`h`), window radius `r`,
/// regularised by `eps`. Clamped to 0..1.
fn guided(guide: &[f32], p: &[f32], w: usize, h: usize, r: usize, eps: f32) -> Vec<f32> {
    let mean_i = box_mean(guide, w, h, r);
    let mean_p = box_mean(p, w, h, r);
    let ii: Vec<f32> = guide.iter().map(|v| v * v).collect();
    let ip: Vec<f32> = guide.iter().zip(p).map(|(a, b)| a * b).collect();
    let corr_i = box_mean(&ii, w, h, r);
    let corr_ip = box_mean(&ip, w, h, r);
    let mut a = vec![0f32; w * h];
    let mut b = vec![0f32; w * h];
    for i in 0..w * h {
        let var = corr_i[i] - mean_i[i] * mean_i[i];
        let cov = corr_ip[i] - mean_i[i] * mean_p[i];
        a[i] = cov / (var + eps);
        b[i] = mean_p[i] - a[i] * mean_i[i];
    }
    let (ma, mb) = (box_mean(&a, w, h, r), box_mean(&b, w, h, r));
    (0..w * h).map(|i| (ma[i] * guide[i] + mb[i]).clamp(0.0, 1.0)).collect()
}

// ---------------------------------------------------------------------------------------------
// what the compositor gets

/// The person in one RGBA picture of `size`, found now (a clip not studied yet): the matte's
/// bytes and size. `careful` for an export, quicker for a player. `None` where nothing can
/// segment.
pub fn person(rgba: &[u8], size: (u32, u32), careful: bool, mode: Mode) -> Option<(Vec<u8>, (u32, u32))> {
    if size.0 == 0 || size.1 == 0 || rgba.len() < size.0 as usize * size.1 as usize * 4 {
        return None;
    }
    if let Mode::Live(q) = mode {
        return live_person(rgba, size, q);
    }
    let (w, h) = size_of(size);
    let small = scale_rgba(rgba, size, (w, h));
    let made = find(&small, w as usize, h as usize, careful, None)?;
    Some((made.bytes(), (w, h)))
}

/// The person as Live finds it in one picture (no frame before it to steady against).
fn live_person(rgba: &[u8], size: (u32, u32), quality: u32) -> Option<(Vec<u8>, (u32, u32))> {
    let (w, h) = Mode::Live(quality).read_size(size);
    let mut small = scale_rgba(rgba, size, (w, h));
    let mut live = LiveMatte::new(quality)?;
    live.next(&mut small, (w, h), w as usize * 4, Order::Rgba)?;
    Some((live.mask.clone(), live.size))
}

// ---------------------------------------------------------------------------------------------
// Live's person mask

/// A picture's channel order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Order {
    Rgba,
    Bgra,
}

/// Mask pixels per motion tile.
const TILE: usize = 16;

/// The person in a camera's run of pictures as Live finds it, for the background effect: one
/// implementation for Live (its camera's pictures as they come) and the Editor (a take's camera,
/// studied or found as it plays) — Apple's person segmentation at the effect's quality, through
/// a sequence (steady from frame to frame), on the picture at [`LIVE_SHORT`] on its short side;
/// then steadied by how much the picture moved in each tile: still areas take about a ninth of
/// the new mask a frame (the edge doesn't shimmer), steady motion about a third, a big change
/// all of it. The compositor snaps the edge to the picture ([`crate::cam_background`]).
pub struct LiveMatte {
    #[cfg(target_os = "macos")]
    sequence: crate::reframe::vision::PersonSequence,
    quality: u32,
    /// The steadied mask (255 the person) and its size (Vision's own).
    pub mask: Vec<u8>,
    pub size: (u32, u32),
    /// The last picture's mean luma per tile.
    luma: Vec<f32>,
    /// Counts the masks made.
    pub serial: u64,
}

impl LiveMatte {
    /// `None` where nothing can segment.
    pub fn new(quality: u32) -> Option<LiveMatte> {
        let quality = quality.min(2);
        Some(LiveMatte {
            #[cfg(target_os = "macos")]
            sequence: crate::reframe::vision::PersonSequence::new(quality)?,
            quality,
            mask: Vec::new(),
            size: (0, 0),
            luma: Vec::new(),
            serial: 0,
        })
    }

    /// The level asked for: a new sequence when it changes.
    pub fn set_quality(&mut self, quality: u32) {
        let quality = quality.min(2);
        if quality == self.quality {
            return;
        }
        #[cfg(target_os = "macos")]
        if let Some(s) = crate::reframe::vision::PersonSequence::new(quality) {
            self.sequence = s;
        }
        self.quality = quality;
    }

    /// The next picture (`size`, rows `stride` bytes apart, in `order`; read, not changed): the
    /// mask steadied with it. `None` (the mask as it was) when Vision can't say.
    #[cfg(target_os = "macos")]
    pub fn next(&mut self, picture: &mut [u8], size: (u32, u32), stride: usize, order: Order) -> Option<()> {
        let (w, h) = (size.0 as usize, size.1 as usize);
        let (m, mw, mh) = match order {
            Order::Bgra => self.sequence.next_bgra(picture, w, h, stride)?,
            Order::Rgba => {
                let mut bgra = vec![0u8; w * h * 4];
                for y in 0..h {
                    for x in 0..w {
                        let (s, d) = (y * stride + x * 4, (y * w + x) * 4);
                        bgra[d..d + 4].copy_from_slice(&[picture[s + 2], picture[s + 1], picture[s], 255]);
                    }
                }
                self.sequence.next_bgra(&mut bgra, w, h, w * 4)?
            }
        };
        let motion = tile_motion(picture, (w, h), stride, order, (mw, mh), &mut self.luma);
        if self.size == (mw as u32, mh as u32) && self.mask.len() == m.len() {
            steady(&mut self.mask, &m, (mw, mh), &motion);
        } else {
            self.mask = m;
            self.size = (mw as u32, mh as u32);
        }
        self.serial += 1;
        Some(())
    }

    #[cfg(not(target_os = "macos"))]
    pub fn next(&mut self, _picture: &mut [u8], _size: (u32, u32), _stride: usize, _order: Order) -> Option<()> {
        None
    }
}

/// How much the picture moved in each mask tile since the last picture: the change of each
/// tile's mean luma, in levels (a tile's mean cancels sensor noise; someone moving changes it),
/// the most-changed neighbour's counting, so motion at a tile's border is seen on both sides.
/// The first picture: all moved.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn tile_motion(
    picture: &[u8],
    (fw, fh): (usize, usize),
    stride: usize,
    order: Order,
    (mw, mh): (usize, usize),
    prev: &mut Vec<f32>,
) -> Vec<f32> {
    let (tw, th) = (mw.div_ceil(TILE), mh.div_ceil(TILE));
    let (r, b) = match order {
        Order::Rgba => (0, 2),
        Order::Bgra => (2, 0),
    };
    let mut luma = vec![0f32; tw * th];
    for ty in 0..th {
        for tx in 0..tw {
            let (x0, x1) = (tx * TILE * fw / mw, ((tx + 1) * TILE * fw / mw).min(fw));
            let (y0, y1) = (ty * TILE * fh / mh, ((ty + 1) * TILE * fh / mh).min(fh));
            let (mut sum, mut n) = (0u64, 0u64);
            for y in (y0..y1).step_by(2) {
                for x in (x0..x1).step_by(2) {
                    let p = &picture[y * stride + x * 4..];
                    sum += p[b] as u64 * 29 + p[1] as u64 * 150 + p[r] as u64 * 77;
                    n += 1;
                }
            }
            luma[ty * tw + tx] = if n > 0 { sum as f32 / (n * 256) as f32 } else { 0.0 };
        }
    }
    let mut motion = vec![255f32; tw * th];
    if prev.len() == luma.len() {
        for ty in 0..th {
            for tx in 0..tw {
                let mut m = 0f32;
                for y in ty.saturating_sub(1)..(ty + 2).min(th) {
                    for x in tx.saturating_sub(1)..(tx + 2).min(tw) {
                        let i = y * tw + x;
                        m = m.max((luma[i] - prev[i]).abs());
                    }
                }
                motion[ty * tw + tx] = m;
            }
        }
    }
    *prev = luma;
    motion
}

/// `mask` moved toward `next` by how much its tile moved (`motion`, levels of mean luma).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn steady(mask: &mut [u8], next: &[u8], (w, h): (usize, usize), motion: &[f32]) {
    let tw = w.div_ceil(TILE);
    let have = motion.len() == tw * h.div_ceil(TILE);
    for y in 0..h {
        for x in 0..w {
            let i = y * w + x;
            let m = if have { motion[(y / TILE) * tw + x / TILE] } else { 255.0 };
            let small = ((m - 1.5) / 4.5).clamp(0.0, 1.0);
            let large = ((m - 8.0) / 16.0).clamp(0.0, 1.0);
            // of 256: still ~1/9 of the new mask a picture, steady motion ~1/3, a big change all
            let weight = (28.0 + small * 52.0 + large * 176.0) as i32;
            let d = next[i] as i32 - mask[i] as i32;
            mask[i] = (mask[i] as i32 + ((d * weight) >> 8)).clamp(0, 255) as u8;
        }
    }
}

/// An RGBA picture scaled down to `to` (a box average over each target pixel's footprint).
fn scale_rgba(rgba: &[u8], from: (u32, u32), to: (u32, u32)) -> Vec<u8> {
    let (sw, sh, w, h) = (from.0 as usize, from.1 as usize, to.0 as usize, to.1 as usize);
    if (sw, sh) == (w, h) {
        return rgba[..w * h * 4].to_vec();
    }
    let mut out = vec![0u8; w * h * 4];
    for y in 0..h {
        let (y0, y1) = (y * sh / h, ((y + 1) * sh / h).max(y * sh / h + 1).min(sh));
        for x in 0..w {
            let (x0, x1) = (x * sw / w, ((x + 1) * sw / w).max(x * sw / w + 1).min(sw));
            let mut sum = [0u32; 4];
            for yy in y0..y1 {
                for xx in x0..x1 {
                    let s = (yy * sw + xx) * 4;
                    for c in 0..4 {
                        sum[c] += rgba[s + c] as u32;
                    }
                }
            }
            let n = ((y1 - y0) * (x1 - x0)).max(1) as u32;
            for c in 0..4 {
                out[(y * w + x) * 4 + c] = (sum[c] / n) as u8;
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------
// a clip studied once, kept in the cache

/// Where the mattes of `media`'s stretch `range` (source ms) are kept: named by the file's
/// content, so they're found again wherever the file goes.
pub fn file_for(media: &Media, (from, to): (u64, u64), mode: Mode) -> PathBuf {
    let suffix = match mode {
        Mode::Refined => "-2.matte".to_string(),
        Mode::Live(q) => format!("-live{q}.matte"),
    };
    crate::analysis::cache_file("mattes", media, (from, to), &suffix)
}

/// The frames of `media` from `from_ms` to `to_ms` studied, a step a frame at the file's own
/// rate, and their mattes written to [`file_for`]. `progress(fraction)` returns false to stop
/// (an error then, and nothing kept).
pub fn analyse(
    media: &Media,
    (from_ms, to_ms): (u64, u64),
    mode: Mode,
    mut progress: impl FnMut(f32) -> bool,
) -> Result<PathBuf, MediaError> {
    let fps = media::probe(&media.path).map(|p| p.fps).ok().filter(|f| *f > 1.0 && *f < 241.0).unwrap_or(30.0);
    let (w, h) = mode.read_size((media.width.max(2), media.height.max(2)));
    let period = 1000.0 / fps;
    // the frames' own times (a file's frames are at whole periods from 0)
    let start = ((from_ms as f64 / period).floor() * period).max(0.0);
    let span = (to_ms as f64 - start).max(1.0);
    let mut reader = media::backend().video(&media.path, start.round() as u64, fps, (w, h))?;
    let file = file_for(media, (from_ms, to_ms), mode);
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir).map_err(|e| MediaError::Failed(e.to_string()))?;
    }
    let part = file.with_extension("part");
    let io = |e: std::io::Error| MediaError::Failed(e.to_string());
    let mut out = std::io::BufWriter::new(std::fs::File::create(&part).map_err(io)?);
    let (uw, uh) = (w as usize, h as usize);
    // the matte's size: the read size refined; Vision's own live (known from its first mask)
    let mut msize: Option<(u32, u32)> = matches!(mode, Mode::Refined).then_some((w, h));
    let header = |out: &mut std::io::BufWriter<std::fs::File>, (mw, mh): (u32, u32)| -> Result<(), MediaError> {
        out.write_all(MAGIC).map_err(io)?;
        out.write_all(&mw.to_le_bytes()).map_err(io)?;
        out.write_all(&mh.to_le_bytes()).map_err(io)?;
        out.write_all(&fps.to_le_bytes()).map_err(io)?;
        out.write_all(&start.to_le_bytes()).map_err(io)
    };
    if let Some(m) = msize {
        header(&mut out, m)?;
    }
    let mut live = match mode {
        Mode::Live(q) => LiveMatte::new(q),
        Mode::Refined => None,
    };
    let mut buf = Vec::new();
    let mut prev: Option<Made> = None;
    let mut last: Option<Vec<u8>> = None;
    // frames before the first live mask (nothing to size them by yet): written empty once known
    let mut waiting = 0u64;
    let mut n = 0u64;
    let mut wrote = 0u64;
    let pack = |bytes: &[u8]| -> Result<Vec<u8>, MediaError> {
        let mut z = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::fast());
        z.write_all(bytes).map_err(io)?;
        z.finish().map_err(io)
    };
    let result = (|| {
        while reader.next(&mut buf) {
            let at = start + n as f64 * period;
            n += 1;
            if at > to_ms as f64 {
                break;
            }
            let readable = buf.len() >= uw * uh * 4;
            // (a frame that can't be read or segmented: the one before held)
            let bytes: Option<Vec<u8>> = match mode {
                Mode::Refined => {
                    let made = readable.then(|| find(&buf, uw, uh, true, prev.as_ref())).flatten();
                    let b = match (&made, &prev) {
                        (Some(m), _) => Some(m.bytes()),
                        (None, Some(p)) => Some(p.bytes()),
                        (None, None) => Some(vec![0u8; uw * uh]),
                    };
                    if made.is_some() {
                        prev = made;
                    }
                    b
                }
                Mode::Live(_) => {
                    let found = match live.as_mut() {
                        Some(l) if readable => l
                            .next(&mut buf, (w, h), uw * 4, Order::Rgba)
                            .map(|_| (l.mask.clone(), l.size.0 as usize, l.size.1 as usize)),
                        _ => None,
                    };
                    match found {
                        Some((m, mw, mh)) => {
                            let size = (mw as u32, mh as u32);
                            match msize {
                                None => {
                                    header(&mut out, size)?;
                                    msize = Some(size);
                                    for _ in 0..waiting {
                                        out.write_all(&{
                                            let p = pack(&vec![0u8; mw * mh])?;
                                            let mut v = (p.len() as u32).to_le_bytes().to_vec();
                                            v.extend(p);
                                            v
                                        })
                                        .map_err(io)?;
                                        wrote += 1;
                                    }
                                    waiting = 0;
                                    Some(m)
                                }
                                // (Vision's size held: one that isn't is resampled to it)
                                Some(ms) if ms == size => Some(m),
                                Some((tw, th)) => Some(resample_bytes(&m, mw, mh, tw as usize, th as usize)),
                            }
                        }
                        None => last.clone(),
                    }
                }
            };
            match (bytes, msize) {
                (Some(b), Some(_)) => {
                    let packed = pack(&b)?;
                    out.write_all(&(packed.len() as u32).to_le_bytes()).map_err(io)?;
                    out.write_all(&packed).map_err(io)?;
                    wrote += 1;
                    last = Some(b);
                }
                _ => waiting += 1,
            }
            if !progress(((at - start) / span).clamp(0.0, 1.0) as f32) {
                return Err(MediaError::Failed("stopped".into()));
            }
        }
        Ok(())
    })();
    if let Err(e) = result {
        drop(out);
        let _ = std::fs::remove_file(&part);
        return Err(e);
    }
    out.flush().map_err(io)?;
    drop(out);
    if wrote == 0 {
        let _ = std::fs::remove_file(&part);
        return Err(MediaError::Unreadable(media.path.clone()));
    }
    std::fs::rename(&part, &file).map_err(io)?;
    forget(&file);
    Ok(file)
}

/// A studied stretch's mattes, as kept: their size and times, and where each frame is in the
/// file.
pub struct Track {
    file: Mutex<std::fs::File>,
    pub size: (u32, u32),
    fps: f64,
    start: f64,
    at: Vec<(u64, u32)>,
}

impl Track {
    /// Reads a matte file's header and finds its frames.
    pub fn open(path: &Path) -> Option<Track> {
        let mut f = std::fs::File::open(path).ok()?;
        let mut head = [0u8; 8 + 4 + 4 + 8 + 8];
        f.read_exact(&mut head).ok()?;
        if &head[..8] != MAGIC {
            return None;
        }
        let u32_at = |i: usize| u32::from_le_bytes(head[i..i + 4].try_into().unwrap_or_default());
        let f64_at = |i: usize| f64::from_le_bytes(head[i..i + 8].try_into().unwrap_or_default());
        let (w, h, fps, start) = (u32_at(8), u32_at(12), f64_at(16), f64_at(24));
        if w == 0 || h == 0 || fps <= 0.0 {
            return None;
        }
        let len = f.metadata().ok()?.len();
        let mut at = Vec::new();
        let mut pos = head.len() as u64;
        while pos + 4 <= len {
            f.seek(SeekFrom::Start(pos)).ok()?;
            let mut n = [0u8; 4];
            f.read_exact(&mut n).ok()?;
            let n = u32::from_le_bytes(n);
            if pos + 4 + n as u64 > len {
                break;
            }
            at.push((pos + 4, n));
            pos += 4 + n as u64;
        }
        Some(Track { file: Mutex::new(f), size: (w, h), fps, start, at })
    }

    /// The frame shown at source time `ms`: its index.
    pub fn index_at(&self, ms: f64) -> Option<usize> {
        if self.at.is_empty() {
            return None;
        }
        let i = ((ms - self.start) / (1000.0 / self.fps)).floor().max(0.0) as usize;
        Some(i.min(self.at.len() - 1))
    }

    /// Frame `i`'s matte (bytes at [`Track::size`]).
    pub fn frame(&self, i: usize) -> Option<Vec<u8>> {
        let (pos, n) = *self.at.get(i)?;
        let mut packed = vec![0u8; n as usize];
        {
            let mut f = self.file.lock().ok()?;
            f.seek(SeekFrom::Start(pos)).ok()?;
            f.read_exact(&mut packed).ok()?;
        }
        let mut out = Vec::with_capacity((self.size.0 * self.size.1) as usize);
        flate2::read::DeflateDecoder::new(&packed[..]).read_to_end(&mut out).ok()?;
        (out.len() == (self.size.0 * self.size.1) as usize).then_some(out)
    }
}

type FrameKey = (PathBuf, usize);

struct Kept {
    tracks: HashMap<PathBuf, Option<Arc<Track>>>,
    /// The last frames read (a few: several clips of a file, a frame drawn twice).
    frames: Vec<(FrameKey, Arc<Vec<u8>>)>,
}

fn with_kept<R>(f: impl FnOnce(&mut Kept) -> R) -> R {
    static KEPT: Mutex<Option<Kept>> = Mutex::new(None);
    let mut g = KEPT.lock().unwrap_or_else(|e| e.into_inner());
    f(g.get_or_insert_with(|| Kept { tracks: HashMap::new(), frames: Vec::new() }))
}

/// A matte file written anew: read again when next needed.
pub fn forget(file: &Path) {
    with_kept(|k| {
        k.tracks.remove(file);
        k.frames.retain(|(key, _)| key.0 != file);
    });
}

/// The studied matte of `clip` (of `media`) at source time `source_ms`: its bytes, size and a
/// name for what it is. `None` when the clip's stretch isn't studied.
pub fn cached(clip: &Clip, media: &Media, source_ms: u64) -> Option<Found> {
    let bg = clip.background.as_ref()?;
    let range = bg.analysed?;
    if !(range.0 <= clip.in_ms + 1 && clip.out_ms <= range.1 + 1) {
        return None;
    }
    let file = file_for(media, range, Mode::of(&bg.look));
    let track = match with_kept(|k| k.tracks.get(&file).cloned()) {
        Some(t) => t,
        None => {
            let t = Track::open(&file).map(Arc::new);
            with_kept(|k| k.tracks.insert(file.clone(), t.clone()));
            t
        }
    }?;
    let i = track.index_at(source_ms as f64)?;
    let key = (file.clone(), i);
    let id = {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        key.hash(&mut h);
        h.finish()
    };
    if let Some(f) = with_kept(|k| k.frames.iter().find(|(k2, _)| *k2 == key).map(|(_, f)| f.clone())) {
        return Some((f, track.size, id));
    }
    let f = Arc::new(track.frame(i)?);
    with_kept(|k| {
        if k.frames.len() >= 8 {
            k.frames.remove(0);
        }
        k.frames.push((key, f.clone()));
    });
    Some((f, track.size, id))
}

/// Whether `clip`'s stretch has been studied and its mattes are in the cache.
pub fn studied(clip: &Clip, media: &Media) -> bool {
    clip.background.as_ref().is_some_and(|b| {
        b.analysed.is_some_and(|r| {
            r.0 <= clip.in_ms + 1 && clip.out_ms <= r.1 + 1 && file_for(media, r, Mode::of(&b.look)).is_file()
        })
    })
}
