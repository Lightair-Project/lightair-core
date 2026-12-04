//! Animated GIF with Lightair's own palettes and dithering.
//!
//! Palettes come from NeuQuant (the `color_quant` crate, MIT) trained on the picture's pixels:
//! one for the whole animation ([`GifWriter::global`], trained on pictures the caller picks) or
//! one for each frame ([`GifWriter::per_frame`], the best colours for every picture). Pixels
//! are matched to the palette plain, with an ordered (Bayer) dither or with error diffusion
//! (Floyd–Steinberg, alternating direction). With `optimize`, each frame after the first
//! stores only the rectangle that changed, unchanged pixels transparent over the frame before.
//! Delays are whole hundredths of a second; the rounding is carried from frame to frame so the
//! animation's length doesn't drift.

use std::borrow::Cow;
use std::fs::File;
use std::io::BufWriter;
use std::path::Path;

use color_quant::NeuQuant;

use crate::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dither {
    None,
    /// An 8×8 Bayer matrix: regular, stable between frames (no shimmer in still areas).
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
    /// How much of the dither is applied, 0.0 to 1.0.
    pub dither_strength: f32,
    /// How often NeuQuant samples the picture: 1 looks at every pixel (best), 30 at every 30th
    /// (fast).
    pub sample_factor: u8,
    /// Times the animation plays after the first; `None`: forever.
    pub repeat: Option<u16>,
    /// Store only what changed from one frame to the next (not with `transparency`).
    pub optimize: bool,
    /// Pixels with alpha under 128 are transparent in the file.
    pub transparency: bool,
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
        }
    }
}

/// A GIF being written frame by frame.
pub struct GifWriter {
    encoder: gif::Encoder<BufWriter<File>>,
    opts: GifOptions,
    /// The shared palette (RGB triples) when there is one; its transparent index follows.
    global: Option<Quantizer>,
    prev: Option<Vec<u8>>,
    /// Hundredths of a second owed from rounding delays.
    carry_ns: i64,
    wrote: u64,
}

/// A palette and how to find a pixel's entry in it.
struct Quantizer {
    nq: NeuQuant,
    /// The palette as RGB triples, a transparent slot at the end when `transparent` is set.
    palette: Vec<u8>,
    transparent: Option<u8>,
}

fn gif_error(e: gif::EncodingError) -> Error {
    match e {
        gif::EncodingError::Io(io) => Error::Io(io),
        other => Error::Mux(format!("GIF: {other}")),
    }
}

impl Quantizer {
    /// A palette trained on the RGBA `pixels` (only those that aren't transparent when
    /// `reserve` keeps an entry for transparency).
    fn train(opts: &GifOptions, pixels: &[u8], reserve: bool) -> Quantizer {
        let colors = (opts.colors.clamp(2, 256) as usize) - reserve as usize;
        let opaque: Vec<u8>;
        let source: &[u8] = if opts.transparency {
            opaque = pixels.as_chunks::<4>().0.iter().filter(|p| p[3] >= 128).flatten().copied().collect();
            &opaque
        } else {
            pixels
        };
        // NeuQuant needs something to learn from
        let fallback = [0u8, 0, 0, 255];
        let source = if source.len() < 4 { &fallback[..] } else { source };
        let nq = NeuQuant::new(opts.sample_factor.clamp(1, 30) as i32, colors.max(2), source);
        let mut palette = nq.color_map_rgb();
        let transparent = reserve.then(|| {
            palette.extend_from_slice(&[0, 0, 0]);
            (palette.len() / 3 - 1) as u8
        });
        Quantizer { nq, palette, transparent }
    }

    fn index(&self, r: f32, g: f32, b: f32) -> u8 {
        let c = |v: f32| v.round().clamp(0.0, 255.0) as u8;
        self.nq.index_of(&[c(r), c(g), c(b), 255]) as u8
    }

    /// The palette entry's colour.
    fn rgb(&self, i: u8) -> [f32; 3] {
        let at = i as usize * 3;
        [self.palette[at] as f32, self.palette[at + 1] as f32, self.palette[at + 2] as f32]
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

/// Matches `region` (RGBA, `w`×`h`) to `q`'s palette: one palette index per pixel. `skip`
/// marks pixels that become the transparent index outright.
fn map_pixels(q: &Quantizer, opts: &GifOptions, region: &[u8], w: usize, h: usize, skip: &[bool]) -> Vec<u8> {
    let strength = opts.dither_strength.clamp(0.0, 1.0);
    let step = 255.0 / (q.palette.len() as f32 / 3.0).cbrt();
    let t = q.transparent;
    let mut out = vec![0u8; w * h];
    let hole = |i: usize| skip[i] || (opts.transparency && region[i * 4 + 3] < 128);
    match opts.dither {
        Dither::None | Dither::Ordered => {
            for y in 0..h {
                for x in 0..w {
                    let i = y * w + x;
                    if hole(i) {
                        out[i] = t.unwrap_or(0);
                        continue;
                    }
                    let p = &region[i * 4..i * 4 + 4];
                    let off = if opts.dither == Dither::Ordered {
                        (BAYER[y & 7][x & 7] as f32 / 64.0 - 0.5) * step * strength
                    } else {
                        0.0
                    };
                    out[i] = q.index(p[0] as f32 + off, p[1] as f32 + off, p[2] as f32 + off);
                }
            }
        }
        Dither::Diffusion => {
            // two rows of error, three channels, with a pixel of margin at each end
            let mut cur = vec![[0f32; 3]; w + 2];
            let mut next = vec![[0f32; 3]; w + 2];
            for y in 0..h {
                let left_to_right = y % 2 == 0;
                for k in 0..w {
                    let x = if left_to_right { k } else { w - 1 - k };
                    let i = y * w + x;
                    if hole(i) {
                        out[i] = t.unwrap_or(0);
                        continue;
                    }
                    let p = &region[i * 4..i * 4 + 4];
                    let e = cur[x + 1];
                    let want = [p[0] as f32 + e[0], p[1] as f32 + e[1], p[2] as f32 + e[2]];
                    let idx = q.index(want[0], want[1], want[2]);
                    out[i] = idx;
                    let got = q.rgb(idx);
                    let err =
                        [(want[0] - got[0]) * strength, (want[1] - got[1]) * strength, (want[2] - got[2]) * strength];
                    let (ahead, behind) = if left_to_right { (x + 2, x) } else { (x, x + 2) };
                    for c in 0..3 {
                        cur[ahead][c] += err[c] * 7.0 / 16.0;
                        next[behind][c] += err[c] * 3.0 / 16.0;
                        next[x + 1][c] += err[c] * 5.0 / 16.0;
                        next[ahead][c] += err[c] / 16.0;
                    }
                }
                std::mem::swap(&mut cur, &mut next);
                next.iter_mut().for_each(|e| *e = [0.0; 3]);
            }
        }
    }
    out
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
        Ok(GifWriter { encoder, opts, global: None, prev: None, carry_ns: 0, wrote: 0 })
    }

    /// A GIF with a palette for each frame, made from that frame's own pixels.
    pub fn per_frame(path: impl AsRef<Path>, opts: GifOptions) -> Result<GifWriter, Error> {
        GifWriter::open(path.as_ref(), &opts, &[])
    }

    /// A GIF with one palette for all frames, trained on `training`: RGBA pictures of the
    /// animation's size (every few frames of it is enough).
    pub fn global(path: impl AsRef<Path>, opts: GifOptions, training: &[&[u8]]) -> Result<GifWriter, Error> {
        let reserve = opts.optimize || opts.transparency;
        let pixels: Vec<u8> = training.iter().flat_map(|f| f.iter().copied()).collect();
        let q = Quantizer::train(&opts, &pixels, reserve);
        let mut w = GifWriter::open(path.as_ref(), &opts, &q.palette)?;
        w.global = Some(q);
        Ok(w)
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

        // the rectangle that differs from the frame before, and which of its pixels don't
        let mut rect = (0usize, 0usize, w, h);
        let mut skip = vec![false; w * h];
        let reserve = self.opts.optimize || self.opts.transparency;
        if let (Some(prev), true) = (&self.prev, self.opts.optimize) {
            let (mut x0, mut y0, mut x1, mut y1) = (w, h, 0usize, 0usize);
            for y in 0..h {
                for x in 0..w {
                    let i = (y * w + x) * 4;
                    if prev[i..i + 4] == rgba[i..i + 4] {
                        skip[y * w + x] = true;
                    } else {
                        x0 = x0.min(x);
                        y0 = y0.min(y);
                        x1 = x1.max(x + 1);
                        y1 = y1.max(y + 1);
                    }
                }
            }
            rect = if x1 > x0 { (x0, y0, x1 - x0, y1 - y0) } else { (0, 0, 1, 1) };
        }
        let (rx, ry, rw, rh) = rect;
        let mut region = Vec::with_capacity(rw * rh * 4);
        let mut region_skip = Vec::with_capacity(rw * rh);
        for y in ry..ry + rh {
            let at = (y * w + rx) * 4;
            region.extend_from_slice(&rgba[at..at + rw * 4]);
            region_skip.extend_from_slice(&skip[y * w + rx..y * w + rx + rw]);
        }

        let local;
        let q = match &self.global {
            Some(q) => q,
            None => {
                local = Quantizer::train(&self.opts, &region, reserve);
                &local
            }
        };
        let indices = map_pixels(q, &self.opts, &region, rw, rh, &region_skip);
        let mut frame = gif::Frame {
            width: rw as u16,
            height: rh as u16,
            left: rx as u16,
            top: ry as u16,
            delay,
            transparent: q.transparent,
            buffer: Cow::Owned(indices),
            ..gif::Frame::default()
        };
        // a frame that stands alone clears to the background before the next
        frame.dispose =
            if self.opts.transparency { gif::DisposalMethod::Background } else { gif::DisposalMethod::Keep };
        if self.global.is_none() {
            frame.palette = Some(q.palette.clone());
        }
        self.encoder.write_frame(&frame).map_err(gif_error)?;
        self.wrote += 1;
        if self.opts.optimize {
            self.prev = Some(rgba.to_vec());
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
