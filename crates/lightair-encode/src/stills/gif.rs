//! Animated GIF with Lightair's own palettes and dithering.
//!
//! Palettes: a 5-bit-per-channel colour histogram of the pictures is cut into boxes by Wu's
//! variance-minimising quantiser (X. Wu, "Efficient Statistical Computations for Optimal Color
//! Quantization", Graphics Gems II, 1991), whose box means then settle by a few Lloyd (k-means)
//! iterations over the histogram's cells. A picture with no more colours than the palette has
//! keeps them exactly. One palette serves the whole animation ([`GifWriter::global`], trained
//! on pictures the caller picks) or each frame gets its own ([`GifWriter::per_frame`]).
//!
//! Pixels are matched to the palette plain, with a positional (Bayer) dither that blends the
//! two palette colours whose mix is closest to the pixel (stable between frames: no shimmer in
//! still areas), or with error diffusion (Floyd–Steinberg, alternating direction, errors
//! clamped). Pictures are processed in bands on several threads.
//!
//! With `optimize`, each frame after the first stores only the rectangle that changed, pixels
//! that didn't change (within `tolerance`) transparent over the frame before, which the
//! compression then folds away and which keeps still areas from flickering. Delays are whole
//! hundredths of a second; the rounding is carried from frame to frame so the animation's
//! length doesn't drift.

use std::borrow::Cow;
use std::fs::File;
use std::io::BufWriter;
use std::path::Path;

use crate::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dither {
    None,
    /// An 8×8 Bayer matrix mixing the two closest palette colours: regular, stable between
    /// frames (no shimmer in still areas).
    Ordered,
    /// Floyd–Steinberg: finer, but noisier between frames.
    Diffusion,
}

#[derive(Debug, Clone, PartialEq)]
pub struct GifOptions {
    pub width: u16,
    pub height: u16,
    /// Palette size, 2 to 256 (one entry goes to transparency when `optimize` or
    /// `transparency` is on).
    pub colors: u16,
    pub dither: Dither,
    /// How much dithering, 0.0 (none) to 1.0 (the tuned amount).
    pub dither_strength: f32,
    /// How much of the picture trains a palette: 1 looks at every pixel (best), 20 at about one
    /// in four (fast).
    pub sample_factor: u8,
    /// Times the animation plays after the first; `None`: forever.
    pub repeat: Option<u16>,
    /// Store only what changed from one frame to the next (not with `transparency`).
    pub optimize: bool,
    /// Pixels with alpha under 128 are transparent in the file.
    pub transparency: bool,
    /// With `optimize`: a pixel whose channels moved by no more than this (0 to 255) since it
    /// was last stored counts as unchanged. 0 keeps every difference.
    pub tolerance: u8,
}

impl GifOptions {
    pub fn new(width: u16, height: u16) -> GifOptions {
        GifOptions {
            width,
            height,
            colors: 256,
            dither: Dither::Ordered,
            dither_strength: 1.0,
            sample_factor: 10,
            repeat: None,
            optimize: true,
            transparency: false,
            tolerance: 0,
        }
    }
}

/// A GIF being written frame by frame.
pub struct GifWriter {
    encoder: gif::Encoder<BufWriter<File>>,
    opts: GifOptions,
    /// The shared palette when there is one.
    global: Option<Matcher>,
    /// Each pixel as it was last stored (RGBA), once a frame has been written.
    stored: Vec<u8>,
    have_stored: bool,
    skip: Vec<bool>,
    indices: Vec<u8>,
    /// Hundredths of a second owed from rounding delays.
    carry_ns: i64,
    wrote: u64,
}

fn gif_error(e: gif::EncodingError) -> Error {
    match e {
        gif::EncodingError::Io(io) => Error::Io(io),
        other => Error::Mux(format!("GIF: {other}")),
    }
}

// ---------------------------------------------------------------------------------------------
// The colour space: squared distances in RGB, the channels weighted by how much the eye minds.

const WEIGHT: [f32; 3] = [0.9, 1.76, 0.34];

fn scale() -> [f32; 3] {
    [WEIGHT[0].sqrt(), WEIGHT[1].sqrt(), WEIGHT[2].sqrt()]
}

// ---------------------------------------------------------------------------------------------
// Training a palette

const BINS: usize = 33;
const CELLS: usize = BINS * BINS * BINS;

#[derive(Clone, Copy, Default)]
struct HCell {
    n: u64,
    s: [u64; 3],
    q: [u64; 3],
}

/// What a palette is made from: the colour histogram of the pictures shown to it, and the colours
/// themselves while there are few enough to keep.
struct Trainer {
    /// Each 8-bit value's place in the training space: finer where the eye is, so dark gradients
    /// keep their steps. Four units to a level of it.
    lut: [u16; 256],
    cells: Vec<HCell>,
    /// Every distinct colour (as 0x00BBGGRR) with how often it came up, while there are few.
    fine: Vec<(u32, u32)>,
    fine_count: usize,
    overflowed: bool,
    seen: u64,
}

/// The exponent that lifts dark values for training.
const TRAIN_GAMMA: f32 = 0.7;

/// Distinct colours kept as they are (for exact palettes and finer k-means) before the
/// histogram's cells stand in for them.
const FINE_LIMIT: usize = 12288;
const FINE_SLOTS: usize = 65536;
const FINE_EMPTY: u32 = u32::MAX;

impl Trainer {
    fn new() -> Trainer {
        let g = TRAIN_GAMMA;
        let mut lut = [0u16; 256];
        for (v, l) in lut.iter_mut().enumerate() {
            *l = ((v as f32 / 255.0).powf(g) * 1020.0).round() as u16;
        }
        Trainer {
            lut,
            cells: vec![HCell::default(); CELLS],
            fine: vec![(FINE_EMPTY, 0); FINE_SLOTS],
            fine_count: 0,
            overflowed: false,
            seen: 0,
        }
    }

    /// Adds the pixels of `rgba` that `skip` doesn't mark (and, with `cut`, whose alpha is 128 or
    /// more), looking at one in `stride` for the histogram.
    fn add(&mut self, rgba: &[u8], skip: Option<&[bool]>, cut: bool, stride: usize) {
        let px = rgba.as_chunks::<4>().0;
        let mut i = 0;
        while i < px.len() {
            let p = px[i];
            let skipped = skip.is_some_and(|s| s[i]) || (cut && p[3] < 128);
            if !skipped {
                let (r, g, b) = (
                    self.lut[p[0] as usize] as usize,
                    self.lut[p[1] as usize] as usize,
                    self.lut[p[2] as usize] as usize,
                );
                let c = &mut self.cells[((r >> 5) + 1) * BINS * BINS + ((g >> 5) + 1) * BINS + (b >> 5) + 1];
                c.n += 1;
                c.s[0] += r as u64;
                c.s[1] += g as u64;
                c.s[2] += b as u64;
                c.q[0] += (r * r) as u64;
                c.q[1] += (g * g) as u64;
                c.q[2] += (b * b) as u64;
                self.seen += 1;
            }
            i += stride;
        }
        if !self.overflowed {
            // every pixel's colour, until there are more than are worth keeping
            for (i, p) in px.iter().enumerate() {
                if skip.is_some_and(|s| s[i]) || (cut && p[3] < 128) {
                    continue;
                }
                let key = u32::from_le_bytes([p[0], p[1], p[2], 0]);
                let mut slot = (key.wrapping_mul(0x9E37_79B1) >> 16) as usize & (FINE_SLOTS - 1);
                loop {
                    let v = &mut self.fine[slot];
                    if v.0 == key {
                        v.1 += 1;
                        break;
                    }
                    if v.0 == FINE_EMPTY {
                        *v = (key, 1);
                        self.fine_count += 1;
                        break;
                    }
                    slot = (slot + 1) & (FINE_SLOTS - 1);
                }
                if self.fine_count > FINE_LIMIT {
                    self.overflowed = true;
                    break;
                }
            }
        }
    }

    /// A palette of up to `colors` entries.
    fn palette(&self, colors: usize) -> Vec<[u8; 3]> {
        if self.seen == 0 {
            return vec![[0, 0, 0]];
        }
        let fine = || self.fine.iter().filter(|c| c.0 != FINE_EMPTY);
        if !self.overflowed && self.fine_count <= colors {
            return fine().map(|c| [c.0 as u8, (c.0 >> 8) as u8, (c.0 >> 16) as u8]).collect();
        }
        let sc = scale();
        let (cells, mut weights, mut means) = self.gather(&sc);
        let mut centres = wu_split(&cells, colors);
        if !self.overflowed {
            // few enough colours that each can be a point of its own
            (weights, means) = fine()
                .map(|c| {
                    let x = |shift: u32, k: usize| self.lut[(c.0 >> shift) as usize & 255] as f32 * sc[k];
                    (c.1 as f32, [x(0, 0), x(8, 1), x(16, 2)])
                })
                .unzip();
        }
        lloyd(&means, &weights, &mut centres, colors, 8);
        let g = TRAIN_GAMMA;
        centres
            .iter()
            .map(|c| {
                let v = |i: usize| ((c[i] / sc[i] / 1020.0).clamp(0.0, 1.0).powf(1.0 / g) * 255.0).round() as u8;
                [v(0), v(1), v(2)]
            })
            .collect()
    }

    /// The histogram's cells in the weighted space: the moment sums (for Wu's cuts), and each
    /// occupied cell's weight and mean (for the k-means passes).
    fn gather(&self, sc: &[f32; 3]) -> (Moments, Vec<f32>, Vec<[f32; 3]>) {
        let mut m = Moments::new();
        let mut weights = Vec::new();
        let mut means = Vec::new();
        let (s2, s) = (
            [sc[0] as f64 * sc[0] as f64, sc[1] as f64 * sc[1] as f64, sc[2] as f64 * sc[2] as f64],
            sc.map(f64::from),
        );
        for (i, c) in self.cells.iter().enumerate() {
            if c.n == 0 {
                continue;
            }
            m.w[i] = c.n as f64;
            for k in 0..3 {
                m.s[k][i] = c.s[k] as f64 * s[k];
            }
            m.q[i] = (0..3).map(|k| c.q[k] as f64 * s2[k]).sum();
            weights.push(c.n as f32);
            let n = c.n as f64;
            means.push([
                (c.s[0] as f64 * s[0] / n) as f32,
                (c.s[1] as f64 * s[1] / n) as f32,
                (c.s[2] as f64 * s[2] / n) as f32,
            ]);
        }
        m.accumulate();
        (m, weights, means)
    }
}

/// Zeroth, first and second colour moments over the histogram, summed over every corner box
/// (so any box's moments are eight lookups).
struct Moments {
    w: Vec<f64>,
    s: [Vec<f64>; 3],
    q: Vec<f64>,
}

/// A cut of a box: the axis, the bin after which it falls, the squared error it removes.
type Cut = (usize, usize, f64);

#[derive(Clone, Copy)]
struct Box3 {
    /// Exclusive lower and inclusive upper bin of each axis.
    lo: [usize; 3],
    hi: [usize; 3],
}

impl Moments {
    fn new() -> Moments {
        Moments { w: vec![0.0; CELLS], s: [vec![0.0; CELLS], vec![0.0; CELLS], vec![0.0; CELLS]], q: vec![0.0; CELLS] }
    }

    fn accumulate(&mut self) {
        fn prefix(v: &mut [f64]) {
            for r in 0..BINS {
                for g in 0..BINS {
                    for b in 1..BINS {
                        v[(r * BINS + g) * BINS + b] += v[(r * BINS + g) * BINS + b - 1];
                    }
                }
            }
            for r in 0..BINS {
                for g in 1..BINS {
                    for b in 0..BINS {
                        v[(r * BINS + g) * BINS + b] += v[(r * BINS + g - 1) * BINS + b];
                    }
                }
            }
            for r in 1..BINS {
                for k in 0..BINS * BINS {
                    v[r * BINS * BINS + k] += v[(r - 1) * BINS * BINS + k];
                }
            }
        }
        prefix(&mut self.w);
        for s in self.s.iter_mut() {
            prefix(s);
        }
        prefix(&mut self.q);
    }

    fn vol(v: &[f64], b: &Box3) -> f64 {
        let at = |r: usize, g: usize, bl: usize| v[(r * BINS + g) * BINS + bl];
        at(b.hi[0], b.hi[1], b.hi[2]) - at(b.hi[0], b.hi[1], b.lo[2]) - at(b.hi[0], b.lo[1], b.hi[2])
            + at(b.hi[0], b.lo[1], b.lo[2])
            - at(b.lo[0], b.hi[1], b.hi[2])
            + at(b.lo[0], b.hi[1], b.lo[2])
            + at(b.lo[0], b.lo[1], b.hi[2])
            - at(b.lo[0], b.lo[1], b.lo[2])
    }

    fn stats(&self, b: &Box3) -> (f64, [f64; 3]) {
        (Self::vol(&self.w, b), [Self::vol(&self.s[0], b), Self::vol(&self.s[1], b), Self::vol(&self.s[2], b)])
    }

    /// The cut of `b` (axis, bin, gain in squared error removed) that separates it best.
    fn best_cut(&self, b: &Box3) -> Option<Cut> {
        let (w, s) = self.stats(b);
        if w < 2.0 {
            return None;
        }
        let whole = (s[0] * s[0] + s[1] * s[1] + s[2] * s[2]) / w;
        let mut best: Option<Cut> = None;
        for axis in 0..3 {
            for pos in b.lo[axis] + 1..b.hi[axis] {
                let mut bottom = *b;
                bottom.hi[axis] = pos;
                let (bw, bs) = self.stats(&bottom);
                let (tw, ts) = (w - bw, [s[0] - bs[0], s[1] - bs[1], s[2] - bs[2]]);
                if bw <= 0.0 || tw <= 0.0 {
                    continue;
                }
                let score = (bs[0] * bs[0] + bs[1] * bs[1] + bs[2] * bs[2]) / bw
                    + (ts[0] * ts[0] + ts[1] * ts[1] + ts[2] * ts[2]) / tw;
                if best.is_none_or(|(_, _, g)| score - whole > g) {
                    best = Some((axis, pos, score - whole));
                }
            }
        }
        best.filter(|c| c.2 > 1e-9)
    }
}

/// Wu's quantiser: boxes of the histogram cut where the cut separates the colours best, the box
/// that gains most going first, until there are `colors` of them. Returns the boxes' means.
fn wu_split(m: &Moments, colors: usize) -> Vec<[f32; 3]> {
    let whole = Box3 { lo: [0; 3], hi: [BINS - 1; 3] };
    let mut boxes: Vec<(Box3, Option<Cut>)> = vec![(whole, m.best_cut(&whole))];
    while boxes.len() < colors {
        let Some((at, _)) = boxes
            .iter()
            .enumerate()
            .filter(|(_, b)| b.1.is_some())
            .max_by(|a, b| a.1.1.unwrap().2.total_cmp(&b.1.1.unwrap().2))
        else {
            break;
        };
        let (b, cut) = boxes[at];
        let (axis, pos, _) = cut.expect("chosen for having one");
        let mut bottom = b;
        bottom.hi[axis] = pos;
        let mut top = b;
        top.lo[axis] = pos;
        boxes[at] = (bottom, m.best_cut(&bottom));
        boxes.push((top, m.best_cut(&top)));
    }
    boxes
        .iter()
        .filter_map(|(b, _)| {
            let (w, s) = m.stats(b);
            (w > 0.0).then(|| [(s[0] / w) as f32, (s[1] / w) as f32, (s[2] / w) as f32])
        })
        .collect()
}

/// What one thread's share of the points found in a Lloyd round.
struct Round {
    /// Weighted sums of the coordinates and the weights, per centre.
    sums: Vec<[f64; 4]>,
    error: Vec<f64>,
    /// The point farthest from each centre: its distance and index.
    far: Vec<(f32, usize)>,
    moved: usize,
}

/// Gives each of `points` (starting at index `first` of all of them) to its nearest centre.
fn assign(
    points: &[[f32; 3]],
    weights: &[f32],
    owner: &mut [u8],
    first: usize,
    centres: &[[f32; 4]],
    k: usize,
) -> Round {
    let lanes = k.div_ceil(8) * 8;
    let (mut cx, mut cy, mut cz) = ([1e9f32; 256], [1e9f32; 256], [1e9f32; 256]);
    for (i, c) in centres.iter().take(k).enumerate() {
        (cx[i], cy[i], cz[i]) = (c[0], c[1], c[2]);
    }
    let mut r = Round { sums: vec![[0.0; 4]; k], error: vec![0.0; k], far: vec![(0.0, 0); k], moved: 0 };
    for (n, p) in points.iter().enumerate() {
        // eight candidates at a time, each lane keeping its best
        let mut best = [f32::MAX; 8];
        let mut at = [0u8; 8];
        for base in (0..lanes).step_by(8) {
            for lane in 0..8 {
                let j = base + lane;
                let (dx, dy, dz) = (cx[j] - p[0], cy[j] - p[1], cz[j] - p[2]);
                let d = dx * dx + dy * dy + dz * dz;
                if d < best[lane] {
                    best[lane] = d;
                    at[lane] = j as u8;
                }
            }
        }
        let mut lane = 0;
        for l in 1..8 {
            if best[l] < best[lane] || (best[l] == best[lane] && at[l] < at[lane]) {
                lane = l;
            }
        }
        let (d, o) = (best[lane], at[lane]);
        if owner[n] != o {
            owner[n] = o;
            r.moved += 1;
        }
        let w = weights[n] as f64;
        let s = &mut r.sums[o as usize];
        s[0] += w * p[0] as f64;
        s[1] += w * p[1] as f64;
        s[2] += w * p[2] as f64;
        s[3] += w;
        r.error[o as usize] += w * d as f64;
        if d > r.far[o as usize].0 {
            r.far[o as usize] = (d, first + n);
        }
    }
    r
}

/// Lloyd iterations: each point goes to its nearest centre, each centre to the weighted mean of
/// its points. While there are fewer than `target` centres (the histogram had too few cells to
/// cut that many boxes) each round also gives the clusters with the most error a new centre at
/// their farthest point.
fn lloyd(points: &[[f32; 3]], weights: &[f32], centres: &mut Vec<[f32; 3]>, target: usize, rounds: usize) {
    if points.is_empty() {
        return;
    }
    let mut owner = vec![u8::MAX; points.len()];
    let threads =
        if points.len() < 2048 { 1 } else { std::thread::available_parallelism().map_or(1, |n| n.get()).min(8) };
    let per = points.len().div_ceil(threads);
    let mut round = 0;
    while round < rounds + if centres.len() < target { 24 } else { 0 } {
        round += 1;
        let k = centres.len();
        let padded: Vec<[f32; 4]> = centres.iter().map(|c| [c[0], c[1], c[2], 0.0]).collect();
        let parts: Vec<Round> = std::thread::scope(|s| {
            let jobs: Vec<_> = points
                .chunks(per)
                .zip(weights.chunks(per))
                .zip(owner.chunks_mut(per))
                .enumerate()
                .map(|(i, ((p, w), o))| {
                    let padded = &padded;
                    s.spawn(move || assign(p, w, o, i * per, padded, k))
                })
                .collect();
            jobs.into_iter().map(|j| j.join().expect("the assignment doesn't panic")).collect()
        });
        let mut sums = vec![[0f64; 4]; k];
        let mut error = vec![0f64; k];
        let mut far = vec![(0f32, 0usize); k];
        let mut moved = 0;
        for part in &parts {
            moved += part.moved;
            for j in 0..k {
                for c in 0..4 {
                    sums[j][c] += part.sums[j][c];
                }
                error[j] += part.error[j];
                if part.far[j].0 > far[j].0 {
                    far[j] = part.far[j];
                }
            }
        }
        for (c, s) in centres.iter_mut().zip(&sums) {
            if s[3] > 0.0 {
                *c = [(s[0] / s[3]) as f32, (s[1] / s[3]) as f32, (s[2] / s[3]) as f32];
            }
        }
        if k < target {
            let mut order: Vec<usize> = (0..k).filter(|&j| far[j].0 > 0.0).collect();
            order.sort_by(|a, b| error[*b].total_cmp(&error[*a]));
            let add = (target - k).min(order.len()).min(k.max(1));
            if add == 0 {
                break;
            }
            for &j in order.iter().take(add) {
                centres.push(points[far[j].1]);
            }
        } else if moved * 500 < points.len() {
            break;
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Matching pixels to a palette

const KEY_BITS: u32 = 6;
const KEYS: usize = 1 << (3 * KEY_BITS);
const CELL_LEVELS: usize = 1 << KEY_BITS;

/// How a channel value finds its cell of the grid: cells narrow in the darks, where the palette
/// is dense and a level matters, wide in the lights.
struct Grid {
    cell: [u8; 256],
    centre: [f32; CELL_LEVELS],
    /// How far a value of the cell can lie from its centre.
    reach: [f32; CELL_LEVELS],
}

fn grid() -> &'static Grid {
    static GRID: std::sync::OnceLock<Grid> = std::sync::OnceLock::new();
    GRID.get_or_init(|| {
        let mut g = Grid { cell: [0; 256], centre: [0.0; CELL_LEVELS], reach: [0.0; CELL_LEVELS] };
        let (mut lo, mut hi) = ([255f32; CELL_LEVELS], [0f32; CELL_LEVELS]);
        let (mut sum, mut n) = ([0f32; CELL_LEVELS], [0f32; CELL_LEVELS]);
        for (v, cell) in g.cell.iter_mut().enumerate() {
            let k = (((v as f32 / 255.0).sqrt() * 255.0 / 4.0) as usize).min(CELL_LEVELS - 1);
            *cell = k as u8;
            sum[k] += v as f32;
            n[k] += 1.0;
            lo[k] = lo[k].min(v as f32);
            hi[k] = hi[k].max(v as f32);
        }
        for k in 0..CELL_LEVELS {
            if n[k] > 0.0 {
                g.centre[k] = sum[k] / n[k];
                // a pixel's value (before dithering moves it) is within half a level of an integer
                g.reach[k] = (g.centre[k] - lo[k]).max(hi[k] - g.centre[k]) + 0.5;
            }
        }
        g
    })
}

/// A palette and how to find a pixel's entries in it. A grid of cells (64 to a channel) holds
/// for each cell the few entries that can be the nearest to something in it (and the partners
/// that could pair with them for the ordered dither); the pixel then looks only at those, exactly.
struct Matcher {
    /// The palette as RGB triples, a transparent slot at the end when there is one.
    rgb: Vec<u8>,
    colors: usize,
    transparent: Option<u8>,
    px: Vec<f32>,
    py: Vec<f32>,
    pz: Vec<f32>,
    /// With the ordered dither: how heavily a mix of two colours is charged for the flicker
    /// between them; `None` when pixels take their nearest colour alone.
    mix: Option<f32>,
}

/// One thread's lists of candidates, made as the picture asks for them.
struct Lookup {
    /// Where each cell's list starts in `arena` plus one; zero for a cell not yet made.
    start: Vec<u32>,
    /// Each list: its length, then the entries.
    arena: Vec<u8>,
}

impl Lookup {
    fn new() -> Lookup {
        Lookup { start: vec![0; KEYS], arena: Vec::new() }
    }
}

/// What the ordered dither charges a mix of two colours, against the error it removes: the
/// amount that keeps the picture closest to the original by both PSNR and SSIM while still
/// breaking up bands.
const MIX_COST: f32 = 0.7;

/// The most candidates a cell keeps.
const LIST_MAX: usize = 20;

impl Matcher {
    fn new(palette: &[[u8; 3]], reserve: bool, opts: &GifOptions) -> Matcher {
        let colors = palette.len();
        let mut rgb: Vec<u8> = palette.iter().flatten().copied().collect();
        let transparent = reserve.then(|| {
            rgb.extend_from_slice(&[0, 0, 0]);
            colors as u8
        });
        // a power-of-two table, as the format wants
        let size = (colors + reserve as usize).max(2).next_power_of_two().min(256);
        rgb.resize(size * 3, 0);
        Matcher {
            px: palette.iter().map(|c| c[0] as f32).collect(),
            py: palette.iter().map(|c| c[1] as f32).collect(),
            pz: palette.iter().map(|c| c[2] as f32).collect(),
            rgb,
            colors,
            transparent,
            mix: (opts.dither == Dither::Ordered).then(|| MIX_COST / opts.dither_strength.clamp(0.05, 1.0)),
        }
    }

    fn dist(&self, j: usize, p: [f32; 3]) -> f32 {
        let (dx, dy, dz) = (self.px[j] - p[0], self.py[j] - p[1], self.pz[j] - p[2]);
        WEIGHT[0] * dx * dx + WEIGHT[1] * dy * dy + WEIGHT[2] * dz * dz
    }

    /// The candidates of the cell `key`.
    fn list<'a>(&self, l: &'a mut Lookup, key: usize) -> &'a [u8] {
        if l.start[key] == 0 {
            let g = grid();
            let at = |shift: u32| (key >> shift) & (CELL_LEVELS - 1);
            let (kr, kg, kb) = (at(2 * KEY_BITS), at(KEY_BITS), at(0));
            let p = [g.centre[kr], g.centre[kg], g.centre[kb]];
            let (dr, dg, db) = (g.reach[kr], g.reach[kg], g.reach[kb]);
            let reach = (WEIGHT[0] * dr * dr + WEIGHT[1] * dg * dg + WEIGHT[2] * db * db).sqrt();
            let mut d = [0f32; 256];
            let mut nearest = f32::MAX;
            for (j, dj) in d.iter_mut().enumerate().take(self.colors) {
                *dj = self.dist(j, p);
                nearest = nearest.min(*dj);
            }
            let nearest = nearest.sqrt();
            // everything that can be nearest to a point of the cell; partners reach further
            let bound = if self.mix.is_some() { 2.0 * nearest + 3.0 * reach } else { nearest + 2.0 * reach };
            let bound = bound * bound;
            let mut keep: Vec<(f32, u8)> =
                (0..self.colors).filter(|&j| d[j] <= bound).map(|j| (d[j], j as u8)).collect();
            keep.sort_by(|a, b| a.0.total_cmp(&b.0));
            keep.truncate(LIST_MAX);
            l.start[key] = l.arena.len() as u32 + 1;
            l.arena.push(keep.len() as u8);
            l.arena.extend(keep.iter().map(|k| k.1));
        }
        let at = l.start[key] as usize - 1;
        let n = l.arena[at] as usize;
        &l.arena[at + 1..at + 1 + n]
    }

    fn key(p: [f32; 3]) -> usize {
        let g = grid();
        let k = |v: f32| g.cell[(v.clamp(0.0, 255.0) + 0.5) as usize] as usize;
        k(p[0]) << (2 * KEY_BITS) | k(p[1]) << KEY_BITS | k(p[2])
    }

    /// The entry nearest to `p`.
    fn nearest(&self, l: &mut Lookup, p: [f32; 3]) -> u8 {
        let list = self.list(l, Self::key(p));
        let mut best = (f32::MAX, list[0]);
        for &j in list {
            let d = self.dist(j as usize, p);
            if d < best.0 {
                best = (d, j);
            }
        }
        best.1
    }

    /// The entry nearest to `p`, and the one whose mix with it comes closest to `p` when that
    /// beats the entry alone (the same entry when nothing does).
    fn pair(&self, l: &mut Lookup, p: [f32; 3]) -> (u8, u8, f32) {
        let list = self.list(l, Self::key(p));
        let mut first = (f32::MAX, list[0]);
        for &j in list {
            let d = self.dist(j as usize, p);
            if d < first.0 {
                first = (d, j);
            }
        }
        let mix = self.mix.unwrap_or(1.0);
        let c1 = self.colour(first.1);
        let dp = [p[0] - c1[0], p[1] - c1[1], p[2] - c1[2]];
        let mut best = (first.0, first.1, 0.0f32);
        for &j in list {
            if j == first.1 {
                continue;
            }
            let c = self.colour(j);
            let dl = [c[0] - c1[0], c[1] - c1[1], c[2] - c1[2]];
            let len = WEIGHT[0] * dl[0] * dl[0] + WEIGHT[1] * dl[1] * dl[1] + WEIGHT[2] * dl[2] * dl[2];
            if len <= 0.0 {
                continue;
            }
            let t = ((WEIGHT[0] * dp[0] * dl[0] + WEIGHT[1] * dp[1] * dl[1] + WEIGHT[2] * dp[2] * dl[2]) / len)
                .clamp(0.0, 1.0);
            let r = [dp[0] - t * dl[0], dp[1] - t * dl[1], dp[2] - t * dl[2]];
            // the squared error the mix leaves, plus what the alternating of its two colours adds
            let e =
                WEIGHT[0] * r[0] * r[0] + WEIGHT[1] * r[1] * r[1] + WEIGHT[2] * r[2] * r[2] + mix * t * (1.0 - t) * len;
            if e < best.0 {
                best = (e, j, t);
            }
        }
        (first.1, best.1, best.2)
    }

    fn colour(&self, i: u8) -> [f32; 3] {
        [self.px[i as usize], self.py[i as usize], self.pz[i as usize]]
    }
}

const BAYER: [[u8; 8]; 8] = [
    [0, 32, 8, 40, 2, 34, 10, 42],
    [48, 16, 56, 24, 50, 18, 58, 26],
    [12, 44, 4, 36, 14, 46, 6, 38],
    [60, 28, 52, 20, 62, 30, 54, 22],
    [3, 35, 11, 43, 1, 33, 9, 41],
    [51, 19, 59, 27, 49, 17, 57, 25],
    [15, 47, 7, 39, 13, 45, 5, 37],
    [63, 31, 55, 23, 61, 29, 53, 21],
];

/// Where and what to match: the frame, the rectangle of it that's stored and which of its pixels
/// aren't.
struct Job<'a> {
    rgba: &'a [u8],
    /// The frame's width.
    stride: usize,
    rect: (usize, usize, usize, usize),
    skip: &'a [bool],
    cut: bool,
}

/// How far an error may grow before it's held there: dithering a colour the palette can't come
/// near would otherwise smear across the picture.
const ERROR_LIMIT: f32 = 48.0;

/// The share of each pixel's error that diffusion passes on at full strength: less than all of it
/// keeps the dither from adding noise a viewer or SSIM would count against the picture.
const DIFFUSION_SHARE: f32 = 0.55;

fn map_band(m: &Matcher, opts: &GifOptions, job: &Job, rows: std::ops::Range<usize>, out: &mut [u8]) {
    let (rx, ry, rw, _) = job.rect;
    let strength = opts.dither_strength.clamp(0.0, 1.0) * DIFFUSION_SHARE;
    let hole_index = m.transparent.unwrap_or(0);
    let hole = |i: usize| job.skip[i] || (job.cut && job.rgba[i * 4 + 3] < 128);
    let mut lookup = Lookup::new();
    let mut cur = vec![[0f32; 3]; rw + 2];
    let mut next = vec![[0f32; 3]; rw + 2];
    for (n, y) in rows.clone().enumerate() {
        let row = &mut out[n * rw..(n + 1) * rw];
        match opts.dither {
            Dither::None | Dither::Ordered => {
                for (k, o) in row.iter_mut().enumerate() {
                    let x = rx + k;
                    let i = y * job.stride + x;
                    if hole(i) {
                        *o = hole_index;
                        continue;
                    }
                    let p = &job.rgba[i * 4..i * 4 + 3];
                    let p = [p[0] as f32, p[1] as f32, p[2] as f32];
                    *o = if opts.dither == Dither::None {
                        m.nearest(&mut lookup, p)
                    } else {
                        let (c1, c2, t) = m.pair(&mut lookup, p);
                        let th = (BAYER[y & 7][x & 7] as f32 + 0.5) / 64.0;
                        if c1 != c2 && t > th { c2 } else { c1 }
                    };
                }
            }
            Dither::Diffusion => {
                let left_to_right = (y - ry) % 2 == 0;
                for k in 0..rw {
                    let xo = if left_to_right { k } else { rw - 1 - k };
                    let i = y * job.stride + rx + xo;
                    if hole(i) {
                        row[xo] = hole_index;
                        continue;
                    }
                    let p = &job.rgba[i * 4..i * 4 + 3];
                    let e = cur[xo + 1];
                    let want = [
                        (p[0] as f32 + e[0]).clamp(0.0, 255.0),
                        (p[1] as f32 + e[1]).clamp(0.0, 255.0),
                        (p[2] as f32 + e[2]).clamp(0.0, 255.0),
                    ];
                    let idx = m.nearest(&mut lookup, want);
                    row[xo] = idx;
                    let got = m.colour(idx);
                    let mut err = [0f32; 3];
                    for c in 0..3 {
                        err[c] = ((want[c] - got[c]) * strength).clamp(-ERROR_LIMIT, ERROR_LIMIT);
                    }
                    let (ahead, behind) = if left_to_right { (xo + 2, xo) } else { (xo, xo + 2) };
                    for c in 0..3 {
                        cur[ahead][c] += err[c] * (7.0 / 16.0);
                        next[behind][c] += err[c] * (3.0 / 16.0);
                        next[xo + 1][c] += err[c] * (5.0 / 16.0);
                        next[ahead][c] += err[c] * (1.0 / 16.0);
                    }
                }
                std::mem::swap(&mut cur, &mut next);
                next.iter_mut().for_each(|e| *e = [0.0; 3]);
            }
        }
    }
}

/// Matches the stored rectangle to the palette, in bands on several threads. Error diffusion
/// starts each band afresh; the seams don't show.
fn map_pixels(m: &Matcher, opts: &GifOptions, job: &Job, out: &mut [u8]) {
    let (_, ry, rw, rh) = job.rect;
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get()).min(8);
    let bands = if rw * rh < 100_000 { 1 } else { threads.min(rh / 32).max(1) };
    if bands == 1 {
        map_band(m, opts, job, ry..ry + rh, out);
        return;
    }
    let per = rh.div_ceil(bands);
    std::thread::scope(|s| {
        for (b, chunk) in out.chunks_mut(per * rw).enumerate() {
            let y0 = ry + b * per;
            let y1 = (y0 + per).min(ry + rh);
            s.spawn(move || map_band(m, opts, job, y0..y1, chunk));
        }
    });
}

fn stride_of(opts: &GifOptions) -> usize {
    (opts.sample_factor.clamp(1, 30) as usize / 5).max(1)
}

impl GifWriter {
    fn open(path: &Path, opts: &GifOptions, palette: &[u8]) -> Result<GifWriter, Error> {
        if opts.width == 0 || opts.height == 0 {
            return Err(Error::Mux("a GIF needs a size".into()));
        }
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)?;
        }
        let file = BufWriter::new(File::create(path)?);
        let mut encoder = gif::Encoder::new(file, opts.width, opts.height, palette).map_err(gif_error)?;
        encoder
            .set_repeat(match opts.repeat {
                None => gif::Repeat::Infinite,
                Some(n) => gif::Repeat::Finite(n),
            })
            .map_err(gif_error)?;
        let mut opts = opts.clone();
        if opts.transparency {
            opts.optimize = false;
        }
        Ok(GifWriter {
            encoder,
            opts,
            global: None,
            stored: Vec::new(),
            have_stored: false,
            skip: Vec::new(),
            indices: Vec::new(),
            carry_ns: 0,
            wrote: 0,
        })
    }

    /// A GIF with a palette for each frame, made from that frame's own pixels.
    pub fn per_frame(path: impl AsRef<Path>, opts: GifOptions) -> Result<GifWriter, Error> {
        GifWriter::open(path.as_ref(), &opts, &[])
    }

    /// A GIF with one palette for all frames, trained on `training`: RGBA pictures of the
    /// animation's size (every few frames of it is enough).
    pub fn global(path: impl AsRef<Path>, opts: GifOptions, training: &[&[u8]]) -> Result<GifWriter, Error> {
        let reserve = opts.optimize || opts.transparency;
        let colors = (opts.colors.clamp(2, 256) as usize) - reserve as usize;
        let stride = stride_of(&opts);
        let mut trainer = Trainer::new();
        for f in training {
            trainer.add(f, None, opts.transparency, stride);
        }
        let m = Matcher::new(&trainer.palette(colors), reserve, &opts);
        let mut w = GifWriter::open(path.as_ref(), &opts, &m.rgb)?;
        w.global = Some(m);
        Ok(w)
    }

    fn stride(&self) -> usize {
        stride_of(&self.opts)
    }

    /// The next frame: RGBA pixels (`width` × `height`, straight alpha), shown for `delay_ns`.
    pub fn add_frame(&mut self, rgba: &[u8], delay_ns: i64) -> Result<(), Error> {
        let (w, h) = (self.opts.width as usize, self.opts.height as usize);
        if rgba.len() != w * h * 4 {
            return Err(Error::Mux("a GIF frame needs width × height RGBA pixels".into()));
        }
        let total = delay_ns.max(0) + self.carry_ns;
        let cs = ((total + 5_000_000) / 10_000_000).clamp(0, u16::MAX as i64);
        self.carry_ns = total - cs * 10_000_000;
        let delay = cs as u16;

        // the rectangle that differs from what's stored, and which of its pixels don't
        let mut rect = (0usize, 0usize, w, h);
        self.skip.clear();
        self.skip.resize(w * h, false);
        let diff_from_stored = self.opts.optimize && self.have_stored;
        if diff_from_stored {
            let tol = self.opts.tolerance;
            let (mut x0, mut y0, mut x1, mut y1) = (w, h, 0usize, 0usize);
            for y in 0..h {
                let (cur, old) = (&rgba[y * w * 4..(y + 1) * w * 4], &self.stored[y * w * 4..(y + 1) * w * 4]);
                let row = &mut self.skip[y * w..(y + 1) * w];
                let (mut first, mut last) = (usize::MAX, 0usize);
                for (x, ((c, o), s)) in
                    cur.as_chunks::<4>().0.iter().zip(old.as_chunks::<4>().0).zip(row.iter_mut()).enumerate()
                {
                    let same = if tol == 0 { c == o } else { c.iter().zip(o).all(|(a, b)| a.abs_diff(*b) <= tol) };
                    if same {
                        *s = true;
                    } else {
                        first = first.min(x);
                        last = x + 1;
                    }
                }
                if first != usize::MAX {
                    x0 = x0.min(first);
                    x1 = x1.max(last);
                    y0 = y0.min(y);
                    y1 = y + 1;
                }
            }
            rect = if x1 > x0 { (x0, y0, x1 - x0, y1 - y0) } else { (0, 0, 1, 1) };
        }
        let (rx, ry, rw, rh) = rect;

        let reserve = self.opts.transparency || diff_from_stored;
        let local;
        let m = match &self.global {
            Some(m) => m,
            None => {
                let colors = (self.opts.colors.clamp(2, 256) as usize) - reserve as usize;
                let mut trainer = Trainer::new();
                trainer.add(rgba, diff_from_stored.then_some(&self.skip[..]), self.opts.transparency, self.stride());
                local = Matcher::new(&trainer.palette(colors), reserve, &self.opts);
                &local
            }
        };
        self.indices.clear();
        self.indices.resize(rw * rh, 0);
        let job = Job { rgba, stride: w, rect, skip: &self.skip, cut: self.opts.transparency };
        map_pixels(m, &self.opts, &job, &mut self.indices);
        let mut frame = gif::Frame {
            width: rw as u16,
            height: rh as u16,
            left: rx as u16,
            top: ry as u16,
            delay,
            transparent: m.transparent,
            buffer: Cow::Borrowed(&self.indices),
            ..gif::Frame::default()
        };
        // a frame that stands alone clears to the background before the next
        frame.dispose =
            if self.opts.transparency { gif::DisposalMethod::Background } else { gif::DisposalMethod::Keep };
        if self.global.is_none() {
            frame.palette = Some(m.rgb.clone());
        }
        self.encoder.write_frame(&frame).map_err(gif_error)?;
        self.stored_after(rgba, diff_from_stored)
    }

    fn stored_after(&mut self, rgba: &[u8], diffed: bool) -> Result<(), Error> {
        self.wrote += 1;
        if self.opts.optimize {
            if diffed {
                for ((s, c), keep) in
                    self.stored.as_chunks_mut::<4>().0.iter_mut().zip(rgba.as_chunks::<4>().0).zip(&self.skip)
                {
                    if !keep {
                        s.copy_from_slice(c);
                    }
                }
            } else {
                self.stored.clear();
                self.stored.extend_from_slice(rgba);
                self.have_stored = true;
            }
        }
        Ok(())
    }

    /// Frames written so far.
    pub fn frames(&self) -> u64 {
        self.wrote
    }

    /// Writes the trailer; the file is complete.
    pub fn finish(self) -> Result<(), Error> {
        let mut file = self.encoder.into_inner().map_err(Error::Io)?;
        std::io::Write::flush(&mut file)?;
        Ok(())
    }
}
