//! Keeping a device on another clock in step with the mixer's: its buffer's fill level is
//! measured every block and a PI controller nudges the resampling ratio, so the buffer holds
//! steady without a sample ever being dropped or added.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use super::Resampler;

/// When a source last pushed into its ring (system clock, ns; 0: never), stamped by the source
/// as it pushes, and, for a source that knows, when the last frame it pushed was captured. With
/// it the fill level is measured as if the source delivered continuously, not in bursts: a
/// source's callbacks beating against the mixer's blocks would otherwise move the measured level
/// slowly back and forth, and the sound's timing with it. With capture times the level is the
/// sound's age, and the input holds it at a set latency: the sound leaves the mixer a known time
/// after it was captured, lined up with the picture captured with it.
#[derive(Debug, Default)]
pub struct PushStamp {
    pushed: AtomicU64,
    /// When the frame after the last one pushed was captured (0: the source doesn't say).
    captured: AtomicU64,
}

impl PushStamp {
    pub fn shared() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// The source pushed just now (`now_ns`, system clock). Real-time safe.
    pub fn stamp(&self, now_ns: u64) {
        self.captured.store(0, Ordering::Relaxed);
        self.pushed.store(now_ns, Ordering::Release);
    }

    /// The source pushed just now (`now_ns`), sound whose end was captured at `captured_ns` (the
    /// same clock). Real-time safe.
    pub fn stamp_at(&self, now_ns: u64, captured_ns: u64) {
        self.captured.store(captured_ns, Ordering::Relaxed);
        self.pushed.store(now_ns, Ordering::Release);
    }

    pub fn last(&self) -> u64 {
        self.pushed.load(Ordering::Acquire)
    }

    /// When the end of the last push was captured (0: not said).
    pub fn captured(&self) -> u64 {
        self.captured.load(Ordering::Acquire)
    }
}

/// The furthest a ratio is nudged (±0.5 %, 5,000 ppm): far more than any two clocks differ.
pub const MOST_CORRECTION: f64 = 0.005;

/// A PI controller on a buffer's fill level, giving a ratio correction (`ratio = nominal ×
/// (1 + correction)`). The fill is smoothed first (devices deliver in bursts); the loop starts
/// wide (locks in seconds) and narrows to a slow one (a steady ratio, no audible wobble).
#[derive(Debug, Clone)]
pub struct DriftControl {
    /// The fill it holds (frames).
    target: f64,
    /// Seconds between updates.
    dt: f64,
    /// Frames a second the buffer is drained at (the loop's gain).
    rate: f64,
    smooth: Option<f64>,
    integral: f64,
    /// Seconds since it started (the loop narrows with time).
    age: f64,
}

/// The loop's natural frequency (rad/s): wide at first, narrowing to `NARROW` over `SETTLE` s.
const WIDE: f64 = 0.6;
const NARROW: f64 = 0.15;
const SETTLE: f64 = 10.0;
/// Damping.
const ZETA: f64 = 0.8;

impl DriftControl {
    /// Holds a buffer drained at `rate` frames a second at `target` frames, updated every
    /// `block` frames.
    pub fn new(target: f64, rate: f64, block: usize) -> Self {
        Self { target, dt: block as f64 / rate.max(1.0), rate: rate.max(1.0), smooth: None, integral: 0.0, age: 0.0 }
    }

    pub fn target(&self) -> f64 {
        self.target
    }

    /// Moves the fill level it holds (the loop follows smoothly).
    pub fn set_target(&mut self, target: f64) {
        self.target = target;
    }

    /// The smoothed fill (frames).
    pub fn level(&self) -> f64 {
        self.smooth.unwrap_or(self.target)
    }

    /// The correction it holds now (what the clocks differ by, once settled).
    pub fn correction(&self) -> f64 {
        self.integral
    }

    /// Starts over (after a gap), keeping what it learned of the clocks' difference.
    pub fn restart(&mut self) {
        self.smooth = None;
        self.age = 0.0;
    }

    /// Takes this block's fill level; returns the correction (positive: drain faster).
    pub fn update(&mut self, fill: f64) -> f64 {
        let w = NARROW + (WIDE - NARROW) * (-self.age / SETTLE * 3.0).exp().min(1.0);
        self.age += self.dt;
        // smoothing 5× faster than the loop
        let alpha = (self.dt * 5.0 * w).min(1.0);
        let s = match self.smooth {
            Some(s) => s + (fill - s) * alpha,
            None => fill,
        };
        self.smooth = Some(s);
        let e = s - self.target;
        let kp = 2.0 * ZETA * w / self.rate;
        let ki = w * w / self.rate;
        self.integral = (self.integral + ki * e * self.dt).clamp(-MOST_CORRECTION, MOST_CORRECTION);
        (kp * e + self.integral).clamp(-MOST_CORRECTION, MOST_CORRECTION)
    }
}

/// Room held beyond a burst and a block (frames): the resampler's reach and a callback
/// over a millisecond late.
const JITTER: f64 = 96.0;

/// What [`DriftInput::pull`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pulled {
    /// Nothing to play: buffering (starting, or after the source stopped).
    Waiting,
    /// A whole block.
    Played,
    /// Part of a block (the source ran short): the rest is silence.
    Short,
}

/// An input on another clock (a device, a capture, a decoder), read from its ring of
/// interleaved frames at the mixer's clock: resampled by a ratio the [`DriftControl`] keeps
/// the ring's fill level steady with. Real-time safe once made.
pub struct DriftInput {
    ring: rtrb::Consumer<f32>,
    stamp: Option<Arc<PushStamp>>,
    /// Input frames a nanosecond, nominally.
    per_ns: f64,
    channels: usize,
    resampler: Resampler,
    control: DriftControl,
    /// Input frames per output frame before correction (the rates' ratio).
    nominal: f64,
    /// The least fill it holds (frames), whatever the source's bursts.
    least: usize,
    block: usize,
    /// The biggest burst lately (frames arriving between two blocks), decaying.
    burst: f64,
    last_fill: usize,
    looked: bool,
    primed: bool,
    ratio: f64,
    /// The latency (frames of input) held for a source that stamps capture times.
    timed: f64,
    /// How long such a source's sound takes to arrive after it's captured (frames, smoothed).
    lag: f64,
    /// Blocks played short (the source fell behind), and times it fell so far behind or ahead
    /// that it started over (never in steady state).
    pub shortfalls: u64,
    pub resyncs: u64,
}

impl DriftInput {
    /// For a source that stamps capture times ([`PushStamp::stamp_at`]): holds its sound
    /// `frames` (of input) after it was captured, or as close as its bursts allow.
    pub fn timed(mut self, frames: usize) -> Self {
        self.timed = frames as f64;
        self
    }

    /// Reads `channels`-channel frames from `ring` at `nominal` input frames per output frame
    /// (1: the same nominal rate), `block` frames at a time at `rate`, holding at least `least`
    /// frames buffered.
    /// `stamp`: where the source stamps its pushes ([`PushStamp`]), if it does.
    pub fn new(
        ring: rtrb::Consumer<f32>,
        stamp: Option<Arc<PushStamp>>,
        channels: usize,
        nominal: f64,
        rate: u32,
        block: usize,
        least: usize,
    ) -> Self {
        let channels = channels.max(1);
        let max_push = (crate::MAX_BLOCK as f64 * nominal * (1.0 + MOST_CORRECTION)).ceil() as usize + 8;
        let target = (least.max(block * 2)) as f64;
        Self {
            ring,
            stamp,
            per_ns: rate as f64 * nominal / 1e9,
            channels,
            resampler: Resampler::new(channels, nominal, max_push),
            control: DriftControl::new(target, rate as f64 * nominal, block),
            nominal,
            least,
            block,
            burst: 0.0,
            last_fill: 0,
            looked: false,
            primed: false,
            ratio: nominal,
            timed: 0.0,
            lag: 0.0,
            shortfalls: 0,
            resyncs: 0,
        }
    }

    pub fn channels(&self) -> usize {
        self.channels
    }

    /// The ratio last used (input frames per output frame).
    pub fn ratio(&self) -> f64 {
        self.ratio
    }

    /// The clocks' difference it has settled on (parts of 1: 0.0005 is 500 ppm fast).
    pub fn drift(&self) -> f64 {
        self.control.correction()
    }

    /// The fill level it holds (frames of input).
    pub fn target(&self) -> f64 {
        self.control.target()
    }

    /// The smoothed fill level (frames of input).
    pub fn level(&self) -> f64 {
        self.control.level()
    }

    /// Frames of input waiting: in the ring and in the resampler.
    fn fill(&self) -> usize {
        self.ring.slots() / self.channels + self.resampler.buffered() as usize
    }

    /// The fill as if the source delivered continuously: what's waiting, and what it has
    /// captured since its last push (at most a burst).
    fn level_now(&self, now_ns: u64) -> f64 {
        let waiting = self.fill() as f64;
        let Some(stamp) = &self.stamp else { return waiting };
        let (last, captured) = (stamp.last(), stamp.captured());
        if captured > 0 && self.timed > 0.0 {
            // the sound's age: what's waiting, and what's been captured since the last push
            let since = now_ns.saturating_sub(captured) as f64 * self.per_ns;
            return waiting + since.min(self.burst + self.lag + self.block as f64);
        }
        if last == 0 {
            return waiting;
        }
        let since = now_ns.saturating_sub(last) as f64 * self.per_ns;
        waiting + since.min(self.burst)
    }

    /// Whether the source stamps capture times (and this input holds a latency).
    fn is_timed(&self) -> bool {
        self.timed > 0.0 && self.stamp.as_ref().is_some_and(|s| s.captured() > 0)
    }

    /// One block of `frames` into `out` (one buffer a channel, at least `frames` long), at
    /// system time `now_ns` (what [`PushStamp`]s are compared with).
    pub fn pull<B: AsMut<[f32]>>(&mut self, out: &mut [B], frames: usize, now_ns: u64) -> Pulled {
        let avail = self.ring.slots() / self.channels;
        let fill = avail + self.resampler.buffered() as usize;
        // the source's bursts: the fill held covers the biggest one lately and a block
        // (learned while buffering too, so it starts with the right fill; not the first
        // look, which sees whatever piled up before)
        if self.looked {
            let arrived = fill.saturating_sub(self.last_fill);
            self.burst = (self.burst * 0.9995).max(arrived as f64);
        }
        self.looked = true;
        let block_in = self.block as f64 * self.nominal;
        let mut target = (self.least.max(self.block * 2) as f64).max(self.burst + block_in * 1.25 + JITTER);
        if self.is_timed()
            && let Some(stamp) = &self.stamp
        {
            // a timed source: its set latency, unless its bursts and lag need more
            let lag = stamp.last().saturating_sub(stamp.captured()) as f64 * self.per_ns;
            self.lag += (lag - self.lag) * 0.05;
            target = self.timed.max(target + self.lag);
        }
        if (target - self.control.target()).abs() > 1.0 {
            self.control.set_target(target);
        }
        if !self.primed {
            if self.level_now(now_ns) < self.control.target() {
                self.last_fill = fill;
                return Pulled::Waiting;
            }
            self.primed = true;
            self.control.restart();
        }
        // far ahead (the source delivered a backlog at once): back to the target
        let most = self.control.target() * 4.0 + self.block as f64 * 8.0 + 4_096.0;
        if fill as f64 > most {
            let drop = (fill as f64 - self.control.target()) as usize;
            let drop = drop.min(avail) * self.channels;
            if let Ok(c) = self.ring.read_chunk(drop) {
                c.commit_all();
            }
            self.resyncs += 1;
            self.control.restart();
        }
        let correction = self.control.update(self.level_now(now_ns));
        self.ratio = self.nominal * (1.0 + correction);
        // what the resampler needs for this block, from the ring
        let need = self.resampler.needs(frames, self.ratio);
        let have = self.ring.slots() / self.channels;
        let take = need.min(have);
        if take > 0
            && let Ok(chunk) = self.ring.read_chunk(take * self.channels)
        {
            let (a, b) = chunk.as_slices();
            self.resampler.push_interleaved(a, b);
            chunk.commit_all();
        }
        let made = self.resampler.produce(self.ratio, out, frames);
        self.last_fill = self.fill();
        if made == frames {
            return Pulled::Played;
        }
        // ran dry: the source stopped (buffer up again when it's back) or fell behind
        self.shortfalls += 1;
        if made == 0 {
            self.primed = false;
            self.resampler.reset();
            self.resyncs += 1;
        }
        Pulled::Short
    }
}

/// The mixer's sound played on a device on another clock: each block is resampled into the
/// device's ring by a ratio the [`DriftControl`] keeps the ring's fill level steady with.
pub struct DriftOutput {
    resampler: Resampler,
    control: DriftControl,
    scratch: Box<[f32]>,
    ratio: f64,
    /// Blocks the ring had no room for (the device stopped taking sound).
    pub overruns: u64,
}

impl DriftOutput {
    /// Stereo blocks of `block` frames at `rate`, kept `target` frames ahead of the device.
    pub fn new(rate: u32, block: usize, target: usize) -> Self {
        let max = crate::MAX_BLOCK * 2 + 64;
        Self {
            resampler: Resampler::new(2, 1.0, max),
            control: DriftControl::new(target as f64, rate as f64, block),
            scratch: vec![0f32; max * 2].into_boxed_slice(),
            ratio: 1.0,
            overruns: 0,
        }
    }

    pub fn ratio(&self) -> f64 {
        self.ratio
    }

    /// One block (silence when `None`) into `ring` (stereo, interleaved), whose device has
    /// `fill` frames still to play.
    pub fn push(&mut self, block: Option<(&[f32], &[f32])>, frames: usize, ring: &mut rtrb::Producer<f32>) {
        match block {
            Some((l, r)) => self.resampler.push_planar(&[&l[..frames], &r[..frames]]),
            None => self.resampler.push_silence(frames),
        }
        let fill = (ring.buffer().capacity() - ring.slots()) / 2;
        // fill above the target: play more slowly than it arrives (more input per output)
        let correction = self.control.update(fill as f64 + self.resampler.buffered());
        self.ratio = 1.0 + correction;
        let n = self.resampler.available(self.ratio).min(self.scratch.len() / 2);
        let made = self.resampler.produce_interleaved(self.ratio, &mut self.scratch, n);
        let samples = &self.scratch[..made * 2];
        if ring.slots() < samples.len() {
            self.overruns += 1;
            return;
        }
        if let Ok(mut chunk) = ring.write_chunk_uninit(samples.len()) {
            let (a, b) = chunk.as_mut_slices();
            for (dst, src) in a.iter_mut().chain(b.iter_mut()).zip(samples) {
                dst.write(*src);
            }
            // SAFETY: every slot of the chunk was written just above
            unsafe { chunk.commit_all() };
        }
    }
}
