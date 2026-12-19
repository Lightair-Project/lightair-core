//! The mixer's frames against the system clock: when the mixer runs on an audio device's clock,
//! which system time each mixed frame belongs to, so recordings and streams (timed by the
//! system clock, like the picture) can be kept to it.

/// A delay-locked loop from mixed frames to system time (ns). Observations (a frame and when
/// it was heard) correct its phase and rate gently: callback jitter averages out, a real
/// difference between the clocks is followed.
#[derive(Debug, Clone)]
pub struct FrameClock {
    rate: f64,
    nominal_ns: f64,
    ns_per_frame: f64,
    /// Frames advanced so far, and the system time of the next one.
    frame: u64,
    t: f64,
}

/// The loop's bandwidth (Hz): slow enough to average callback jitter, fast enough to lock in
/// tens of seconds.
const BANDWIDTH: f64 = 0.05;
/// An error past this (ns) is a jump (a stall, the device changed): taken at once.
const JUMP_NS: f64 = 50e6;

impl FrameClock {
    /// Frames at `rate` a second, the next one at system time `start_ns`.
    pub fn new(rate: u32, start_ns: f64) -> Self {
        let nominal_ns = 1e9 / rate.max(1) as f64;
        Self { rate: rate.max(1) as f64, nominal_ns, ns_per_frame: nominal_ns, frame: 0, t: start_ns }
    }

    /// Frames advanced so far.
    pub fn frames(&self) -> u64 {
        self.frame
    }

    /// The system time of the next frame.
    pub fn next_ns(&self) -> f64 {
        self.t
    }

    /// Nanoseconds a frame lasts by the system clock now.
    pub fn ns_per_frame(&self) -> f64 {
        self.ns_per_frame
    }

    /// How much faster than nominal the frames run by the system clock (parts of 1).
    pub fn drift(&self) -> f64 {
        self.nominal_ns / self.ns_per_frame - 1.0
    }

    /// Advances by `frames`: the system times of the block's first frame and of the next.
    pub fn advance(&mut self, frames: usize) -> (f64, f64) {
        let start = self.t;
        self.t += frames as f64 * self.ns_per_frame;
        self.frame += frames as u64;
        (start, self.t)
    }

    /// Frame `frame` belongs at system time `ns`; `interval` seconds since the last
    /// observation.
    pub fn observe(&mut self, frame: u64, ns: f64, interval: f64) {
        let predicted = self.t + (frame as f64 - self.frame as f64) * self.ns_per_frame;
        let err = ns - predicted;
        if err.abs() > JUMP_NS {
            self.t += err;
            return;
        }
        let w = 2.0 * std::f64::consts::PI * BANDWIDTH * interval.clamp(1e-4, 0.5);
        self.t += std::f64::consts::SQRT_2 * w * err;
        let per = (interval * self.rate).max(1.0);
        self.ns_per_frame = (self.ns_per_frame + w * w * err / per)
            .clamp(self.nominal_ns * (1.0 - super::MOST_CORRECTION), self.nominal_ns * (1.0 + super::MOST_CORRECTION));
    }

    /// The next frame's time set outright (the mixer stalled, or its clock changed).
    pub fn jump(&mut self, ns: f64) {
        self.t = ns;
    }

    /// Back to the nominal rate (no device clock to follow).
    pub fn nominal(&mut self) {
        self.ns_per_frame = self.nominal_ns;
    }
}
