//! Time in a track's own units: a [`Timebase`] (a fraction of a second per tick) and integer
//! timestamps in it. Conversions round to the nearest tick in integer arithmetic, never through
//! floats, so a timestamp converted there and back lands where it started whenever the
//! timebases allow it.

/// Seconds per tick, as a fraction: `num / den` (an MP4 track's `1 / timescale`, Matroska's
/// `TimestampScale / 1e9`, 90 kHz in MPEG-TS, `1 / rate` for audio).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Timebase {
    pub num: u32,
    pub den: u32,
}

impl Timebase {
    /// Nanoseconds: the engine's clock.
    pub const NANOS: Timebase = Timebase { num: 1, den: 1_000_000_000 };
    /// Milliseconds: the Editor's `Backend` API.
    pub const MILLIS: Timebase = Timebase { num: 1, den: 1_000 };
    /// MPEG-TS's 90 kHz.
    pub const MPEG: Timebase = Timebase { num: 1, den: 90_000 };

    /// `num / den` seconds per tick; a zero is taken as 1.
    pub const fn new(num: u32, den: u32) -> Timebase {
        Timebase { num: if num == 0 { 1 } else { num }, den: if den == 0 { 1 } else { den } }
    }

    /// `1 / rate`: one tick per sample, or per unit of an MP4 timescale.
    pub const fn per_second(rate: u32) -> Timebase {
        Timebase::new(1, rate)
    }

    /// `ts` ticks of this timebase in `to`'s ticks, rounded to the nearest (halves away from zero).
    pub fn rescale(self, ts: i64, to: Timebase) -> i64 {
        if self == to {
            return ts;
        }
        let n = ts as i128 * self.num as i128 * to.den as i128;
        let d = self.den as i128 * to.num as i128;
        let q = if n >= 0 { (n + d / 2) / d } else { -((-n + d / 2) / d) };
        q.clamp(i64::MIN as i128, i64::MAX as i128) as i64
    }

    /// `ts` ticks of this timebase in `to`'s ticks, rounded down (towards minus infinity): the
    /// tick a time falls in.
    pub fn rescale_floor(self, ts: i64, to: Timebase) -> i64 {
        let n = ts as i128 * self.num as i128 * to.den as i128;
        let d = self.den as i128 * to.num as i128;
        n.div_euclid(d).clamp(i64::MIN as i128, i64::MAX as i128) as i64
    }

    pub fn to_ns(self, ts: i64) -> i64 {
        self.rescale(ts, Timebase::NANOS)
    }

    pub fn from_ns(self, ns: i64) -> i64 {
        Timebase::NANOS.rescale(ns, self)
    }

    pub fn to_ms(self, ts: i64) -> i64 {
        self.rescale(ts, Timebase::MILLIS)
    }

    pub fn from_ms(self, ms: i64) -> i64 {
        Timebase::MILLIS.rescale(ms, self)
    }

    /// Seconds, for display and statistics only (never for timing decisions).
    pub fn seconds(self, ts: i64) -> f64 {
        ts as f64 * self.num as f64 / self.den as f64
    }
}

/// A rational number (a frame rate, a pixel aspect ratio).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Rational {
    pub num: u32,
    pub den: u32,
}

impl Rational {
    pub const fn new(num: u32, den: u32) -> Rational {
        Rational { num, den }
    }

    pub fn as_f64(self) -> f64 {
        if self.den == 0 { 0.0 } else { self.num as f64 / self.den as f64 }
    }
}
