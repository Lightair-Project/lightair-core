//! ProRes decoding in software, written from SMPTE RDD 36 (the ProRes bitstream syntax and
//! decoding process). ProRes is intra-only: a packet is one frame and a frame is one picture
//! (progressive) or two field pictures (interlaced), so nothing is held back or reordered.
//!
//! The decoding is done per slice and the slices of a frame are independent, so they are spread
//! over the machine's threads. A slice goes through the entropy decoder (the adaptive Golomb-Rice
//! and exponential-Golomb codebooks), inverse scanning and inverse quantisation (both folded into
//! the coefficient store), and an 8x8 inverse DCT in `f32` (separable, written so the compiler
//! vectorises it; its error is far inside the accuracy RDD 36's Annex A asks of an IDCT).
//!
//! Pictures come out as planar 16-bit little-endian samples: 4:2:2 as 10-bit
//! [`PixelFormat::Yuv`], 4:4:4 as [`PixelFormat::Yuva444`] at 16 bits (colour at 16 bits as
//! RDD 36 section 7.5.1 gives it, alpha promoted from its coded 8 or 16 bits as section 7.5.2
//! says, fully opaque when the stream carries none).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::pool::PlanePool;
use crate::decode::{CpuImage, Image, PixelFormat, Pixels, Plane, VideoDecoder, VideoFrame, VideoOptions};
use crate::packet::{Codec, Colour, Packet, Track};
use crate::{Error, Result};

#[cfg(not(target_endian = "little"))]
compile_error!("the ProRes decoder writes its samples as little-endian words straight into memory");

/// The decoder for a ProRes track.
pub fn decoder(track: &Track, _options: VideoOptions) -> Result<Box<dyn VideoDecoder>> {
    if !matches!(track.codec, Codec::ProRes(_)) {
        return Err(Error::NoDecoder(track.codec.name()));
    }
    let fallback = track.video.as_ref().map(|v| v.colour).unwrap_or(Colour::UNSPECIFIED);
    Ok(Box::new(ProRes { out: VecDeque::new(), fallback, pool: PlanePool::default() }))
}

struct ProRes {
    out: VecDeque<VideoFrame>,
    /// The track's colour, for frames whose header leaves it unspecified.
    fallback: Colour,
    /// The planes' buffers, used again once their pictures are let go.
    pool: PlanePool,
}

impl VideoDecoder for ProRes {
    fn name(&self) -> &str {
        "Lightair ProRes"
    }

    fn send(&mut self, packet: &Packet) -> Result<()> {
        let (image, colour) = decode_frame(&packet.data, &self.pool)?;
        let colour = if colour == Colour::UNSPECIFIED { self.fallback } else { colour };
        let (width, height) = (image.width, image.height);
        self.out.push_back(VideoFrame {
            pts: packet.pts,
            duration: packet.duration,
            image: Image { pixels: Pixels::Cpu(image), colour, width, height },
        });
        Ok(())
    }

    fn receive(&mut self) -> Result<Option<VideoFrame>> {
        Ok(self.out.pop_front())
    }

    fn flush(&mut self) -> Result<()> {
        Ok(())
    }

    fn reset(&mut self) -> Result<()> {
        self.out.clear();
        Ok(())
    }
}

fn bad(what: &str) -> Error {
    Error::Invalid(format!("ProRes: {what}"))
}

// ---------------------------------------------------------------------------------------------
// Scan orders (RDD 36 figures 4 and 5), as the scanned index of each position [v][u].

const SCAN_PROGRESSIVE: [[u8; 8]; 8] = [
    [0, 1, 4, 5, 16, 17, 21, 22],
    [2, 3, 6, 7, 18, 20, 23, 28],
    [8, 9, 12, 13, 19, 24, 27, 29],
    [10, 11, 14, 15, 25, 26, 30, 31],
    [32, 33, 37, 38, 45, 46, 53, 54],
    [34, 36, 39, 44, 47, 52, 55, 60],
    [35, 40, 43, 48, 51, 56, 59, 61],
    [41, 42, 49, 50, 57, 58, 62, 63],
];

const SCAN_INTERLACED: [[u8; 8]; 8] = [
    [0, 2, 8, 10, 32, 34, 35, 41],
    [1, 3, 9, 11, 33, 36, 40, 42],
    [4, 6, 12, 14, 37, 39, 43, 49],
    [5, 7, 13, 15, 38, 44, 48, 50],
    [16, 18, 19, 25, 45, 47, 51, 57],
    [17, 20, 24, 26, 46, 52, 56, 58],
    [21, 23, 27, 30, 53, 55, 59, 62],
    [22, 28, 29, 31, 54, 60, 61, 63],
];

/// The position (`v * 8 + u`) of each scanned index.
const fn invert(scan: &[[u8; 8]; 8]) -> [u8; 64] {
    let mut inv = [0u8; 64];
    let mut v = 0;
    while v < 8 {
        let mut u = 0;
        while u < 8 {
            inv[scan[v][u] as usize] = (v * 8 + u) as u8;
            u += 1;
        }
        v += 1;
    }
    inv
}

static INV_PROGRESSIVE: [u8; 64] = invert(&SCAN_PROGRESSIVE);
static INV_INTERLACED: [u8; 64] = invert(&SCAN_INTERLACED);

// ---------------------------------------------------------------------------------------------
// Bit reader and the Golomb combination codes (RDD 36 section 7.1.1).

struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
    total: usize,
}

impl<'a> Bits<'a> {
    fn new(data: &'a [u8]) -> Bits<'a> {
        Bits { data, pos: 0, total: data.len() * 8 }
    }

    /// The bits from the position on, left-aligned; at least 57 are real, the rest of the
    /// stream past its end reads as zeros.
    #[inline(always)]
    fn peek(&self) -> u64 {
        let byte = self.pos >> 3;
        let word = match self.data.get(byte..byte + 8) {
            Some(w) => u64::from_be_bytes(w.try_into().unwrap()),
            None => {
                let mut w = [0u8; 8];
                if byte < self.data.len() {
                    let rest = &self.data[byte..];
                    w[..rest.len()].copy_from_slice(rest);
                }
                u64::from_be_bytes(w)
            }
        };
        word << (self.pos & 7)
    }

    /// `n` bits, 1 to 32.
    #[inline(always)]
    fn read(&mut self, n: u32) -> u32 {
        let v = (self.peek() >> (64 - n)) as u32;
        self.pos += n as usize;
        v
    }

    fn past_end(&self) -> bool {
        self.pos > self.total + 64
    }

    /// RDD 36's `endOfData`: fewer than 32 bits remain and they are all zero.
    #[inline(always)]
    fn end_of_data(&self) -> bool {
        if self.pos + 32 <= self.total {
            return false;
        }
        if self.pos >= self.total {
            return true;
        }
        let remaining = (self.total - self.pos) as u32;
        (self.peek() >> (64 - remaining)) == 0
    }
}

/// A Golomb-Rice / exponential-Golomb combination code: (last Rice level, Rice order,
/// exponential order). The plain exponential-Golomb code of order k is (0, k, k + 1).
#[derive(Clone, Copy)]
struct Code {
    last_rice_q: u32,
    k_rice: u32,
    k_exp: u32,
}

const fn eg(k: u32) -> Code {
    Code { last_rice_q: 0, k_rice: k, k_exp: k + 1 }
}

const fn rec(last_rice_q: u32, k_rice: u32, k_exp: u32) -> Code {
    Code { last_rice_q, k_rice, k_exp }
}

const FIRST_DC: Code = eg(5);
/// By the previous DC difference's magnitude, 0 to 3 and above (table 9).
const DC_CODES: [Code; 4] = [eg(0), eg(1), rec(1, 2, 3), eg(3)];
/// By the previous run, 0 to 15 and above (table 10).
const RUN_CODES: [Code; 16] = [
    rec(2, 0, 1),
    rec(2, 0, 1),
    rec(1, 0, 1),
    rec(1, 0, 1),
    eg(0),
    rec(1, 1, 2),
    rec(1, 1, 2),
    rec(1, 1, 2),
    rec(1, 1, 2),
    eg(1),
    eg(1),
    eg(1),
    eg(1),
    eg(1),
    eg(1),
    eg(2),
];
/// By the previous level symbol, 0 to 8 and above (table 11).
const LEVEL_CODES: [Code; 9] = [rec(2, 0, 2), rec(1, 0, 1), rec(2, 0, 1), eg(0), eg(1), eg(1), eg(1), eg(1), eg(2)];

/// One symbol of a combination code.
#[inline(always)]
fn symbol(bits: &mut Bits, c: Code) -> Result<u32> {
    let w = bits.peek();
    let q = w.leading_zeros();
    if q > 28 {
        return Err(bad("a code longer than any valid one"));
    }
    if q <= c.last_rice_q {
        let rem = if c.k_rice > 0 { ((w << (q + 1)) >> (64 - c.k_rice)) as u32 } else { 0 };
        bits.pos += (q + 1 + c.k_rice) as usize;
        Ok((q << c.k_rice) | rem)
    } else {
        let q2 = q - (c.last_rice_q + 1);
        let nb = q2 + c.k_exp;
        bits.pos += (q + 1) as usize;
        let suffix = bits.read(nb) as u64;
        let value = ((1u64 << nb) | suffix) - (1u64 << c.k_exp);
        Ok((value + (((c.last_rice_q + 1) as u64) << c.k_rice)) as u32)
    }
}

/// The inverse of RDD 36's signed-to-symbol mapping.
#[inline(always)]
fn unsigned_to_signed(s: u32) -> i32 {
    if s & 1 == 0 { (s >> 1) as i32 } else { -(((s + 1) >> 1) as i32) }
}

/// Entropy-decodes one component's scanned coefficients (section 5.3.2), putting each
/// dequantised coefficient straight into its block's natural position: `out` is `num_blocks`
/// blocks of 64 `f32`, zeroed on entry; `dq[position]` is the weight, quantiser scale and output
/// scaling folded together. `has_ac[block]` is set for blocks with a nonzero AC coefficient.
#[inline(always)]
fn scanned_coefficients(
    data: &[u8],
    num_blocks: usize,
    inv_scan: &[u8; 64],
    dq: &[f32; 64],
    out: &mut [f32],
    has_ac: &mut [bool],
) -> Result<()> {
    let mut bits = Bits::new(data);
    let log2_blocks = num_blocks.trailing_zeros();
    let mask = num_blocks - 1;
    let total = num_blocks * 64;

    let first = unsigned_to_signed(symbol(&mut bits, FIRST_DC)?);
    let mut dc = first;
    out[0] = dc as f32 * dq[0];
    let mut prev_diff: i32 = 3;
    for b in 1..num_blocks {
        let code = DC_CODES[prev_diff.unsigned_abs().min(3) as usize];
        let n = unsigned_to_signed(symbol(&mut bits, code)?);
        let diff = if prev_diff >= 0 { n } else { -n };
        dc = dc.wrapping_add(diff);
        out[b * 64] = dc as f32 * dq[0];
        prev_diff = diff;
    }

    let mut n = num_blocks;
    let mut prev_run = 4usize;
    let mut prev_level = 1usize;
    while !bits.end_of_data() {
        let run = symbol(&mut bits, RUN_CODES[prev_run.min(15)])? as usize;
        n += run;
        let level_symbol = symbol(&mut bits, LEVEL_CODES[prev_level.min(8)])?;
        let sign = bits.read(1);
        if n >= total {
            return Err(bad("coefficients past the end of the slice's blocks"));
        }
        let level = level_symbol as i32 + 1;
        let level = if sign != 0 { -level } else { level };
        let block = n & mask;
        let pos = inv_scan[n >> log2_blocks] as usize;
        out[block * 64 + pos] = level as f32 * dq[pos];
        has_ac[block] = true;
        n += 1;
        prev_run = run;
        prev_level = level_symbol as usize;
        if bits.past_end() {
            return Err(bad("a slice component ran past its data"));
        }
    }
    Ok(())
}

/// Entropy-decodes a slice's alpha (section 5.3.3) into `num` raster-order values.
fn scanned_alpha(data: &[u8], num: usize, alpha_type: u8, out: &mut Vec<u16>) -> Result<()> {
    out.clear();
    out.resize(num, 0);
    let (mask, small_bits, escape_bits) = if alpha_type == 1 { (0xFFi32, 3, 8) } else { (0xFFFFi32, 6, 16) };
    let mut bits = Bits::new(data);
    let mut previous = -1i32;
    let mut n = 0usize;
    while n < num {
        let alpha = if bits.read(1) == 0 {
            let magnitude = bits.read(small_bits) as i32 + 1;
            let negative = bits.read(1) != 0;
            previous + if negative { -magnitude } else { magnitude }
        } else {
            previous + bits.read(escape_bits) as i32
        } & mask;
        previous = alpha;
        let run = if bits.read(1) == 1 {
            1
        } else {
            let v = bits.read(4) as usize;
            if v != 0 { v + 1 } else { bits.read(11) as usize + 1 }
        };
        let run = run.min(num - n);
        out[n..n + run].fill(alpha as u16);
        n += run;
        if bits.past_end() {
            return Err(bad("alpha ran past its data"));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// The inverse DCT.

const C1: f32 = 0.980_785_3;
const C2: f32 = 0.923_879_5;
const C3: f32 = 0.831_469_6;
const C4: f32 = std::f32::consts::FRAC_1_SQRT_2;
const C5: f32 = 0.555_570_24;
const C6: f32 = 0.382_683_43;
const C7: f32 = 0.195_090_32;

type Rows = [[f32; 8]; 8];

/// Eight one-dimensional 8-point inverse DCTs at once, one per lane: `x[k][lane]` in,
/// `out[n][lane]` out, with no scaling beyond the cosines (the caller folds the 1/4 of the 2-D
/// transform into the dequantisation).
#[inline(always)]
fn idct_lanes(x: &Rows) -> Rows {
    let mut o = [[0f32; 8]; 8];
    for l in 0..8 {
        let (x0, x1, x2, x3, x4, x5, x6, x7) = (x[0][l], x[1][l], x[2][l], x[3][l], x[4][l], x[5][l], x[6][l], x[7][l]);
        let a = (x0 + x4) * C4;
        let b = (x0 - x4) * C4;
        let p = x2 * C2 + x6 * C6;
        let q = x2 * C6 - x6 * C2;
        let e0 = a + p;
        let e1 = b + q;
        let e2 = b - q;
        let e3 = a - p;
        let o0 = x1 * C1 + x3 * C3 + x5 * C5 + x7 * C7;
        let o1 = x1 * C3 - x3 * C7 - x5 * C1 - x7 * C5;
        let o2 = x1 * C5 - x3 * C1 + x5 * C7 + x7 * C3;
        let o3 = x1 * C7 - x3 * C5 + x5 * C3 - x7 * C1;
        o[0][l] = e0 + o0;
        o[7][l] = e0 - o0;
        o[1][l] = e1 + o1;
        o[6][l] = e1 - o1;
        o[2][l] = e2 + o2;
        o[5][l] = e2 - o2;
        o[3][l] = e3 + o3;
        o[4][l] = e3 - o3;
    }
    o
}

#[inline(always)]
fn transpose(m: &Rows) -> Rows {
    let mut t = [[0f32; 8]; 8];
    for i in 0..8 {
        for j in 0..8 {
            t[j][i] = m[i][j];
        }
    }
    t
}

/// The 2-D inverse DCT of a block in natural order (`[v][u]`), giving `[y][x]`.
#[inline(always)]
fn idct_block(block: &[f32]) -> Rows {
    let mut rows = [[0f32; 8]; 8];
    for (r, chunk) in rows.iter_mut().zip(block.as_chunks::<8>().0) {
        *r = *chunk;
    }
    let g = idct_lanes(&rows);
    let h = idct_lanes(&transpose(&g));
    transpose(&h)
}

// ---------------------------------------------------------------------------------------------
// Frame, picture and slice structure.

#[derive(Clone, Copy)]
struct SendPtr(*mut u8);
// Slices write disjoint samples of the planes (each owns its macroblocks' pixels).
unsafe impl Send for SendPtr {}
unsafe impl Sync for SendPtr {}

struct FrameHeader {
    width: usize,
    height: usize,
    chroma_444: bool,
    interlace_mode: u8,
    alpha_type: u8,
    colour: Colour,
    luma_matrix: [u8; 64],
    chroma_matrix: [u8; 64],
    /// Where the first picture starts.
    pictures_at: usize,
}

fn parse_frame_header(d: &[u8]) -> Result<FrameHeader> {
    if d.len() < 28 {
        return Err(bad("a frame shorter than its header"));
    }
    if &d[4..8] != b"icpf" {
        return Err(bad("not a ProRes frame (no 'icpf')"));
    }
    let h = &d[8..];
    let header_size = u16::from_be_bytes([h[0], h[1]]) as usize;
    if header_size < 20 || 8 + header_size > d.len() {
        return Err(bad("a frame header of an impossible size"));
    }
    let version = h[3];
    if version > 1 {
        return Err(bad("a bitstream version newer than 1"));
    }
    let width = u16::from_be_bytes([h[8], h[9]]) as usize;
    let height = u16::from_be_bytes([h[10], h[11]]) as usize;
    let chroma_format = h[12] >> 6;
    let interlace_mode = (h[12] >> 2) & 3;
    let (primaries, transfer, matrix) = (h[14], h[15], h[16]);
    let alpha_type = h[17] & 15;
    let load_luma = h[19] & 2 != 0;
    let load_chroma = h[19] & 1 != 0;
    if width == 0 || height == 0 {
        return Err(bad("an empty picture"));
    }
    if chroma_format != 2 && chroma_format != 3 {
        return Err(bad("a reserved chroma format"));
    }
    if interlace_mode == 3 {
        return Err(bad("a reserved interlace mode"));
    }
    let mut at = 20;
    let mut luma_matrix = [4u8; 64];
    if load_luma {
        if header_size < at + 64 {
            return Err(bad("a frame header too short for its luma matrix"));
        }
        luma_matrix.copy_from_slice(&h[at..at + 64]);
        at += 64;
    }
    let mut chroma_matrix = luma_matrix;
    if load_chroma {
        if header_size < at + 64 {
            return Err(bad("a frame header too short for its chroma matrix"));
        }
        chroma_matrix.copy_from_slice(&h[at..at + 64]);
    }
    if luma_matrix.iter().chain(chroma_matrix.iter()).any(|&w| w == 0) {
        return Err(bad("a zero quantisation weight"));
    }
    let h273 = |v: u8| if v == 0 { 2 } else { v };
    let colour = if primaries == 0 && transfer == 0 && matrix == 0 {
        Colour::UNSPECIFIED
    } else {
        Colour { primaries: h273(primaries), transfer: h273(transfer), matrix: h273(matrix), full_range: false }
    };
    Ok(FrameHeader {
        width,
        height,
        chroma_444: chroma_format == 3,
        interlace_mode,
        alpha_type,
        colour,
        luma_matrix,
        chroma_matrix,
        pictures_at: 8 + header_size,
    })
}

/// One picture of a frame: a progressive frame, or a field.
struct Picture {
    /// Rows of the picture in luma samples.
    vertical_size: usize,
    height_in_mb: usize,
    /// 0 for a progressive frame and a top field, 1 for a bottom field.
    parity: usize,
}

/// A slice to decode.
struct Task {
    picture: usize,
    mb_row: usize,
    mb_x: usize,
    size_in_mb: usize,
    /// The slice's bytes in the frame.
    start: usize,
    end: usize,
}

/// What the workers share while decoding one frame.
struct Shared<'a> {
    frame: &'a [u8],
    header: &'a FrameHeader,
    pictures: &'a [Picture],
    luma_inv_scan: &'static [u8; 64],
    planes: [SendPtr; 4],
    /// Bytes per row of the luma and alpha planes, and of the chroma planes.
    luma_stride: usize,
    chroma_stride: usize,
    /// Bits per sample the colour is delivered at.
    depth: u32,
    /// Alpha is delivered (4:4:4 with an alpha channel).
    alpha: bool,
    interlaced: bool,
}

/// Scratch memory one worker reuses for every slice.
struct Scratch {
    coefficients: Vec<f32>,
    has_ac: Vec<bool>,
    alpha: Vec<u16>,
}

/// The most blocks a slice has in one component: 8 macroblocks of 4:4:4.
const MAX_BLOCKS: usize = 32;

fn quantiser_scale(index: u8) -> Result<u32> {
    match index {
        1..=128 => Ok(index as u32),
        129..=224 => Ok(128 + 4 * (index as u32 - 128)),
        _ => Err(bad("a quantisation index out of range")),
    }
}

fn dequantiser(matrix: &[u8; 64], qscale: u32, depth: u32) -> [f32; 64] {
    // F = QF * W * qScale / 8; the IDCT's 1/4 and the scaling to `depth` bits (2^depth / 512)
    // are folded in too.
    let k = qscale as f32 * (1u32 << depth) as f32 / (512.0 * 32.0);
    let mut dq = [0f32; 64];
    for (d, &w) in dq.iter_mut().zip(matrix) {
        *d = w as f32 * k;
    }
    dq
}

/// Writes one reconstructed block's samples.
///
/// SAFETY: `dst` addresses 8 rows of 8 `u16` inside the plane, `pitch` bytes apart.
#[inline(always)]
unsafe fn store_block(rows: &Rows, dst: *mut u8, pitch: usize, offset: f32, max: f32) {
    for (y, row) in rows.iter().enumerate() {
        let mut s = [0u16; 8];
        for x in 0..8 {
            // SAFETY: clamped into 0..=max + 1 first (`max` of a NaN gives 0), so the value is
            // finite and in range: the plain truncating conversion, which vectorises
            s[x] = unsafe { (row[x] + offset + 0.5).max(0.0).min(max + 0.999).to_int_unchecked::<i32>() } as u16;
        }
        unsafe { (dst.add(y * pitch) as *mut [u16; 8]).write_unaligned(s) };
    }
}

/// Writes a block that has only a DC coefficient.
#[inline(always)]
unsafe fn store_flat(dc: f32, dst: *mut u8, pitch: usize, offset: f32, max: f32) {
    // Both 1-D passes scale the DC by 1/sqrt(2).
    let s = [((dc * 0.5 + offset + 0.5).max(0.0).min(max + 0.999)) as u16; 8];
    for y in 0..8 {
        unsafe { (dst.add(y * pitch) as *mut [u16; 8]).write_unaligned(s) };
    }
}

fn decode_slice(sh: &Shared, task: &Task, scratch: &mut Scratch) -> Result<()> {
    #[cfg(target_arch = "x86_64")]
    if wide() {
        // SAFETY: the processor has every feature the function is compiled for (`wide`).
        return unsafe { decode_slice_wide(sh, task, scratch) };
    }
    decode_slice_in(sh, task, scratch)
}

/// The processor has AVX2, FMA, BMI2 and LZCNT (asked once).
#[cfg(target_arch = "x86_64")]
fn wide() -> bool {
    use std::sync::OnceLock;
    static WIDE: OnceLock<bool> = OnceLock::new();
    *WIDE.get_or_init(|| {
        is_x86_feature_detected!("avx2")
            && is_x86_feature_detected!("fma")
            && is_x86_feature_detected!("bmi2")
            && is_x86_feature_detected!("lzcnt")
    })
}

/// [`decode_slice_in`] compiled for 256-bit vectors and the bit-manipulation instructions: the
/// IDCT eight lanes at a time, and the codes' leading-zero counts in one instruction.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma,bmi2,lzcnt")]
unsafe fn decode_slice_wide(sh: &Shared, task: &Task, scratch: &mut Scratch) -> Result<()> {
    decode_slice_in(sh, task, scratch)
}

#[inline(always)]
fn decode_slice_in(sh: &Shared, task: &Task, scratch: &mut Scratch) -> Result<()> {
    let hdr = sh.header;
    let pic = &sh.pictures[task.picture];
    let data = &sh.frame[task.start..task.end];
    let has_alpha_field = hdr.alpha_type != 0;
    if data.len() < 6 {
        return Err(bad("a slice shorter than its header"));
    }
    let header_size = (data[0] >> 3) as usize;
    if header_size < if has_alpha_field { 8 } else { 6 } || header_size > data.len() {
        return Err(bad("a slice header of an impossible size"));
    }
    let qscale = quantiser_scale(data[1])?;
    let y_size = u16::from_be_bytes([data[2], data[3]]) as usize;
    let cb_size = u16::from_be_bytes([data[4], data[5]]) as usize;
    let (cr_size, alpha_size) = if has_alpha_field {
        let cr = u16::from_be_bytes([data[6], data[7]]) as usize;
        let used = header_size + y_size + cb_size + cr;
        if used > data.len() {
            return Err(bad("slice component sizes beyond the slice"));
        }
        (cr, data.len() - used)
    } else {
        if header_size + y_size + cb_size > data.len() {
            return Err(bad("slice component sizes beyond the slice"));
        }
        (data.len() - header_size - y_size - cb_size, 0)
    };
    let y_data = &data[header_size..header_size + y_size];
    let cb_data = &data[header_size + y_size..header_size + y_size + cb_size];
    let cr_data = &data[header_size + y_size + cb_size..header_size + y_size + cb_size + cr_size];
    let alpha_data = &data[data.len() - alpha_size..];

    let s = task.size_in_mb;
    let n_y = 4 * s;
    let n_c = if hdr.chroma_444 { 4 * s } else { 2 * s };
    debug_assert!(n_y <= MAX_BLOCKS && n_c <= MAX_BLOCKS);

    let luma_dq = dequantiser(&hdr.luma_matrix, qscale, sh.depth);
    let chroma_dq = dequantiser(&hdr.chroma_matrix, qscale, sh.depth);
    let inv = sh.luma_inv_scan;

    let blocks = &mut scratch.coefficients;
    let has_ac = &mut scratch.has_ac;
    let mut decode_component = |bytes: &[u8], n: usize, dq: &[f32; 64], base: usize| -> Result<()> {
        let region = &mut blocks[base * 64..(base + n) * 64];
        region.fill(0.0);
        let flags = &mut has_ac[base..base + n];
        flags.fill(false);
        scanned_coefficients(bytes, n, inv, dq, region, flags)
    };
    decode_component(y_data, n_y, &luma_dq, 0)?;
    decode_component(cb_data, n_c, &chroma_dq, MAX_BLOCKS)?;
    decode_component(cr_data, n_c, &chroma_dq, 2 * MAX_BLOCKS)?;

    // Placement.
    let pitch_mult = if sh.interlaced { 2 } else { 1 };
    let parity_rows = pic.parity;
    let offset = (1u32 << (sh.depth - 1)) as f32;
    let max = ((1u32 << sh.depth) - 1) as f32;
    let luma_pitch = sh.luma_stride * pitch_mult;
    let chroma_pitch = sh.chroma_stride * pitch_mult;
    let chroma_w = if hdr.chroma_444 { 16 } else { 8 };

    let put = |comp: usize, base: usize, n_per_mb: usize| {
        for m in 0..s {
            for b in 0..n_per_mb {
                let block_index = base + m * n_per_mb + b;
                let (bx, by) = match comp {
                    0 => ((b & 1) * 8, (b >> 1) * 8),
                    _ if hdr.chroma_444 => ((b >> 1) * 8, (b & 1) * 8),
                    _ => (0, b * 8),
                };
                let (x0, pitch, stride) = if comp == 0 {
                    ((task.mb_x + m) * 16 + bx, luma_pitch, sh.luma_stride)
                } else {
                    ((task.mb_x + m) * chroma_w + bx, chroma_pitch, sh.chroma_stride)
                };
                let row0 = task.mb_row * 16 + by;
                let byte = (row0 * pitch_mult + parity_rows) * stride + x0 * 2;
                // SAFETY: the planes cover every macroblock of every picture, and slices
                // write only their own macroblocks.
                unsafe {
                    let dst = sh.planes[comp].0.add(byte);
                    let coef = &scratch.coefficients[block_index * 64..block_index * 64 + 64];
                    if scratch.has_ac[block_index] {
                        store_block(&idct_block(coef), dst, pitch, offset, max);
                    } else {
                        store_flat(coef[0], dst, pitch, offset, max);
                    }
                }
            }
        }
    };
    put(0, 0, 4);
    let c_per_mb = if hdr.chroma_444 { 4 } else { 2 };
    put(1, MAX_BLOCKS, c_per_mb);
    put(2, 2 * MAX_BLOCKS, c_per_mb);

    if has_alpha_field && sh.alpha {
        let rows =
            if task.mb_row + 1 < pic.height_in_mb { 16 } else { pic.vertical_size - 16 * (pic.height_in_mb - 1) };
        let width = 16 * s;
        scanned_alpha(alpha_data, width * rows, hdr.alpha_type, &mut scratch.alpha)?;
        for r in 0..rows {
            let row = task.mb_row * 16 + r;
            let byte = (row * pitch_mult + parity_rows) * sh.luma_stride + task.mb_x * 32;
            for (i, &v) in scratch.alpha[r * width..(r + 1) * width].iter().enumerate() {
                let v = if hdr.alpha_type == 1 { v * 257 } else { v };
                // SAFETY: as above, inside the alpha plane.
                unsafe { (sh.planes[3].0.add(byte + i * 2) as *mut u16).write_unaligned(v) };
            }
        }
    }
    Ok(())
}

/// The sizes of a macroblock row's slices, left to right (section 6.2).
fn slice_sizes(width_in_mb: usize, log2_desired: u32) -> Vec<usize> {
    let mut sizes = Vec::new();
    let mut size = 1usize << log2_desired;
    let mut remaining = width_in_mb;
    while remaining > 0 {
        while remaining >= size {
            sizes.push(size);
            remaining -= size;
        }
        size /= 2;
    }
    sizes
}

/// Decodes one frame: its picture, and the colour its header gives.
fn decode_frame(frame: &[u8], pool: &PlanePool) -> Result<(CpuImage, Colour)> {
    let hdr = parse_frame_header(frame)?;
    let interlaced = hdr.interlace_mode != 0;
    let width_in_mb = hdr.width.div_ceil(16);

    // The pictures and their slices.
    let mut pictures: Vec<Picture> = Vec::new();
    let mut tasks: Vec<Task> = Vec::new();
    let mut at = hdr.pictures_at;
    let picture_count = if interlaced { 2 } else { 1 };
    for temporal in 0..picture_count {
        let p = frame.get(at..).ok_or_else(|| bad("a frame with no picture"))?;
        if p.len() < 8 {
            return Err(bad("a truncated picture header"));
        }
        let picture_header_size = (p[0] >> 3) as usize;
        let picture_size = u32::from_be_bytes([p[1], p[2], p[3], p[4]]) as usize;
        let log2_desired = ((p[7] >> 4) & 3) as u32;
        if picture_header_size < 8 || picture_size < picture_header_size || picture_size > p.len() {
            return Err(bad("a picture of an impossible size"));
        }
        let vertical_size = if !interlaced {
            hdr.height
        } else {
            let top_first = hdr.interlace_mode == 1;
            let is_top = (temporal == 0) == top_first;
            if is_top { hdr.height.div_ceil(2) } else { hdr.height / 2 }
        };
        let parity = if interlaced {
            let top_first = hdr.interlace_mode == 1;
            let is_top = (temporal == 0) == top_first;
            if is_top { 0 } else { 1 }
        } else {
            0
        };
        let height_in_mb = vertical_size.div_ceil(16);
        let sizes = slice_sizes(width_in_mb, log2_desired);
        let table_at = picture_header_size;
        let table_len = height_in_mb * sizes.len() * 2;
        if table_at + table_len > picture_size {
            return Err(bad("a slice table beyond its picture"));
        }
        let mut slice_start = at + table_at + table_len;
        let picture_end = at + picture_size;
        let mut entry = at + table_at;
        for mb_row in 0..height_in_mb {
            let mut mb_x = 0;
            for &size_in_mb in &sizes {
                let coded = u16::from_be_bytes([frame[entry], frame[entry + 1]]) as usize;
                entry += 2;
                let end = slice_start + coded;
                if end > picture_end {
                    return Err(bad("a slice beyond its picture"));
                }
                tasks.push(Task { picture: pictures.len(), mb_row, mb_x, size_in_mb, start: slice_start, end });
                slice_start = end;
                mb_x += size_in_mb;
            }
        }
        pictures.push(Picture { vertical_size, height_in_mb, parity });
        at += picture_size;
    }

    // Output planes, padded to whole macroblocks.
    let max_mb_rows = pictures.iter().map(|p| p.height_in_mb).max().unwrap_or(0);
    let rows = if interlaced { 2 * 16 * max_mb_rows } else { 16 * max_mb_rows };
    // 4:4:4 always comes out as Y, Cb, Cr and A planes at 16 bits (alpha opaque when the stream has
    // none), so there is one 4:4:4 format to handle.
    let alpha_out = hdr.chroma_444;
    let depth: u32 = if hdr.chroma_444 { 16 } else { 10 };
    let luma_stride = width_in_mb * 16 * 2;
    let chroma_stride = if hdr.chroma_444 { luma_stride } else { luma_stride / 2 };
    let mut y = pool.filled(luma_stride * rows, 0);
    let mut cb = pool.filled(chroma_stride * rows, 0);
    let mut cr = pool.filled(chroma_stride * rows, 0);
    let mut a = if !alpha_out {
        Vec::new()
    } else {
        pool.filled(luma_stride * rows, if hdr.alpha_type == 0 { 0xFF } else { 0 })
    };
    let planes = [
        SendPtr(y.as_mut_ptr()),
        SendPtr(cb.as_mut_ptr()),
        SendPtr(cr.as_mut_ptr()),
        SendPtr(if alpha_out { a.as_mut_ptr() } else { std::ptr::null_mut() }),
    ];
    let shared = Shared {
        frame,
        header: &hdr,
        pictures: &pictures,
        luma_inv_scan: if interlaced { &INV_INTERLACED } else { &INV_PROGRESSIVE },
        planes,
        luma_stride,
        chroma_stride,
        depth,
        alpha: alpha_out,
        interlaced,
    };

    let next = AtomicUsize::new(0);
    let failed = AtomicUsize::new(0);
    let work = || {
        let mut scratch = Scratch {
            coefficients: vec![0.0; 3 * MAX_BLOCKS * 64],
            has_ac: vec![false; 3 * MAX_BLOCKS],
            alpha: Vec::new(),
        };
        loop {
            let i = next.fetch_add(1, Ordering::Relaxed);
            let Some(task) = tasks.get(i) else { break };
            if let Err(e) = decode_slice(&shared, task, &mut scratch) {
                tracing::debug!("ProRes slice {i}: {e}");
                failed.fetch_add(1, Ordering::Relaxed);
            }
        }
    };
    let threads =
        std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).min(tasks.len().div_ceil(8)).max(1);
    if threads == 1 {
        work();
    } else {
        std::thread::scope(|scope| {
            for _ in 1..threads {
                scope.spawn(work);
            }
            work();
        });
    }
    if failed.load(Ordering::Relaxed) == tasks.len() && !tasks.is_empty() {
        return Err(bad("no slice of the frame could be decoded"));
    }
    if failed.load(Ordering::Relaxed) > 0 {
        tracing::warn!("ProRes: {} of {} slices were damaged", failed.load(Ordering::Relaxed), tasks.len());
    }

    let format = if alpha_out {
        PixelFormat::Yuva444 { depth: 16 }
    } else {
        PixelFormat::Yuv { depth: 10, chroma_shift: (1, 0) }
    };
    let mut out_planes = vec![
        Plane { data: pool.share(y), stride: luma_stride },
        Plane { data: pool.share(cb), stride: chroma_stride },
        Plane { data: pool.share(cr), stride: chroma_stride },
    ];
    if alpha_out {
        out_planes.push(Plane { data: pool.share(a), stride: luma_stride });
    }
    Ok((CpuImage { width: hdr.width as u32, height: hdr.height as u32, format, planes: out_planes }, hdr.colour))
}
