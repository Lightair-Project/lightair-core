//! Changing a sound's rate: a long band-limited sinc filter for sound that's kept (exports,
//! speech input), a shorter one for sound that's only heard (the player on an output at another
//! rate). Interleaved f32 in, interleaved f32 out, the filter's delay taken off so
//! the output lines up with the input to the sample.

use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Async, FixedAsync, Resampler, SincInterpolationParameters, SincInterpolationType, WindowFunction};

/// Frames the resampler takes at a time.
const CHUNK: usize = 1024;

/// How a rate is changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quality {
    /// For what's kept: a 256-tap windowed sinc (Blackman-Harris squared), cubic between its
    /// 256 phases. Aliasing and distortion well under what 24-bit output can hold.
    Best,
    /// For what's heard live: a 128-tap sinc, straight between its 128 phases (a sixth of the
    /// work; it rolls off over the top 4 kHz).
    Fast,
}

/// A stream's rate changed, piece after piece.
pub struct Resample {
    inner: Option<Async<f32>>,
    channels: usize,
    /// Input waiting for a whole chunk.
    pending: Vec<f32>,
    scratch: Vec<f32>,
    /// Output frames still to drop: the filter's delay.
    skip: usize,
    /// Output frames given so far.
    made: u64,
}

impl Resample {
    /// From `from` to `to` samples a second, `channels` interleaved. The same rate passes the
    /// sound through untouched.
    pub fn new(from: u32, to: u32, channels: usize, quality: Quality) -> Resample {
        let channels = channels.max(1);
        let ratio = to as f64 / from.max(1) as f64;
        let inner = (from != to)
            .then(|| match quality {
                Quality::Best => {
                    let p = SincInterpolationParameters::new(256, WindowFunction::BlackmanHarris2)
                        .oversampling_factor(256)
                        .interpolation(SincInterpolationType::Cubic);
                    Async::<f32>::new_sinc(ratio, 1.0, &p, CHUNK, channels, FixedAsync::Input)
                }
                Quality::Fast => {
                    let p = SincInterpolationParameters::new(128, WindowFunction::BlackmanHarris2)
                        .oversampling_factor(128)
                        .interpolation(SincInterpolationType::Linear);
                    Async::<f32>::new_sinc(ratio, 1.0, &p, CHUNK, channels, FixedAsync::Input)
                }
            })
            .and_then(|r| r.map_err(|e| tracing::warn!("resampler: {e}")).ok());
        // The filter delays the sound by its half length less one output frame, a fraction of a
        // frame at most rates. Some zero frames put in front of the input (each worth `ratio`
        // output frames) make that delay a whole number of output frames, and those are dropped.
        let taps = match quality {
            Quality::Best => 256.0,
            Quality::Fast => 128.0,
        };
        let delay = taps * ratio / 2.0 - 1.0;
        let (lead, skip) = if inner.is_some() { Self::lead_and_skip(delay, ratio) } else { (0, 0) };
        let scratch = vec![0.0; inner.as_ref().map_or(0, |r| r.output_frames_max()) * channels];
        let pending = vec![0.0; lead * channels];
        Resample { inner, channels, pending, scratch, skip, made: 0 }
    }

    /// Zero input frames to put in front, and output frames to drop after, that leave the least
    /// of the delay `delay` (output frames) over: the delay plus the lead's worth is a whole
    /// number of output frames, or as near as a lead up to a few thousand frames gets.
    fn lead_and_skip(delay: f64, ratio: f64) -> (usize, usize) {
        let mut best = (0usize, f64::MAX);
        for lead in 0..4096usize {
            let total = delay + lead as f64 * ratio;
            let off = (total - total.round()).abs();
            if off < best.1 - 1e-9 {
                best = (lead, off);
            }
            if off < 1e-4 {
                break;
            }
        }
        (best.0, (delay + best.0 as f64 * ratio).round().max(0.0) as usize)
    }

    /// Output frames given so far.
    pub fn made(&self) -> u64 {
        self.made
    }

    /// Takes `input` and adds to `out` what can be made from everything taken so far.
    pub fn push(&mut self, input: &[f32], out: &mut Vec<f32>) {
        let c = self.channels;
        let Some(r) = self.inner.as_mut() else {
            out.extend_from_slice(input);
            self.made += (input.len() / c) as u64;
            return;
        };
        self.pending.extend_from_slice(input);
        let mut used = 0;
        while self.pending.len() - used >= r.input_frames_next() * c {
            let need = r.input_frames_next();
            let Ok(a) = InterleavedSlice::new(&self.pending[used..used + need * c], c, need) else { break };
            let cap = self.scratch.len() / c;
            let Ok(mut b) = InterleavedSlice::new_mut(&mut self.scratch, c, cap) else { break };
            let Ok((took, gave)) = r.process_into_buffer(&a, &mut b, None) else { break };
            used += took * c;
            let drop = self.skip.min(gave);
            self.skip -= drop;
            out.extend_from_slice(&self.scratch[drop * c..gave * c]);
            self.made += (gave - drop) as u64;
            if took == 0 {
                break;
            }
        }
        self.pending.drain(..used);
    }
}

/// `input` (interleaved, `channels`) from `from` to `to` samples a second in one go, exactly
/// as long as it lasts at the new rate.
pub fn resample(input: &[f32], from: u32, to: u32, channels: usize, quality: Quality) -> Vec<f32> {
    let channels = channels.max(1);
    let frames = (input.len() / channels) as u64;
    let want = (frames * to as u64 + from as u64 / 2) / from.max(1) as u64;
    let mut r = Resample::new(from, to, channels, quality);
    let mut out = Vec::with_capacity(want as usize * channels);
    r.push(input, &mut out);
    // silence after it, through the filter's delay
    let zeros = vec![0f32; CHUNK * channels];
    let mut stuck = 0;
    while r.made() < want && stuck < 64 {
        let before = r.made();
        r.push(&zeros, &mut out);
        stuck = if r.made() == before { stuck + 1 } else { 0 };
    }
    out.resize(want as usize * channels, 0.0);
    out
}
