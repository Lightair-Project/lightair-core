//! A windowed-sinc polyphase resampler with a ratio that can change every block: the engine's
//! drift correction (a ratio a few hundred parts per million from 1) and rate conversion
//! (44.1 kHz and 96 kHz devices and files into a 48 kHz mixer).

/// Taps on each side of the centre at a ratio of 1 or less (64 taps in all).
const HALF: usize = 32;
/// Phases of the kernel tabulated between two input samples; coefficients between two phases
/// are interpolated linearly.
const PHASES: usize = 256;
/// Kaiser window's β: about 85 dB of stop band.
const BETA: f64 = 8.6;
/// The pass band's edge as a fraction of the lower of the two rates' Nyquist frequencies: flat
/// to about 20 kHz at 48 kHz, nearly nothing above 24 kHz folds back.
const CUTOFF: f64 = 0.45;

/// The modified Bessel function of the first kind, order 0 (for the Kaiser window).
fn bessel_i0(x: f64) -> f64 {
    let (mut sum, mut term, q) = (1.0, 1.0, x * x / 4.0);
    for k in 1..64 {
        term *= q / (k * k) as f64;
        sum += term;
        if term < sum * 1e-17 {
            break;
        }
    }
    sum
}

/// Changes the rate of interleaved or planar audio by a ratio (input frames per output frame)
/// given with every block. Input is appended ([`Self::push_interleaved`], [`Self::push_planar`])
/// and output taken ([`Self::produce`]); history is kept between blocks. Real-time safe once
/// made: no allocation, no locks.
pub struct Resampler {
    channels: usize,
    /// Taps on each side of the centre.
    half: usize,
    /// `(PHASES + 1) × 2·half` coefficients: phase `p`'s are the kernel at `k − half + 1 − p/PHASES`.
    table: Box<[f32]>,
    /// One buffer per channel: history and what's waiting.
    buf: Vec<Box<[f32]>>,
    /// Frames in `buf`.
    len: usize,
    /// Where the next output frame's centre falls in `buf`, in input frames.
    pos: f64,
    /// The interpolated coefficients of one output frame.
    coef: Box<[f32]>,
    /// Input frames that didn't fit (the caller pushed more than it said it would).
    pub overflow: u64,
}

impl Resampler {
    /// A resampler for `channels` channels whose ratio stays near `nominal` (input frames per
    /// output frame: 1 for drift only, 44100/48000 for 44.1 kHz into 48 kHz), taking at most
    /// `max_push` frames between two [`Self::produce`] calls.
    pub fn new(channels: usize, nominal: f64, max_push: usize) -> Self {
        let channels = channels.max(1);
        // going down in rate, the kernel is widened so it cuts below the new Nyquist
        let stretch = nominal.max(1.0);
        let half = (HALF as f64 * stretch).ceil() as usize;
        let taps = 2 * half;
        let fc = CUTOFF / stretch; // cycles per input frame
        let mut table = vec![0f32; (PHASES + 1) * taps];
        let i0b = bessel_i0(BETA);
        for p in 0..=PHASES {
            let frac = p as f64 / PHASES as f64;
            let row = &mut table[p * taps..(p + 1) * taps];
            let mut sum = 0.0;
            let mut vals = vec![0f64; taps];
            for (k, v) in vals.iter_mut().enumerate() {
                let x = k as f64 - half as f64 + 1.0 - frac;
                let u = x / half as f64;
                let window = if u.abs() < 1.0 { bessel_i0(BETA * (1.0 - u * u).sqrt()) / i0b } else { 0.0 };
                let arg = 2.0 * fc * x;
                let sinc = if arg.abs() < 1e-12 {
                    1.0
                } else {
                    (std::f64::consts::PI * arg).sin() / (std::f64::consts::PI * arg)
                };
                *v = 2.0 * fc * sinc * window;
                sum += *v;
            }
            // every phase passes DC at exactly unity
            for (c, v) in row.iter_mut().zip(vals.iter()) {
                *c = (*v / sum) as f32;
            }
        }
        let cap = taps + 4 + (max_push as f64 + 2.0) as usize * 2;
        Self {
            channels,
            half,
            table: table.into_boxed_slice(),
            buf: (0..channels).map(|_| vec![0f32; cap].into_boxed_slice()).collect(),
            // starts with silence as history: the first output is centred on the first input frame
            len: half - 1,
            pos: (half - 1) as f64,
            coef: vec![0f32; taps].into_boxed_slice(),
            overflow: 0,
        }
    }

    pub fn channels(&self) -> usize {
        self.channels
    }

    /// The delay the filter adds, in input frames.
    pub fn delay(&self) -> usize {
        self.half
    }

    /// Input frames waiting, beyond the next output frame's centre (what a fill level counts).
    pub fn buffered(&self) -> f64 {
        (self.len as f64 - self.pos).max(0.0)
    }

    /// Forgets the history and what's waiting (after a gap).
    pub fn reset(&mut self) {
        for b in &mut self.buf {
            b[..self.half].fill(0.0);
        }
        self.len = self.half - 1;
        self.pos = (self.half - 1) as f64;
    }

    /// Input frames to push before [`Self::produce`] can make `frames` at `ratio`.
    pub fn needs(&self, frames: usize, ratio: f64) -> usize {
        if frames == 0 {
            return 0;
        }
        let last = self.pos + (frames - 1) as f64 * ratio;
        (last.floor() as usize + self.half + 1).saturating_sub(self.len)
    }

    /// Output frames [`Self::produce`] can make at `ratio` from what's been pushed.
    pub fn available(&self, ratio: f64) -> usize {
        let room = self.len as f64 - self.half as f64 - self.pos;
        if room <= 0.0 { 0 } else { (room / ratio).ceil() as usize }
    }

    fn room(&self) -> usize {
        self.buf[0].len() - self.len
    }

    /// Appends interleaved frames: `a` then `b` as one run (a ring's two halves; a frame may
    /// straddle them).
    pub fn push_interleaved(&mut self, a: &[f32], b: &[f32]) {
        let ch = self.channels;
        let frames = (a.len() + b.len()) / ch;
        let take = frames.min(self.room());
        self.overflow += (frames - take) as u64;
        let at = |i: usize| if i < a.len() { a[i] } else { b[i - a.len()] };
        for k in 0..take {
            for (c, buf) in self.buf.iter_mut().enumerate() {
                buf[self.len + k] = at(k * ch + c);
            }
        }
        self.len += take;
    }

    /// Appends planar frames (one slice a channel, the same length; missing channels repeat the
    /// last one given).
    pub fn push_planar(&mut self, planes: &[&[f32]]) {
        let Some(first) = planes.first() else { return };
        let frames = first.len();
        let take = frames.min(self.room());
        self.overflow += (frames - take) as u64;
        for (c, buf) in self.buf.iter_mut().enumerate() {
            let src = planes[c.min(planes.len() - 1)];
            buf[self.len..self.len + take].copy_from_slice(&src[..take]);
        }
        self.len += take;
    }

    /// Appends `frames` frames of silence.
    pub fn push_silence(&mut self, frames: usize) {
        let take = frames.min(self.room());
        for buf in self.buf.iter_mut() {
            buf[self.len..self.len + take].fill(0.0);
        }
        self.len += take;
    }

    /// The coefficients for an output frame centred `frac` after an input frame.
    fn coefficients(&mut self, frac: f64) {
        let taps = 2 * self.half;
        let p = frac * PHASES as f64;
        let i = (p as usize).min(PHASES - 1);
        let t = (p - i as f64) as f32;
        let (r0, r1) = (&self.table[i * taps..(i + 1) * taps], &self.table[(i + 1) * taps..(i + 2) * taps]);
        for ((c, a), b) in self.coef.iter_mut().zip(r0).zip(r1) {
            *c = a + (b - a) * t;
        }
    }

    /// Makes `frames` output frames at `ratio` (input frames per output frame), planar into
    /// `out` (one slice a channel, each at least `frames` long). Frames it hasn't the input for
    /// are silence. Returns the frames made from input.
    pub fn produce<B: AsMut<[f32]>>(&mut self, ratio: f64, out: &mut [B], frames: usize) -> usize {
        let made = frames.min(self.available(ratio));
        let taps = 2 * self.half;
        for k in 0..made {
            let n = self.pos.floor();
            self.coefficients(self.pos - n);
            let start = n as usize + 1 - self.half;
            for (c, o) in out.iter_mut().enumerate().take(self.channels) {
                let x = &self.buf[c][start..start + taps];
                let mut acc = 0f32;
                for (a, b) in x.iter().zip(self.coef.iter()) {
                    acc += a * b;
                }
                o.as_mut()[k] = acc;
            }
            self.pos += ratio;
        }
        for o in out.iter_mut() {
            o.as_mut()[made..frames].fill(0.0);
        }
        self.compact();
        made
    }

    /// [`Self::produce`] into interleaved `out` (`frames × channels` long).
    pub fn produce_interleaved(&mut self, ratio: f64, out: &mut [f32], frames: usize) -> usize {
        let ch = self.channels;
        let made = frames.min(self.available(ratio));
        let taps = 2 * self.half;
        for k in 0..made {
            let n = self.pos.floor();
            self.coefficients(self.pos - n);
            let start = n as usize + 1 - self.half;
            for c in 0..ch {
                let x = &self.buf[c][start..start + taps];
                let mut acc = 0f32;
                for (a, b) in x.iter().zip(self.coef.iter()) {
                    acc += a * b;
                }
                out[k * ch + c] = acc;
            }
            self.pos += ratio;
        }
        out[made * ch..frames * ch].fill(0.0);
        self.compact();
        made
    }

    /// Drops what no future output frame reaches.
    fn compact(&mut self) {
        let keep_from = (self.pos.floor() as usize + 1).saturating_sub(self.half).min(self.len);
        if keep_from == 0 {
            return;
        }
        for buf in self.buf.iter_mut() {
            buf.copy_within(keep_from..self.len, 0);
        }
        self.len -= keep_from;
        self.pos -= keep_from as f64;
    }
}
