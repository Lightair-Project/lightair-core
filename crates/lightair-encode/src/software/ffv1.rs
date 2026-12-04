//! FFV1 version 3 in software: lossless intra video written from RFC 9043, for archive exports
//! (Matroska, `V_FFV1`).
//!
//! Every picture is a keyframe made of independent slices (a grid of up to 32 by default, coded
//! on all cores), each with its own entropy coder, context states and 32-bit CRC; the stream's
//! configuration record ([`Encoder::config_record`]) is Matroska's CodecPrivate and carries its
//! own CRC. Samples are predicted by the median predictor and coded in 5-input quantised
//! contexts.
//!
//! Two entropy coders: the range coder (any depth) and Golomb-Rice codes with run mode (8-bit
//! only; the quickest). The range coder can start every slice from initial states learned from a
//! sample picture and carried in the configuration record, which is where most of the size
//! comes from: [`Encoder::with_sample`] (or [`Encoder::with_samples`], better with the stream's
//! first two pictures) tries the combinations of coder, context model, state table and learning
//! on the sample and builds the encoder with the smallest; [`Encoder::new`] makes the plain
//! range coder.
//!
//! Colour: YCbCr 4:2:0, 4:2:2 and 4:4:4 (or grey) at 8 to 16 bits with an optional alpha plane,
//! given as separate planes ([`Input::Planar`]); or RGB through the reversible colour transform
//! at 8 to 16 bits with optional alpha, given as RGBA or BGRA bytes ([`Input::Rgba8`],
//! [`Input::Bgra8`]) or 16-bit RGBA ([`Input::Rgba16`], samples in the low bits).
//!
//! ```ignore
//! let opts = Options::rgba(1920, 1080, 8);
//! let enc = Encoder::with_sample(opts, &Input::Rgba8 { data: &first, stride: 1920 * 4 })?;
//! let format = enc.format((30, 1), Color::BT709);      // for the Matroska track
//! let mut packet = Vec::new();
//! enc.encode(&Input::Rgba8 { data: &rgba, stride: 1920 * 4 }, &mut packet)?;
//! ```

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::Error;
use crate::format::{Color, VideoCodec, VideoFormat};

/// Chroma layout of a YCbCr stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Chroma {
    /// Luma only.
    Grey,
    /// 4:2:0.
    C420,
    /// 4:2:2.
    C422,
    /// 4:4:4.
    C444,
}

impl Chroma {
    /// (log2 horizontal, log2 vertical) subsampling.
    fn shifts(self) -> (u32, u32) {
        match self {
            Chroma::Grey | Chroma::C444 => (0, 0),
            Chroma::C422 => (1, 0),
            Chroma::C420 => (1, 1),
        }
    }
}

/// What the pictures are made of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Colorspace {
    /// Separate Y, Cb, Cr planes (and alpha), coded as they are.
    YCbCr(Chroma),
    /// R, G, B (and alpha) through the reversible colour transform, coded line by line.
    Rgb,
}

#[derive(Debug, Clone)]
pub struct Options {
    pub width: u32,
    pub height: u32,
    /// Bits per sample, 8 to 16 (samples sit in the low bits).
    pub bit_depth: u8,
    pub colorspace: Colorspace,
    /// A transparency plane is coded (and expected in the input).
    pub alpha: bool,
    /// Slices per picture (a grid close to this many); 0 picks by picture size (up to 32).
    pub slices: u32,
    /// Worker threads; 0: the machine's cores.
    pub threads: usize,
    /// The alternative range coder state transition table (smaller files than the default).
    pub custom_states: bool,
    /// The entropy coder.
    pub coder: Coder,
    /// The context model.
    pub contexts: Contexts,
    /// [`Encoder::with_sample`] also learns the range coder's initial states from the picture
    /// (they go in the configuration record) when that makes pictures smaller.
    pub train_states: bool,
    /// How many pictures the stream will have, when known (0: a hundred): the learned states are
    /// worth their bytes in the record only over that many pictures.
    pub frames: u32,
}

impl Options {
    /// RGBA pictures, alpha kept, at `bit_depth` bits per channel.
    pub fn rgba(width: u32, height: u32, bit_depth: u8) -> Options {
        Options {
            width,
            height,
            bit_depth,
            colorspace: Colorspace::Rgb,
            alpha: true,
            slices: 0,
            threads: 0,
            custom_states: true,
            coder: Coder::Auto,
            contexts: Contexts::Auto,
            train_states: true,
            frames: 0,
        }
    }

    /// Planar YCbCr pictures without alpha.
    pub fn ycbcr(width: u32, height: u32, bit_depth: u8, chroma: Chroma) -> Options {
        Options {
            width,
            height,
            bit_depth,
            colorspace: Colorspace::YCbCr(chroma),
            alpha: false,
            slices: 0,
            threads: 0,
            custom_states: true,
            coder: Coder::Auto,
            contexts: Contexts::Auto,
            train_states: true,
            frames: 0,
        }
    }
}

/// Which entropy coder a stream uses (fixed for the whole stream by its configuration record).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Coder {
    /// Golomb-Rice codes (8-bit samples only) or the range coder, whichever makes the first
    /// picture smaller: decided by [`Encoder::with_sample`]; [`Encoder::new`], which has no
    /// picture to try, takes the range coder.
    Auto,
    /// The range coder.
    Range,
    /// Golomb-Rice codes with run mode: faster, and smaller on flat synthetic pictures. 8-bit
    /// samples only (a wider stream falls back to the range coder).
    Golomb,
}

/// How many contexts the samples are sorted into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Contexts {
    /// Decided by [`Encoder::with_sample`] (from the first picture); [`Encoder::new`] takes
    /// `Large`.
    Auto,
    /// One set of tables with three inputs for every plane: few contexts, quick to learn.
    Small,
    /// Three inputs for luma and alpha, five for chroma: many contexts, finer modelling that pays
    /// on large natural pictures.
    Large,
}

/// One plane in memory; strides are in samples.
#[derive(Debug, Clone, Copy)]
pub enum PlaneRef<'a> {
    U8 { data: &'a [u8], stride: usize },
    U16 { data: &'a [u16], stride: usize },
}

/// One picture to encode.
#[derive(Debug, Clone, Copy)]
pub enum Input<'a> {
    /// Y, Cb, Cr (when the stream has chroma) and alpha (when it has alpha), in that order;
    /// unused entries `None`. Chroma planes are at their subsampled size.
    Planar { planes: [Option<PlaneRef<'a>>; 4] },
    /// 8-bit R, G, B, A bytes; `stride` in bytes.
    Rgba8 { data: &'a [u8], stride: usize },
    /// 8-bit B, G, R, A bytes; `stride` in bytes.
    Bgra8 { data: &'a [u8], stride: usize },
    /// 16-bit R, G, B, A samples (the stream's depth in the low bits); `stride` in samples.
    Rgba16 { data: &'a [u16], stride: usize },
}

// ---------------------------------------------------------------------------------------------
// Tables

/// The default state transition table (RFC 9043 figure 24): the next state after a 1.
const DEFAULT_ONE_STATE: [u8; 256] = [
    0, 0, 0, 0, 0, 0, 0, 0, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 37, 38, 39, 40, 41,
    42, 43, 44, 45, 46, 47, 48, 49, 50, 51, 52, 53, 54, 55, 56, 56, 57, 58, 59, 60, 61, 62, 63, 64, 65, 66, 67, 68, 69,
    70, 71, 72, 73, 74, 75, 75, 76, 77, 78, 79, 80, 81, 82, 83, 84, 85, 86, 87, 88, 89, 90, 91, 92, 93, 94, 94, 95, 96,
    97, 98, 99, 100, 101, 102, 103, 104, 105, 106, 107, 108, 109, 110, 111, 112, 113, 114, 114, 115, 116, 117, 118,
    119, 120, 121, 122, 123, 124, 125, 126, 127, 128, 129, 130, 131, 132, 133, 133, 134, 135, 136, 137, 138, 139, 140,
    141, 142, 143, 144, 145, 146, 147, 148, 149, 150, 151, 152, 152, 153, 154, 155, 156, 157, 158, 159, 160, 161, 162,
    163, 164, 165, 166, 167, 168, 169, 170, 171, 171, 172, 173, 174, 175, 176, 177, 178, 179, 180, 181, 182, 183, 184,
    185, 186, 187, 188, 189, 190, 190, 191, 192, 194, 194, 195, 196, 197, 198, 199, 200, 201, 202, 202, 204, 205, 206,
    207, 208, 209, 209, 210, 211, 212, 213, 215, 215, 216, 217, 218, 219, 220, 220, 222, 223, 224, 225, 226, 227, 227,
    229, 229, 230, 231, 232, 234, 234, 235, 236, 237, 238, 239, 240, 241, 242, 243, 244, 245, 246, 247, 248, 248, 0, 0,
    0, 0, 0, 0, 0,
];

/// The alternative state transition table (RFC 9043 figure 25).
const ALT_ONE_STATE: [u8; 256] = [
    0, 10, 10, 10, 10, 16, 16, 16, 28, 16, 16, 29, 42, 49, 20, 49, 59, 25, 26, 26, 27, 31, 33, 33, 33, 34, 34, 37, 67,
    38, 39, 39, 40, 40, 41, 79, 43, 44, 45, 45, 48, 48, 64, 50, 51, 52, 88, 52, 53, 74, 55, 57, 58, 58, 74, 60, 101,
    61, 62, 84, 66, 66, 68, 69, 87, 82, 71, 97, 73, 73, 82, 75, 111, 77, 94, 78, 87, 81, 83, 97, 85, 83, 94, 86, 99,
    89, 90, 99, 111, 92, 93, 134, 95, 98, 105, 98, 105, 110, 102, 108, 102, 118, 103, 106, 106, 113, 109, 112, 114,
    112, 116, 125, 115, 116, 117, 117, 126, 119, 125, 121, 121, 123, 145, 124, 126, 131, 127, 129, 165, 130, 132, 138,
    133, 135, 145, 136, 137, 139, 146, 141, 143, 142, 144, 148, 147, 155, 151, 149, 151, 150, 152, 157, 153, 154, 156,
    168, 158, 162, 161, 160, 172, 163, 169, 164, 166, 184, 167, 170, 177, 174, 171, 173, 182, 176, 180, 178, 175, 189,
    179, 181, 186, 183, 192, 185, 200, 187, 191, 188, 190, 197, 193, 196, 197, 194, 195, 196, 198, 202, 199, 201, 210,
    203, 207, 204, 205, 206, 208, 214, 209, 211, 221, 212, 213, 215, 224, 216, 217, 218, 219, 220, 222, 228, 223, 225,
    226, 224, 227, 229, 240, 230, 231, 232, 233, 234, 235, 236, 238, 239, 237, 242, 241, 243, 242, 244, 245, 246, 247,
    248, 249, 250, 251, 252, 252, 253, 254, 255,
];

/// The next state after a 1 and after a 0, given the table in use.
#[derive(Clone)]
struct Transitions {
    one: [u8; 256],
    zero: [u8; 256],
}

impl Transitions {
    fn new(one: &[u8; 256]) -> Transitions {
        let mut zero = [0u8; 256];
        for (i, z) in zero.iter_mut().enumerate().skip(1) {
            *z = (256 - one[256 - i] as u32) as u8;
        }
        Transitions { one: *one, zero }
    }
}

/// CRC tables for eight bytes at a time: `CRC_TABLES[0]` is the plain byte table.
const CRC_TABLES: [[u32; 256]; 8] = {
    let mut t = [[0u32; 256]; 8];
    let mut i = 0;
    while i < 256 {
        let mut c = (i as u32) << 24;
        let mut k = 0;
        while k < 8 {
            c = if c & 0x8000_0000 != 0 { (c << 1) ^ 0x04C1_1DB7 } else { c << 1 };
            k += 1;
        }
        t[0][i] = c;
        i += 1;
    }
    let mut n = 1;
    while n < 8 {
        let mut i = 0;
        while i < 256 {
            let prev = t[n - 1][i];
            t[n][i] = (prev << 8) ^ t[0][(prev >> 24) as usize];
            i += 1;
        }
        n += 1;
    }
    t
};

/// CRC-32 (polynomial 0x04C11DB7, initial value 0, no inversion), the remainder RFC 9043 stores
/// so the checked bytes as a whole leave zero.
fn crc32(data: &[u8]) -> u32 {
    let t = &CRC_TABLES;
    let mut c = 0u32;
    let (chunks, rest) = data.as_chunks::<8>();
    for b in chunks {
        let hi = u32::from_be_bytes([b[0], b[1], b[2], b[3]]) ^ c;
        c = t[7][(hi >> 24) as usize]
            ^ t[6][((hi >> 16) & 0xFF) as usize]
            ^ t[5][((hi >> 8) & 0xFF) as usize]
            ^ t[4][(hi & 0xFF) as usize]
            ^ t[3][b[4] as usize]
            ^ t[2][b[5] as usize]
            ^ t[1][b[6] as usize]
            ^ t[0][b[7] as usize];
    }
    for &b in rest {
        c = (c << 8) ^ t[0][((c >> 24) as u8 ^ b) as usize];
    }
    c
}

// ---------------------------------------------------------------------------------------------
// Range coder

struct Rac<'t> {
    low: u32,
    range: u32,
    out: Vec<u8>,
    tr: &'t Transitions,
}

impl<'t> Rac<'t> {
    fn new(tr: &'t Transitions, out: Vec<u8>) -> Rac<'t> {
        Rac { low: 0, range: 0xFF00, out, tr }
    }

    #[inline(always)]
    fn put(&mut self, state: &mut u8, bit: bool) {
        let s = *state as usize;
        let off = (self.range * s as u32) >> 8;
        if bit {
            self.low += self.range - off;
            self.range = off;
            *state = self.tr.one[s];
        } else {
            self.range -= off;
            *state = self.tr.zero[s];
        }
        if self.range < 256 {
            self.shift();
        }
    }

    #[inline(always)]
    fn shift(&mut self) {
        if self.low >= 0x1_0000 {
            self.carry();
        }
        self.out.push((self.low >> 8) as u8);
        self.low = (self.low & 0xFF) << 8;
        self.range <<= 8;
    }

    #[cold]
    #[inline(never)]
    fn carry(&mut self) {
        let mut i = self.out.len();
        while i > 0 {
            i -= 1;
            if self.out[i] == 0xFF {
                self.out[i] = 0;
            } else {
                self.out[i] += 1;
                break;
            }
        }
        self.low &= 0xFFFF;
    }

    /// A signed or unsigned integer in the coder's exponent/mantissa/sign form.
    #[inline(always)]
    fn put_symbol(&mut self, st: &mut [u8; 32], v: i32, signed: bool) {
        if v == 0 {
            self.put(&mut st[0], true);
            return;
        }
        self.put(&mut st[0], false);
        let a = v.unsigned_abs();
        let e = 31 - a.leading_zeros();
        for i in 0..e {
            self.put(&mut st[1 + i.min(9) as usize], true);
        }
        self.put(&mut st[1 + e.min(9) as usize], false);
        for i in (0..e).rev() {
            self.put(&mut st[22 + i.min(9) as usize], (a >> i) & 1 == 1);
        }
        if signed {
            self.put(&mut st[11 + e.min(10) as usize], v < 0);
        }
    }

    /// Ends the bytestream and returns the bytes. With `sentinel` (a slice, whose 3-byte size
    /// follows) the last symbol is the end marker a reader checks its position with: it has
    /// then taken one byte past the stream, the first byte of the slice footer (the high byte of
    /// the slice size), so the final byte is chosen with that byte in mind. Without it (the
    /// configuration record) readers see zeros past the end.
    fn finish(self, sentinel: bool) -> Vec<u8> {
        self.finish_before(sentinel, None)
    }

    /// As [`Rac::finish`], with the byte that follows the stream given when it is known (a Golomb
    /// slice's first byte); `None` is the slice footer's first byte.
    fn finish_before(mut self, sentinel: bool, next: Option<u8>) -> Vec<u8> {
        let mut ext = 0u32;
        if sentinel {
            let mut marker = 129u8;
            self.put(&mut marker, false);
            ext = match next {
                Some(b) => b as u32,
                None => ((self.out.len() + 1) >> 16) as u32 & 0xFF,
            };
        }
        // one more byte `h`, with the value h * 256 + ext inside [low, low + range)
        let h = if self.low > ext { (self.low - ext).div_ceil(256) } else { 0 };
        self.low = h * 256;
        if self.low >= 0x1_0000 {
            self.carry();
        }
        self.out.push((self.low >> 8) as u8);
        self.out
    }
}

// ---------------------------------------------------------------------------------------------
// Quantisation tables and contexts

/// Context quantisation: five tables mapping a sample difference (its low 8 bits) to a signed
/// level, scaled so the sum of the five indexes the context states.
struct Quant {
    /// `tabs[j][d & 255]`: level of input j, already multiplied by its place value.
    tabs: [[i32; 256]; 5],
    /// Run lengths of equal levels in each table's first half, as stored in the record.
    runs: [Vec<u32>; 5],
    context_count: usize,
}

impl Quant {
    /// Tables from, per input, the ascending |difference| values at which the level steps up.
    fn new(thresholds: [&[u32]; 5]) -> Quant {
        let mut tabs = [[0i32; 256]; 5];
        let mut runs: [Vec<u32>; 5] = Default::default();
        let mut scale = 1i64;
        for j in 0..5 {
            let mut level = [0i32; 128];
            for k in 0..128u32 {
                level[k as usize] = thresholds[j].iter().filter(|&&t| t <= k).count() as i32;
            }
            let levels = level[127] + 1;
            let mut r = Vec::new();
            let mut k = 0;
            while k < 128 {
                let mut n = 1;
                while k + n < 128 && level[k + n] == level[k] {
                    n += 1;
                }
                r.push(n as u32);
                k += n;
            }
            runs[j] = r;
            for k in 0..128 {
                tabs[j][k] = (scale as i32) * level[k];
            }
            for k in 1..128 {
                tabs[j][256 - k] = -tabs[j][k];
            }
            tabs[j][128] = -tabs[j][127];
            scale *= 2 * levels as i64 - 1;
        }
        assert!(scale <= 32768, "a decoder refuses more than 32768 context combinations");
        Quant { tabs, runs, context_count: ((scale + 1) / 2) as usize }
    }

    /// The table sets of a context model for `bits`-bit samples. Only a difference's low 8 bits
    /// reach the tables, so deeper pictures get thresholds spread over the part of that range
    /// their differences use.
    fn for_model(bits: u8, model: Model) -> Vec<Quant> {
        let (fine, coarse): (&[u32], &[u32]) =
            if bits <= 8 { (&[1, 2, 5, 12, 35], &[1, 4]) } else { (&[2, 6, 12, 24, 48, 96], &[6, 24]) };
        let plain = || Quant::new([fine, fine, fine, &[], &[]]);
        let chroma = || Quant::new([fine, fine, coarse, coarse, coarse]);
        let luma = || {
            if bits <= 8 {
                Quant::new([fine, fine, &[1, 3, 8], &[1, 3, 8], &[1, 4]])
            } else {
                Quant::new([fine, fine, &[4, 14, 40], coarse, coarse])
            }
        };
        match model {
            Model::Plain => vec![plain()],
            Model::Single => vec![chroma()],
            Model::Pair => vec![luma(), chroma()],
        }
    }
}

/// How the contexts are cut up: one 3-input set (few contexts, quick to learn: Golomb-Rice
/// codes); one 5-input set for every plane; or a finer set for luma and alpha and a coarser one
/// for chroma.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Model {
    Plain,
    Single,
    Pair,
}

// ---------------------------------------------------------------------------------------------
// Configuration record

fn put_bool(rac: &mut Rac, st: &mut [u8; 32], v: bool) {
    rac.put(&mut st[0], v);
}

/// Appends the 32-bit CRC that leaves the whole buffer with a zero remainder.
fn seal(buf: &mut Vec<u8>) {
    let c = crc32(buf);
    buf.extend_from_slice(&c.to_be_bytes());
}

#[derive(Clone, Copy)]
struct Layout {
    width: usize,
    height: usize,
    bits: u32,
    rgb: bool,
    chroma: bool,
    hs: u32,
    vs: u32,
    alpha: bool,
    /// RGB at 9 to 15 bits without alpha: the transform swaps blue for green.
    rct_blue_based: bool,
}

impl Layout {
    fn planes(&self) -> usize {
        1 + if self.chroma { 2 } else { 0 } + usize::from(self.alpha)
    }

    /// The state group of plane `p` (luma, the two chroma planes, alpha).
    fn group(&self, p: usize) -> usize {
        if !self.chroma && p == 1 { 2 } else { [0, 1, 1, 2][p] }
    }

    /// Bits of a coded sample difference.
    fn diff_bits(&self) -> u32 {
        self.bits + u32::from(self.rgb)
    }
}

fn config_record(
    lay: &Layout,
    quants: &[Quant],
    grid: (usize, usize),
    coder_type: i32,
    init: Option<&[Vec<[u8; 32]>]>,
) -> Vec<u8> {
    let default_tr = Transitions::new(&DEFAULT_ONE_STATE);
    let mut rac = Rac::new(&default_tr, Vec::new());
    let mut st = [128u8; 32];
    rac.put_symbol(&mut st, 3, false); // version
    rac.put_symbol(&mut st, 4, false); // micro_version
    rac.put_symbol(&mut st, coder_type, false); // coder_type
    if coder_type == 2 {
        for i in 1..256 {
            let d = ALT_ONE_STATE[i] as i32 - DEFAULT_ONE_STATE[i] as i32;
            rac.put_symbol(&mut st, d, true);
        }
    }
    rac.put_symbol(&mut st, lay.rgb as i32, false); // colorspace_type
    rac.put_symbol(&mut st, lay.bits as i32, false); // bits_per_raw_sample
    put_bool(&mut rac, &mut st, lay.chroma);
    rac.put_symbol(&mut st, lay.hs as i32, false);
    rac.put_symbol(&mut st, lay.vs as i32, false);
    put_bool(&mut rac, &mut st, lay.alpha);
    rac.put_symbol(&mut st, grid.0 as i32 - 1, false);
    rac.put_symbol(&mut st, grid.1 as i32 - 1, false);
    rac.put_symbol(&mut st, quants.len() as i32, false); // quant_table_set_count
    for quant in quants {
        // each quantisation table starts from fresh states
        for runs in &quant.runs {
            let mut qst = [128u8; 32];
            for &len in runs {
                rac.put_symbol(&mut qst, len as i32 - 1, false);
            }
        }
    }
    let mut st2 = [[128u8; 32]; 32];
    for i in 0..quants.len() {
        match init {
            Some(init) => {
                put_bool(&mut rac, &mut st, true); // states_coded
                // each state is coded as its difference from the same state of the context before,
                // with a symbol coder of its own per state index (kept across the sets)
                for j in 0..init[i].len() {
                    for k in 0..32 {
                        let pred = if j > 0 { init[i][j - 1][k] } else { 128 };
                        let delta = init[i][j][k].wrapping_sub(pred) as i8 as i32;
                        rac.put_symbol(&mut st2[k], delta, true);
                    }
                }
            }
            None => put_bool(&mut rac, &mut st, false), // states_coded
        }
    }
    rac.put_symbol(&mut st, 1, false); // ec
    rac.put_symbol(&mut st, 1, false); // intra
    let mut rec = rac.finish(false);
    seal(&mut rec);
    rec
}

// ---------------------------------------------------------------------------------------------
// Slices

#[derive(Clone, Copy, Debug)]
struct SliceRect {
    /// Grid position.
    gx: usize,
    gy: usize,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
}

struct Scratch {
    /// Context states per group.
    states: [Vec<[u8; 32]>; 3],
    /// Golomb-Rice mode: the same per group.
    vlc: [Vec<Vlc>; 3],
    /// Golomb-Rice mode: the slice's bits before they follow the header.
    body: Vec<u8>,
    /// Per plane: current row and the two above (each `width + 4` with the sample for x at x + 2).
    rows: [[Vec<i32>; 3]; 4],
}

impl Scratch {
    fn new(max_w: usize, contexts: usize, golomb: bool) -> Scratch {
        let row = || vec![0i32; max_w + 4];
        let plane = || [row(), row(), row()];
        let (range_n, vlc_n) = if golomb { (0, contexts) } else { (contexts, 0) };
        Scratch {
            states: [vec![[128; 32]; range_n], vec![[128; 32]; range_n], vec![[128; 32]; range_n]],
            vlc: [vec![Vlc::START; vlc_n], vec![Vlc::START; vlc_n], vec![Vlc::START; vlc_n]],
            body: Vec::new(),
            rows: [plane(), plane(), plane(), plane()],
        }
    }
}

/// Carries into the bytes already written before `pos`.
#[cold]
#[inline(never)]
unsafe fn carry_into(base: *mut u8, pos: usize) {
    let mut i = pos;
    while i > 0 {
        i -= 1;
        // SAFETY: `i < pos`, and the first `pos` bytes at `base` are written.
        unsafe {
            let b = base.add(i);
            if *b == 0xFF {
                *b = 0;
            } else {
                *b += 1;
                break;
            }
        }
    }
}

/// Codes one row of a plane. `cur[2..w + 2]` holds the row's samples; the borders are filled
/// here.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn code_row(
    rac: &mut Rac,
    states: &mut [[u8; 32]],
    q: &Quant,
    cur: &mut [i32],
    prev: &[i32],
    prev2: &[i32],
    w: usize,
    bits: u32,
) {
    cur[0] = 0;
    cur[1] = prev[2];
    cur[w + 2] = cur[w + 1];
    let half = 1i32 << (bits - 1);
    let mask = (1i32 << bits) - 1;
    let [q0, q1, q2, q3, q4] = &q.tabs;
    let cur = &cur[..w + 3];
    let prev = &prev[..w + 4];
    let prev2 = &prev2[..w + 3];
    // A sample takes at most one byte per binary decision, and fewer than 64 decisions.
    rac.out.reserve(w * 64 + 64);
    let one = &rac.tr.one;
    let zero = &rac.tr.zero;
    let mut low = rac.low;
    let mut range = rac.range;
    let base = rac.out.as_mut_ptr();
    let mut pos = rac.out.len();

    // One binary decision against `$st`.
    macro_rules! put {
        ($st:expr, $bit:expr) => {{
            let st: &mut u8 = $st;
            let s = *st as usize;
            let off = (range * s as u32) >> 8;
            if $bit {
                low += range - off;
                range = off;
                *st = one[s];
            } else {
                range -= off;
                *st = zero[s];
            }
            if range < 256 {
                if low >= 0x1_0000 {
                    // SAFETY: `pos` bytes are written at `base`.
                    unsafe { carry_into(base, pos) };
                    low &= 0xFFFF;
                }
                // SAFETY: room for `w * 64 + 64` bytes was reserved and a sample writes fewer
                // than 64.
                unsafe { *base.add(pos) = (low >> 8) as u8 };
                pos += 1;
                low = (low & 0xFF) << 8;
                range <<= 8;
            }
        }};
    }

    let mut cached = usize::MAX;
    let mut cached_state = 0u8;
    let mut ll = cur[0];
    let mut l = cur[1];
    let mut tl = prev[1];
    let mut t = prev[2];
    for x in 0..w {
        let tr = prev[x + 3];
        let tt = prev2[x + 2];
        let ctx = q0[((l - tl) & 255) as usize]
            + q1[((tl - t) & 255) as usize]
            + q2[((t - tr) & 255) as usize]
            + q3[((ll - l) & 255) as usize]
            + q4[((tt - t) & 255) as usize];
        let pred = (l + t - tl).clamp(l.min(t), l.max(t));
        let s = cur[x + 2];
        let mut d = s - pred;
        let sign = ctx >> 31;
        let idx = ((ctx ^ sign) - sign) as usize;
        d = (d ^ sign) - sign;
        d = ((d + half) & mask) - half;
        debug_assert!(idx < states.len());
        // The zero flag's state of the context in use is kept in a register: a run of samples in
        // one context (flat areas) would otherwise wait on the store and load of that byte.
        if idx != cached {
            // SAFETY: the context sum is below the table set's context count by construction.
            unsafe {
                if cached != usize::MAX {
                    states.get_unchecked_mut(cached)[0] = cached_state;
                }
                cached_state = states.get_unchecked(idx)[0];
            }
            cached = idx;
        }
        if d == 0 {
            put!(&mut cached_state, true);
        } else {
            put!(&mut cached_state, false);
            // SAFETY: as above.
            let st = unsafe { states.get_unchecked_mut(idx) };
            let a = d.unsigned_abs();
            let e = 31 - a.leading_zeros();
            for i in 0..e {
                put!(&mut st[1 + i.min(9) as usize], true);
            }
            put!(&mut st[1 + e.min(9) as usize], false);
            for i in (0..e).rev() {
                put!(&mut st[22 + i.min(9) as usize], (a >> i) & 1 == 1);
            }
            put!(&mut st[11 + e.min(10) as usize], d < 0);
        }
        ll = l;
        l = s;
        tl = t;
        t = tr;
    }
    if cached != usize::MAX {
        states[cached][0] = cached_state;
    }
    // SAFETY: `pos` bytes were written, within the reserved capacity.
    unsafe { rac.out.set_len(pos) };
    rac.low = low;
    rac.range = range;
}

// ---------------------------------------------------------------------------------------------
// Golomb-Rice mode (coder_type 0)

/// The adaptive state of one context in Golomb-Rice mode.
#[derive(Clone, Copy)]
struct Vlc {
    drift: i32,
    error_sum: i32,
    count: i32,
    bias: i32,
}

impl Vlc {
    const START: Vlc = Vlc { drift: 0, error_sum: 4, count: 1, bias: 0 };
}

/// Bit length of the run-length codes, by run index.
const LOG2_RUN: [u8; 41] = [
    0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18,
    19, 20, 21, 22, 23, 24,
];

/// Most significant bits first, into a byte vector.
struct BitSink {
    acc: u64,
    n: u32,
    out: Vec<u8>,
}

impl BitSink {
    /// Pads with zero bits to a whole byte and returns the bytes.
    fn finish(mut self) -> Vec<u8> {
        let pad = (8 - self.n % 8) % 8;
        self.acc <<= pad;
        self.n += pad;
        while self.n > 0 {
            self.n -= 8;
            self.out.push((self.acc >> self.n) as u8);
        }
        self.out
    }
}

/// Codes one row of a plane in Golomb-Rice mode. `ri` is the plane's run index. Same layout of
/// `cur`, `prev` and `prev2` as [`code_row`].
#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn code_row_golomb(
    sink: &mut BitSink,
    states: &mut [Vlc],
    q: &Quant,
    cur: &mut [i32],
    prev: &[i32],
    prev2: &[i32],
    w: usize,
    bits: u32,
    ri: &mut usize,
) {
    cur[0] = 0;
    cur[1] = prev[2];
    cur[w + 2] = cur[w + 1];
    let half = 1i32 << (bits - 1);
    let mask = (1i32 << bits) - 1;
    let [q0, q1, q2, q3, q4] = &q.tabs;
    let cur = &cur[..w + 3];
    let prev = &prev[..w + 4];
    let prev2 = &prev2[..w + 3];
    // At most 16 bytes a sample (a run's codes and one symbol), and a line's closing run.
    sink.out.reserve(w * 16 + 64);
    let mut acc = sink.acc;
    let mut nb = sink.n;
    let base = sink.out.as_mut_ptr();
    let mut pos = sink.out.len();

    // `$len` bits (at most 32) of `$val`.
    macro_rules! emit {
        ($val:expr, $len:expr) => {{
            let len: u32 = $len;
            acc = (acc << len) | ($val) as u64;
            nb += len;
            if nb >= 32 {
                nb -= 32;
                // SAFETY: room was reserved for the row's worst case.
                unsafe { (base.add(pos) as *mut u32).write_unaligned(((acc >> nb) as u32).to_be()) };
                pos += 4;
            }
        }};
    }

    // One difference `$c` (in the signed range of `bits` bits) against `$st`.
    macro_rules! vlc {
        ($st:expr, $c:expr) => {{
            let st: &mut Vlc = $st;
            let c: i32 = $c;
            // smallest k with count << k >= error_sum
            let k0 = (st.count.leading_zeros() as i32 - st.error_sum.leading_zeros() as i32).max(0);
            let k = (k0 + ((st.count << k0) < st.error_sum) as i32) as u32;
            let v = ((c - st.bias + half) & mask) - half;
            // the reader flips what it reads when the context's drift is far negative
            let coded = if 2 * st.drift < -st.count { -1 - v } else { v };
            let u = ((coded << 1) ^ (coded >> 31)) as u32;
            let prefix = u >> k;
            if prefix < 12 {
                emit!((1u32 << k) | (u & ((1u32 << k) - 1)), prefix + 1 + k);
            } else {
                emit!(u - 11, 12 + bits);
            }
            st.error_sum += v.abs();
            st.drift += v;
            if st.count == 128 {
                st.count >>= 1;
                st.drift >>= 1;
                st.error_sum >>= 1;
            }
            st.count += 1;
            if st.drift <= -st.count {
                st.bias = (st.bias - 1).max(-128);
                st.drift = (st.drift + st.count).max(-st.count + 1);
            } else if st.drift > 0 {
                st.bias = (st.bias + 1).min(127);
                st.drift = (st.drift - st.count).min(0);
            }
        }};
    }

    let mut ll = cur[0];
    let mut l = cur[1];
    let mut tl = prev[1];
    let mut t = prev[2];
    let mut run = 0u32;
    let mut in_run = false;
    for x in 0..w {
        let tr = prev[x + 3];
        let tt = prev2[x + 2];
        let ctx = q0[((l - tl) & 255) as usize]
            + q1[((tl - t) & 255) as usize]
            + q2[((t - tr) & 255) as usize]
            + q3[((ll - l) & 255) as usize]
            + q4[((tt - t) & 255) as usize];
        let pred = (l + t - tl).clamp(l.min(t), l.max(t));
        let s = cur[x + 2];
        let mut d = s - pred;
        let sign = ctx >> 31;
        let idx = ((ctx ^ sign) - sign) as usize;
        d = (d ^ sign) - sign;
        d = ((d + half) & mask) - half;
        debug_assert!(idx < states.len());
        // SAFETY: the context sum is below the table set's context count by construction.
        let st = unsafe { states.get_unchecked_mut(idx) };
        if !in_run && idx == 0 {
            in_run = true;
            run = 0;
        }
        if in_run {
            if d == 0 {
                run += 1;
            } else {
                // the run ends here: its codes, then the nonzero difference (zero is left out)
                let mut len = run;
                loop {
                    let lg = LOG2_RUN[*ri] as u32;
                    if len >= 1 << lg {
                        emit!(1u32, 1);
                        len -= 1 << lg;
                        *ri += 1;
                    } else {
                        emit!(len, lg + 1);
                        break;
                    }
                }
                if *ri > 0 {
                    *ri -= 1;
                }
                in_run = false;
                vlc!(st, if d > 0 { d - 1 } else { d });
            }
        } else {
            vlc!(st, d);
        }
        ll = l;
        l = s;
        tl = t;
        t = tr;
    }
    if in_run {
        // the run reaches the end of the line: whole chunks, then one more that overruns it
        let mut len = run;
        while len > 0 {
            emit!(1u32, 1);
            let chunk = 1u32 << LOG2_RUN[*ri];
            if len < chunk {
                break;
            }
            len -= chunk;
            *ri += 1;
        }
    }
    // SAFETY: `pos` bytes were written, within the reserved capacity.
    unsafe { sink.out.set_len(pos) };
    sink.acc = acc;
    sink.n = nb;
}

/// How often each binary decision of the range coder came out 0 and 1, per context.
type Counts = Vec<[[u32; 2]; 32]>;

/// Tallies one row of a plane the way [`code_row`] would code it, without coding it.
#[allow(clippy::too_many_arguments)]
fn count_row(counts: &mut Counts, q: &Quant, cur: &mut [i32], prev: &[i32], prev2: &[i32], w: usize, bits: u32) {
    cur[0] = 0;
    cur[1] = prev[2];
    cur[w + 2] = cur[w + 1];
    let half = 1i32 << (bits - 1);
    let mask = (1i32 << bits) - 1;
    let [q0, q1, q2, q3, q4] = &q.tabs;
    let (mut ll, mut l, mut tl, mut t) = (cur[0], cur[1], prev[1], prev[2]);
    for x in 0..w {
        let tr = prev[x + 3];
        let tt = prev2[x + 2];
        let ctx = q0[((l - tl) & 255) as usize]
            + q1[((tl - t) & 255) as usize]
            + q2[((t - tr) & 255) as usize]
            + q3[((ll - l) & 255) as usize]
            + q4[((tt - t) & 255) as usize];
        let pred = (l + t - tl).clamp(l.min(t), l.max(t));
        let s = cur[x + 2];
        let mut d = s - pred;
        let sign = ctx >> 31;
        let idx = ((ctx ^ sign) - sign) as usize;
        d = (d ^ sign) - sign;
        d = ((d + half) & mask) - half;
        let c = &mut counts[idx];
        if d == 0 {
            c[0][1] += 1;
        } else {
            c[0][0] += 1;
            let a = d.unsigned_abs();
            let e = 31 - a.leading_zeros();
            for i in 0..e {
                c[1 + i.min(9) as usize][1] += 1;
            }
            c[1 + e.min(9) as usize][0] += 1;
            for i in (0..e).rev() {
                c[22 + i.min(9) as usize][((a >> i) & 1) as usize] += 1;
            }
            c[11 + e.min(10) as usize][(d < 0) as usize] += 1;
        }
        ll = l;
        l = s;
        tl = t;
        t = tr;
    }
}

/// Rotates a plane's row buffers: the current row becomes the one above.
#[inline(always)]
fn rotate(rows: &mut [Vec<i32>; 3]) {
    // [cur, prev, prev2] -> [prev2 (reused), cur, prev]
    rows.swap(1, 2);
    rows.swap(0, 1);
}

fn load_plane_row(p: &PlaneRef, x0: usize, y: usize, w: usize, bits_signed16: bool, out: &mut [i32]) {
    match *p {
        PlaneRef::U8 { data, stride } => {
            let row = &data[y * stride + x0..y * stride + x0 + w];
            for (o, &v) in out[2..w + 2].iter_mut().zip(row) {
                *o = v as i32;
            }
        }
        PlaneRef::U16 { data, stride } => {
            let row = &data[y * stride + x0..y * stride + x0 + w];
            if bits_signed16 {
                for (o, &v) in out[2..w + 2].iter_mut().zip(row) {
                    *o = v as i16 as i32;
                }
            } else {
                for (o, &v) in out[2..w + 2].iter_mut().zip(row) {
                    *o = v as i32;
                }
            }
        }
    }
}

/// Reversible colour transform of one row of interleaved samples into the planes' rows.
#[inline(always)]
fn rct_row<T: Copy + Into<i32>>(src: &[T], ord: [usize; 4], lay: &Layout, w: usize, rows: &mut [[Vec<i32>; 3]; 4]) {
    let off = 1i32 << lay.bits;
    let [r_i, g_i, b_i, a_i] = ord;
    let [p0, p1, p2, p3] = rows;
    let (y_row, cb_row, cr_row) = (&mut p0[0][2..w + 2], &mut p1[0][2..w + 2], &mut p2[0][2..w + 2]);
    if lay.rct_blue_based {
        for x in 0..w {
            let px = &src[x * 4..x * 4 + 4];
            let (r, g, b): (i32, i32, i32) = (px[r_i].into(), px[g_i].into(), px[b_i].into());
            let cb = g - b;
            let cr = r - b;
            y_row[x] = b + ((cb + cr) >> 2);
            cb_row[x] = cb + off;
            cr_row[x] = cr + off;
        }
    } else {
        for x in 0..w {
            let px = &src[x * 4..x * 4 + 4];
            let (r, g, b): (i32, i32, i32) = (px[r_i].into(), px[g_i].into(), px[b_i].into());
            let cb = b - g;
            let cr = r - g;
            y_row[x] = g + ((cb + cr) >> 2);
            cb_row[x] = cb + off;
            cr_row[x] = cr + off;
        }
    }
    if lay.alpha {
        let a_row = &mut p3[0][2..w + 2];
        for x in 0..w {
            a_row[x] = src[x * 4 + a_i].into();
        }
    }
}

struct Shared<'a> {
    lay: Layout,
    quants: &'a [Quant],
    tr: &'a Transitions,
    golomb: bool,
    /// Trained initial range coder states, per quantisation table set.
    init: Option<&'a [Vec<[u8; 32]>]>,
}

impl Shared<'_> {
    /// The quantisation table set the plane group `g` uses: luma and alpha the first, chroma the
    /// second (when there are two).
    fn set_of(&self, g: usize) -> usize {
        if self.quants.len() > 1 { [0, 1, 0][g] } else { 0 }
    }
}

/// Where a slice's samples go: the range coder, or Golomb-Rice bits.
enum Sink<'a, 't> {
    Range(&'a mut Rac<'t>),
    Golomb(&'a mut BitSink),
    /// Training: tallies per plane group instead of coding.
    Count(&'a mut [Counts; 3]),
}

/// One row of plane `p` into the sink; the Golomb mode's run index is `ri`.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn code_plane_row(
    sink: &mut Sink,
    sc_states: &mut [Vec<[u8; 32]>; 3],
    sc_vlc: &mut [Vec<Vlc>; 3],
    g: usize,
    q: &Quant,
    r: &mut [Vec<i32>; 3],
    w: usize,
    bits: u32,
    ri: &mut usize,
) {
    let [cur, prev, prev2] = r;
    match sink {
        Sink::Range(rac) => code_row(rac, &mut sc_states[g], q, cur, prev, prev2, w, bits),
        Sink::Golomb(bs) => code_row_golomb(bs, &mut sc_vlc[g], q, cur, prev, prev2, w, bits, ri),
        Sink::Count(cs) => count_row(&mut cs[g], q, cur, prev, prev2, w, bits),
    }
    rotate(r);
}

#[allow(clippy::needless_range_loop)]
fn encode_slice(
    sh: &Shared,
    input: &Input,
    rect: &SliceRect,
    first: bool,
    sc: &mut Scratch,
    mut out: Vec<u8>,
    mut count: Option<&mut [Counts; 3]>,
) -> Vec<u8> {
    let lay = &sh.lay;
    out.clear();
    let mut rac = Rac::new(sh.tr, out);
    if first {
        // the frame's keyframe flag opens the first slice
        let mut key = 128u8;
        rac.put(&mut key, true);
    }
    // slice header
    let mut hst = [128u8; 32];
    rac.put_symbol(&mut hst, rect.gx as i32, false);
    rac.put_symbol(&mut hst, rect.gy as i32, false);
    rac.put_symbol(&mut hst, 0, false); // slice_width - 1
    rac.put_symbol(&mut hst, 0, false); // slice_height - 1
    for g in 0..(2 + usize::from(lay.alpha)) {
        rac.put_symbol(&mut hst, sh.set_of(g) as i32, false); // quant_table_set_index
    }
    rac.put_symbol(&mut hst, 0, false); // picture_structure
    rac.put_symbol(&mut hst, 0, false); // sar_num
    rac.put_symbol(&mut hst, 0, false); // sar_den

    let used = [true, lay.chroma, lay.alpha];
    for (gi, (g, _)) in sc.states.iter_mut().zip(used).enumerate().filter(|(_, (_, u))| *u) {
        match sh.init {
            Some(init) => {
                let set = &init[sh.set_of(gi)];
                g[..set.len()].copy_from_slice(set);
            }
            None => g.fill([128; 32]),
        }
    }
    for (g, _) in sc.vlc.iter_mut().zip(used).filter(|(_, u)| *u) {
        g.fill(Vlc::START);
    }
    let bits = lay.diff_bits();
    let signed16 = lay.bits == 16 && !lay.rgb;
    let Scratch { states, vlc, body, rows } = sc;
    let mut bit_sink = BitSink { acc: 0, n: 0, out: std::mem::take(body) };
    bit_sink.out.clear();
    let mut ri = 0usize;
    macro_rules! sink {
        () => {
            if let Some(c) = count.as_deref_mut() {
                Sink::Count(c)
            } else if sh.golomb {
                Sink::Golomb(&mut bit_sink)
            } else {
                Sink::Range(&mut rac)
            }
        };
    }
    if !lay.rgb {
        let Input::Planar { planes } = input else { unreachable!() };
        for p in 0..lay.planes() {
            let (pw, ph, px, py) = if lay.chroma && (p == 1 || p == 2) {
                (
                    (rect.w + (1 << lay.hs) - 1) >> lay.hs,
                    (rect.h + (1 << lay.vs) - 1) >> lay.vs,
                    rect.x >> lay.hs,
                    rect.y >> lay.vs,
                )
            } else {
                (rect.w, rect.h, rect.x, rect.y)
            };
            let plane = planes[p].as_ref().unwrap();
            let r = &mut rows[p];
            for row in r.iter_mut() {
                row[..pw + 4].fill(0);
            }
            let q = &sh.quants[sh.set_of(lay.group(p))];
            ri = 0;
            let mut sk = sink!();
            for y in 0..ph {
                load_plane_row(plane, px, py + y, pw, signed16, &mut r[0]);
                code_plane_row(&mut sk, states, vlc, lay.group(p), q, r, pw, bits, &mut ri);
            }
        }
    } else {
        for p in 0..lay.planes() {
            for row in rows[p].iter_mut() {
                row[..rect.w + 4].fill(0);
            }
        }
        let mut sk = sink!();
        for y in 0..rect.h {
            let yy = rect.y + y;
            match *input {
                Input::Rgba8 { data, stride } => {
                    let s = &data[yy * stride + rect.x * 4..yy * stride + (rect.x + rect.w) * 4];
                    rct_row(s, [0, 1, 2, 3], lay, rect.w, rows);
                }
                Input::Bgra8 { data, stride } => {
                    let s = &data[yy * stride + rect.x * 4..yy * stride + (rect.x + rect.w) * 4];
                    rct_row(s, [2, 1, 0, 3], lay, rect.w, rows);
                }
                Input::Rgba16 { data, stride } => {
                    let s = &data[yy * stride + rect.x * 4..yy * stride + (rect.x + rect.w) * 4];
                    rct_row(s, [0, 1, 2, 3], lay, rect.w, rows);
                }
                Input::Planar { .. } => unreachable!(),
            }
            for p in 0..lay.planes() {
                let q = &sh.quants[sh.set_of(lay.group(p))];
                code_plane_row(&mut sk, states, vlc, lay.group(p), q, &mut rows[p], rect.w, bits, &mut ri);
            }
        }
    }
    if count.is_some() {
        return Vec::new();
    }
    let mut out = if sh.golomb {
        let golomb_bytes = bit_sink.finish();
        // the header's range coder ends just before the Golomb bits, which it reads one byte into
        let mut head = rac.finish_before(true, Some(golomb_bytes[0]));
        head.extend_from_slice(&golomb_bytes);
        *body = golomb_bytes;
        head
    } else {
        *body = bit_sink.out;
        rac.finish(true)
    };
    // footer: size, error status, CRC over the whole slice
    let size = out.len();
    out.extend_from_slice(&(size as u32).to_be_bytes()[1..]);
    out.push(0);
    seal(&mut out);
    out
}

// ---------------------------------------------------------------------------------------------
// Encoder

/// Initial range coder states from tallies: for every context and state index the likelihood of
/// a 1, pulled toward the average over all contexts by `weight` observations (so a context seen
/// little stays near it); contexts seen fewer than `min_seen` times follow the one before, which
/// is cheapest to store.
fn states_from(tally: &[Vec<[[u64; 2]; 32]>], weight: f64, min_seen: f64) -> Vec<Vec<[u8; 32]>> {
    tally
        .iter()
        .map(|sum| {
            let mut prior = [0.5f64; 32];
            for k in 0..32 {
                let (n0, n1) = sum.iter().fold((0u64, 0u64), |a, c| (a.0 + c[k][0], a.1 + c[k][1]));
                prior[k] = (n1 as f64 + 1.0) / ((n0 + n1) as f64 + 2.0);
            }
            let mut set: Vec<[u8; 32]> = Vec::with_capacity(sum.len());
            for (j, c) in sum.iter().enumerate() {
                let mut st = if j > 0 { set[j - 1] } else { [128u8; 32] };
                for k in 0..32 {
                    let (n0, n1) = (c[k][0] as f64, c[k][1] as f64);
                    if n0 + n1 >= min_seen {
                        let p = (n1 + weight * prior[k]) / (n0 + n1 + weight);
                        st[k] = (p * 256.0).round().clamp(1.0, 255.0) as u8;
                    }
                }
                set.push(st);
            }
            set
        })
        .collect()
}

pub struct Encoder {
    opts: Options,
    lay: Layout,
    quants: Vec<Quant>,
    tr: Transitions,
    rects: Vec<SliceRect>,
    grid: (usize, usize),
    record: Vec<u8>,
    golomb: bool,
    /// Initial range coder states per quantisation table set (carried by the record).
    init: Option<Vec<Vec<[u8; 32]>>>,
    /// (weight, least count) the states were learned with.
    learned: Option<(f64, f64)>,
    threads: usize,
    pool: Mutex<Vec<Scratch>>,
    bufs: Mutex<Vec<Vec<u8>>>,
}

/// A grid of at most `target` slices whose borders fall on whole chroma samples: as many slices
/// as fit with the slices not more than 2.5 times wider than tall or the reverse (a wafer-thin
/// slice codes worse), the closest to square among those. A picture over CIF size gets the most
/// slices there are, whatever their shape, when the shapes allow fewer than the four the format
/// asks for.
fn choose_grid(w: usize, h: usize, target: usize, hs: u32, vs: u32) -> (usize, usize) {
    let ok = |n: usize, len: usize, sh: u32| (1..n).all(|i| (i * len / n).is_multiple_of(1usize << sh));
    let search = |max_aspect: f64| {
        let mut best = (1usize, 1usize);
        let mut best_key = (1usize, f64::MAX);
        for nv in 1..=target {
            for nh in 1..=target / nv {
                if (nh > 1 && (w / nh < 64 || !ok(nh, w, hs))) || (nv > 1 && (h / nv < 16 || !ok(nv, h, vs))) {
                    continue;
                }
                let aspect = ((w as f64 / nh as f64) / (h as f64 / nv as f64)).ln().abs();
                if aspect > max_aspect && nh * nv > 1 {
                    continue;
                }
                let n = nh * nv;
                if n > best_key.0 || (n == best_key.0 && aspect < best_key.1) {
                    best = (nh, nv);
                    best_key = (n, aspect);
                }
            }
        }
        best
    };
    let shaped = search(2.5f64.ln());
    if shaped.0 * shaped.1 < 4 && w * h > 101_376 {
        let any = search(f64::MAX);
        if any.0 * any.1 > shaped.0 * shaped.1 {
            return any;
        }
    }
    shaped
}

impl Encoder {
    /// An encoder for `opts`. With [`Coder::Auto`] this is the range coder; use
    /// [`Encoder::with_sample`] to let the first picture decide.
    pub fn new(opts: Options) -> Result<Encoder, Error> {
        let golomb = opts.coder == Coder::Golomb && opts.bit_depth == 8;
        let large = opts.contexts != Contexts::Small;
        Encoder::build(opts, golomb, large)
    }

    /// An encoder for `opts` whose choices left to [`Coder::Auto`] and [`Contexts::Auto`] (and,
    /// for the range coder, the state transition table) are the ones that make `sample` (a typical
    /// picture, usually the first) smallest: every combination is encoded once, in memory.
    /// Anything fixed by `opts` stays as it is.
    pub fn with_sample(opts: Options, sample: &Input) -> Result<Encoder, Error> {
        Encoder::with_samples(opts, sample, None)
    }

    /// As [`Encoder::with_sample`], with a second picture (the stream's next one) to judge by:
    /// the variants learn from `first` and are measured on `second`, which is how they will
    /// meet the stream. With one picture they learn from half of its slices and are judged by the
    /// other half, which holds back variants that merely remember it.
    pub fn with_samples(opts: Options, first: &Input, second: Option<&Input>) -> Result<Encoder, Error> {
        let golombs: &[bool] = match opts.coder {
            Coder::Range => &[false],
            Coder::Golomb if opts.bit_depth == 8 => &[true],
            Coder::Golomb => &[false],
            Coder::Auto if opts.bit_depth == 8 => &[true, false],
            Coder::Auto => &[false],
        };
        let larges: &[bool] = match opts.contexts {
            Contexts::Small => &[false],
            Contexts::Large => &[true],
            Contexts::Auto => &[false, true],
        };
        // The states are learned from the slices of one parity and every variant is judged by
        // the slices of the other, so a variant that only remembers this picture doesn't win.
        // (One slice: the whole picture, learned from and judged by.)
        let sliced = second.is_none() && Encoder::build(opts.clone(), false, true)?.rects.len() >= 2;
        let (learn_from, judge_by) = if sliced { (Some(0), Some(1)) } else { (None, None) };
        let weight_of_judged = if sliced { 2 } else { 1 };
        let judged = second.unwrap_or(first);
        let frames = if opts.frames == 0 { 100 } else { opts.frames as usize };
        // what a variant costs per picture: the judged bytes and its share of the larger record
        let cost = |enc: &Encoder, record_extra: usize| -> Result<usize, Error> {
            Ok(enc.trial_size(judged, judge_by)? * weight_of_judged + record_extra / frames)
        };
        let tables: &[bool] = if opts.custom_states { &[true, false] } else { &[false] };
        // (cost, golomb, large, custom, how the states are learned)
        type Variant = (usize, bool, bool, bool, Option<(f64, f64)>);
        let mut best: Option<Variant> = None;
        for &golomb in golombs {
            for &large in larges {
                let mut consider = |v: Variant| {
                    if best.as_ref().is_none_or(|b| v.0 < b.0) {
                        best = Some(v);
                    }
                };
                let make = |custom: bool| -> Result<Encoder, Error> {
                    let mut o = opts.clone();
                    o.custom_states = custom && !golomb;
                    Encoder::build(o, golomb, large)
                };
                if golomb {
                    consider((cost(&make(false)?, 0)?, true, large, false, None));
                    continue;
                }
                for &custom in tables {
                    let plain = make(custom)?;
                    consider((cost(&plain, 0)?, false, large, custom, None));
                }
                if opts.train_states {
                    let custom = tables[0];
                    let plain_record = make(custom)?.record.len();
                    let tally = make(custom)?.tally(first, learn_from)?;
                    // how much to trust the picture's counts against the average, and how rare a
                    // context may be and still be written into the record
                    for (weight, min_seen) in [(0.7, 1.0), (2.0, 1.0), (6.0, 1.0), (3.0, 5.0)] {
                        let enc = make(custom)?.with_states(states_from(&tally, weight, min_seen), (weight, min_seen));
                        let extra = enc.record.len().saturating_sub(plain_record);
                        consider((cost(&enc, extra)?, false, large, custom, Some((weight, min_seen))));
                    }
                }
            }
        }
        let (_, golomb, large, custom, learn) = best.expect("at least one variant");
        let mut o = opts;
        o.custom_states = custom && !golomb;
        let enc = Encoder::build(o, golomb, large)?;
        Ok(match learn {
            Some((weight, min_seen)) => {
                // learned again from the whole picture
                let mut tally = enc.tally(first, None)?;
                if let Some(second) = second {
                    let more = enc.tally(second, None)?;
                    for (set, extra) in tally.iter_mut().zip(more) {
                        for (c, e) in set.iter_mut().zip(extra) {
                            for k in 0..32 {
                                c[k][0] += e[k][0];
                                c[k][1] += e[k][1];
                            }
                        }
                    }
                }
                let states = states_from(&tally, weight, min_seen);
                enc.with_states(states, (weight, min_seen))
            }
            None => enc,
        })
    }

    /// How often every binary decision of the range coder came out 0 and 1 in `sample`, per
    /// context of each quantisation table set (planes sharing a set add up).
    #[allow(clippy::needless_range_loop)]
    fn tally(&self, sample: &Input, parity: Option<usize>) -> Result<Vec<Vec<[[u64; 2]; 32]>>, Error> {
        self.check(sample)?;
        let shared = Shared { lay: self.lay, quants: &self.quants, tr: &self.tr, golomb: false, init: None };
        let contexts = self.quants.iter().map(|q| q.context_count).max().unwrap_or(1);
        let mut counts: [Counts; 3] = std::array::from_fn(|_| vec![[[0u32; 2]; 32]; contexts]);
        let mut sc = Scratch::new(self.lay.width / self.grid.0 + 2, contexts, false);
        for (i, rect) in self.rects.iter().enumerate() {
            if parity.is_some_and(|p| i % 2 != p) {
                continue;
            }
            encode_slice(&shared, sample, rect, i == 0, &mut sc, Vec::new(), Some(&mut counts));
        }
        let mut sets = Vec::new();
        for (si, q) in self.quants.iter().enumerate() {
            let n = q.context_count;
            let mut sum = vec![[[0u64; 2]; 32]; n];
            for g in 0..3 {
                if shared.set_of(g) != si {
                    continue;
                }
                for j in 0..n {
                    for k in 0..32 {
                        for b in 0..2 {
                            sum[j][k][b] += counts[g][j][k][b] as u64;
                        }
                    }
                }
            }
            sets.push(sum);
        }
        Ok(sets)
    }

    /// The same encoder with `init` as the range coder's initial states.
    fn with_states(mut self, init: Vec<Vec<[u8; 32]>>, how: (f64, f64)) -> Encoder {
        let coder_type = if self.opts.custom_states { 2 } else { 1 };
        self.record = config_record(&self.lay, &self.quants, self.grid, coder_type, Some(&init));
        self.init = Some(init);
        self.learned = Some(how);
        self
    }

    /// A line saying how the stream is coded: coder, context sets, state table, learned states.
    pub fn summary(&self) -> String {
        let coder = if self.golomb {
            "Golomb-Rice"
        } else if self.opts.custom_states {
            "range coder, alternative states"
        } else {
            "range coder, default states"
        };
        let contexts: Vec<String> = self.quants.iter().map(|q| q.context_count.to_string()).collect();
        let learned = match self.learned {
            Some((w, m)) => format!(", learned initial states (weight {w}, from {m} seen)"),
            None => String::new(),
        };
        format!(
            "{coder}, {} slices, contexts {}{learned}, record {} bytes",
            self.rects.len(),
            contexts.join("+"),
            self.record.len()
        )
    }

    /// Whether the stream is coded with Golomb-Rice codes.
    pub fn is_golomb(&self) -> bool {
        self.golomb
    }

    fn build(opts: Options, golomb: bool, large: bool) -> Result<Encoder, Error> {
        if opts.width == 0 || opts.height == 0 || opts.width > 65535 || opts.height > 65535 {
            return Err(Error::Unsupported("FFV1 pictures are 1 to 65535 pixels each way".into()));
        }
        if !(8..=16).contains(&opts.bit_depth) {
            return Err(Error::Unsupported("FFV1 here takes 8 to 16 bits per sample".into()));
        }
        let (chroma, hs, vs, rgb) = match opts.colorspace {
            Colorspace::YCbCr(c) => {
                let (h, v) = c.shifts();
                (c != Chroma::Grey, h, v, false)
            }
            Colorspace::Rgb => (true, 0, 0, true),
        };
        let bits = opts.bit_depth as u32;
        let lay = Layout {
            width: opts.width as usize,
            height: opts.height as usize,
            bits,
            rgb,
            chroma,
            hs,
            vs,
            alpha: opts.alpha,
            rct_blue_based: rgb && (9..=15).contains(&bits) && !opts.alpha,
        };
        let threads = if opts.threads == 0 {
            std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4)
        } else {
            opts.threads
        };
        let area = lay.width * lay.height;
        let target = if opts.slices > 0 {
            opts.slices as usize
        } else {
            // By picture size, then up to a whole number of slices per thread (up to twice as
            // many, and slices of at least 60000 pixels) so no core idles in the last round.
            let base = (area / 120_000).clamp(4, 32);
            let even = base.div_ceil(threads) * threads;
            if threads > 1 && even != base && even <= base * 2 && even <= (area / 60_000).max(base) {
                even
            } else {
                base
            }
        };
        // (Over CIF size the format asks for at least four slices; a size whose chroma borders
        // can't fall on whole samples in four takes the most it can.)
        let grid = choose_grid(lay.width, lay.height, target.min(64), hs, vs);
        let model = if golomb {
            Model::Plain
        } else if large {
            Model::Pair
        } else {
            Model::Single
        };
        let quants = Quant::for_model(opts.bit_depth, model);
        let tr = Transitions::new(if opts.custom_states && !golomb { &ALT_ONE_STATE } else { &DEFAULT_ONE_STATE });
        let mut rects = Vec::new();
        for gy in 0..grid.1 {
            for gx in 0..grid.0 {
                let x0 = gx * lay.width / grid.0;
                let x1 = (gx + 1) * lay.width / grid.0;
                let y0 = gy * lay.height / grid.1;
                let y1 = (gy + 1) * lay.height / grid.1;
                rects.push(SliceRect { gx, gy, x: x0, y: y0, w: x1 - x0, h: y1 - y0 });
            }
        }
        let coder_type = if golomb {
            0
        } else if opts.custom_states {
            2
        } else {
            1
        };
        let record = config_record(&lay, &quants, grid, coder_type, None);
        Ok(Encoder {
            opts,
            lay,
            quants,
            tr,
            rects,
            grid,
            record,
            golomb,
            init: None,
            learned: None,
            threads,
            pool: Mutex::new(Vec::new()),
            bufs: Mutex::new(Vec::new()),
        })
    }

    /// The configuration record: Matroska's CodecPrivate for this stream.
    pub fn config_record(&self) -> &[u8] {
        &self.record
    }

    /// The track format for a Matroska file at `fps` (numerator, denominator).
    pub fn format(&self, fps: (u32, u32), color: Color) -> VideoFormat {
        let f = VideoFormat::with_config(
            VideoCodec::Ffv1,
            self.opts.width,
            self.opts.height,
            fps,
            self.record.clone(),
            color,
        );
        if self.opts.alpha { f.with_alpha(Vec::new()) } else { f }
    }

    /// Slices per picture: (columns, rows).
    pub fn slice_grid(&self) -> (usize, usize) {
        self.grid
    }

    #[allow(clippy::needless_range_loop)]
    fn check(&self, input: &Input) -> Result<(), Error> {
        let (w, h) = (self.lay.width, self.lay.height);
        let need = |len: usize, stride: usize, rows: usize, cols: usize, per: usize| {
            rows == 0 || (stride >= cols * per && len >= (rows - 1) * stride + cols * per)
        };
        let bad = Error::Invalid("the picture doesn't match the encoder's size and format");
        match (*input, self.lay.rgb) {
            (Input::Planar { planes }, false) => {
                for p in 0..self.lay.planes() {
                    let (pw, ph) = if self.lay.chroma && (p == 1 || p == 2) {
                        ((w + (1 << self.lay.hs) - 1) >> self.lay.hs, (h + (1 << self.lay.vs) - 1) >> self.lay.vs)
                    } else {
                        (w, h)
                    };
                    match planes[p] {
                        Some(PlaneRef::U8 { data, stride })
                            if self.lay.bits == 8 && need(data.len(), stride, ph, pw, 1) => {}
                        Some(PlaneRef::U16 { data, stride }) if need(data.len(), stride, ph, pw, 1) => {}
                        _ => return Err(bad),
                    }
                }
                Ok(())
            }
            (Input::Rgba8 { data, stride } | Input::Bgra8 { data, stride }, true)
                if self.lay.bits == 8 && need(data.len(), stride, h, w, 4) =>
            {
                Ok(())
            }
            (Input::Rgba16 { data, stride }, true) if need(data.len(), stride, h, w, 4) => Ok(()),
            _ => Err(bad),
        }
    }

    /// Encodes one picture (a keyframe) into `out`, replacing its contents.
    pub fn encode(&self, input: &Input, out: &mut Vec<u8>) -> Result<(), Error> {
        let all = self.run(input, None)?;
        out.clear();
        let mut bufs = self.bufs.lock().unwrap();
        for (_, b) in all {
            if b.len() > 0xFF_FFFF + 8 {
                return Err(Error::Unsupported("an FFV1 slice is over 16 MB: use more slices".into()));
            }
            out.extend_from_slice(&b);
            bufs.push(b);
        }
        Ok(())
    }

    /// The bytes of the slices whose index has the given parity (all of them for `None`), in order.
    fn run(&self, input: &Input, parity: Option<usize>) -> Result<Vec<(usize, Vec<u8>)>, Error> {
        self.check(input)?;
        let n = self.rects.len();
        let shared = Shared {
            lay: self.lay,
            quants: &self.quants,
            tr: &self.tr,
            golomb: self.golomb,
            init: self.init.as_deref(),
        };
        let next = AtomicUsize::new(0);
        let workers = self.threads.min(n).max(1);
        let work = |res: &mut Vec<(usize, Vec<u8>)>| {
            let mut sc = self.pool.lock().unwrap().pop().unwrap_or_else(|| {
                Scratch::new(
                    self.lay.width / self.grid.0 + 2,
                    self.quants.iter().map(|q| q.context_count).max().unwrap_or(1),
                    self.golomb,
                )
            });
            loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                if i >= n {
                    break;
                }
                if parity.is_some_and(|p| i % 2 != p) {
                    continue;
                }
                let buf = self.bufs.lock().unwrap().pop().unwrap_or_default();
                let bytes = encode_slice(&shared, input, &self.rects[i], i == 0, &mut sc, buf, None);
                res.push((i, bytes));
            }
            self.pool.lock().unwrap().push(sc);
        };
        let mut all: Vec<(usize, Vec<u8>)> = Vec::with_capacity(n);
        if workers == 1 {
            work(&mut all);
        } else {
            std::thread::scope(|s| {
                // this thread works too: one thread fewer to start
                let handles: Vec<_> = (1..workers)
                    .map(|_| {
                        s.spawn(|| {
                            let mut r = Vec::new();
                            work(&mut r);
                            r
                        })
                    })
                    .collect();
                work(&mut all);
                for h in handles {
                    all.extend(h.join().expect("an FFV1 slice worker panicked"));
                }
            });
        }
        all.sort_by_key(|(i, _)| *i);
        Ok(all)
    }

    /// Bytes the slices of the given parity make of `input` (trial encodes).
    fn trial_size(&self, input: &Input, parity: Option<usize>) -> Result<usize, Error> {
        let all = self.run(input, parity)?;
        let mut bufs = self.bufs.lock().unwrap();
        let mut total = 0;
        for (_, b) in all {
            total += b.len();
            bufs.push(b);
        }
        Ok(total)
    }
}
