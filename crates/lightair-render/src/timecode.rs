//! Frame time: a canvas's frame rate as an exact fraction ([`Rate`]: 30000/1001 for 29.97), its
//! frames on the timeline, and timecode (`HH:MM:SS:FF`, drop frame `HH:MM:SS;FF`).
//!
//! The timeline counts whole milliseconds (a clip's `start_ms`, the playhead), and frames sit
//! on it by one rule, never by adding a rounded frame length step after step (which drifts at
//! 23.976, 29.97 and 59.94): frame `n` starts at `ceil(n × 1000 × den / num)` ms, the first
//! millisecond inside it. A frame lasts more than a millisecond at any rate up to 1000 fps, so
//! every frame has its own millisecond and every millisecond lies in exactly one frame: an
//! integer time names a frame exactly, frame `n` of an hour at 29.97 is where it should be, and
//! a step of one frame always moves. The player, the export and the edits all use this grid.

use serde::{Deserialize, Serialize};

/// A frame rate as frames per `den` seconds: `num / den` frames a second.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Rate {
    pub num: u32,
    pub den: u32,
}

fn gcd(a: u64, b: u64) -> u64 {
    if b == 0 { a } else { gcd(b, a % b) }
}

impl Rate {
    /// `num / den` frames a second, reduced (never zero).
    pub fn new(num: u32, den: u32) -> Rate {
        let (num, den) = (num.max(1) as u64, den.max(1) as u64);
        let g = gcd(num, den).max(1);
        Rate { num: (num / g) as u32, den: (den / g) as u32 }
    }

    /// The exact rate a frames-per-second number stands for: a whole number as it is, the
    /// broadcast rates (23.976, 29.97, 59.94, n × 1000/1001 in general, however they were
    /// written) as n000/1001, anything else to a thousandth of a frame.
    pub fn of_fps(fps: f64) -> Rate {
        let fps = if fps.is_finite() { fps.clamp(0.001, 1000.0) } else { 30.0 };
        if (fps - fps.round()).abs() < 1e-6 {
            return Rate::new(fps.round() as u32, 1);
        }
        let ntsc = fps * 1.001;
        if ntsc >= 1.0 && (ntsc - ntsc.round()).abs() < 0.002 {
            return Rate::new(ntsc.round() as u32 * 1000, 1001);
        }
        Rate::new((fps * 1000.0).round() as u32, 1000)
    }

    /// Frames a second, as a number (for what needs one: decoders, labels).
    pub fn fps(self) -> f64 {
        self.num as f64 / self.den as f64
    }

    /// The whole number of frames a timecode second counts (30 at 29.97, 24 at 23.976).
    pub fn nominal(self) -> u32 {
        ((self.num as f64 / self.den as f64).round() as u32).max(1)
    }

    /// Whether timecode can drop frame numbers at this rate (29.97, 59.94: n × 30 000/1001).
    pub fn can_drop(self) -> bool {
        self.den == 1001 && self.nominal().is_multiple_of(30)
    }

    /// The frame showing at `ms`: the one it falls in, `floor(ms × num / (1000 × den))`.
    pub fn frame_at(self, ms: u64) -> u64 {
        (ms as u128 * self.num as u128 / (1000 * self.den as u128)) as u64
    }

    /// The frame nearest `ms` (a time a millisecond off a frame's start still names it).
    pub fn nearest_frame(self, ms: u64) -> u64 {
        let d = 1000 * self.den as u128;
        ((ms as u128 * self.num as u128 * 2 + d) / (2 * d)) as u64
    }

    /// Where frame `frame` starts on the timeline: `ceil(frame × 1000 × den / num)` ms.
    pub fn start_of(self, frame: u64) -> u64 {
        let n = frame as u128 * 1000 * self.den as u128;
        n.div_ceil(self.num as u128) as u64
    }

    /// The first frame at or after `ms`.
    pub fn frame_from(self, ms: u64) -> u64 {
        let f = self.frame_at(ms);
        if self.start_of(f) < ms { f + 1 } else { f }
    }

    /// `ms` moved to the nearest frame's start.
    pub fn snap(self, ms: u64) -> u64 {
        self.start_of(self.nearest_frame(ms))
    }

    /// The start of the frame `ms` falls in.
    pub fn floor(self, ms: u64) -> u64 {
        self.start_of(self.frame_at(ms))
    }

    /// `frames` frames on from the frame at `ms` (back when negative; never before 0).
    pub fn step(self, ms: u64, frames: i64) -> u64 {
        let f = self.nearest_frame(ms) as i64 + frames;
        self.start_of(f.max(0) as u64)
    }

    /// The length of `frames` frames from frame `from` (ms; exact on the grid).
    pub fn span(self, from: u64, frames: u64) -> u64 {
        self.start_of(from + frames) - self.start_of(from)
    }

    /// How many frames `ms` holds (to the nearest).
    pub fn frames_in(self, ms: u64) -> u64 {
        self.nearest_frame(ms)
    }

    /// "29.97", "23.976", "25": the rate as people name it.
    pub fn label(self) -> String {
        match (self.num, self.den) {
            (24000, 1001) => "23.976".into(),
            (30000, 1001) => "29.97".into(),
            (60000, 1001) => "59.94".into(),
            (120000, 1001) => "119.88".into(),
            (n, 1) => n.to_string(),
            _ => {
                let s = format!("{:.3}", self.fps());
                s.trim_end_matches('0').trim_end_matches('.').to_string()
            }
        }
    }

    /// Frame `frame` as timecode: `HH:MM:SS:FF`, or `HH:MM:SS;FF` with frame numbers dropped
    /// (two a minute at 29.97, four at 59.94, but not in every tenth minute) so the timecode
    /// keeps to the clock. `drop` is ignored where the rate can't drop.
    pub fn timecode_of(self, frame: u64, drop: bool) -> String {
        let fps = self.nominal() as u64;
        let drop = drop && self.can_drop();
        let mut n = frame;
        if drop {
            let d = fps / 15; // 2 at 29.97, 4 at 59.94
            let per_min = fps * 60 - d;
            let per_ten = fps * 600 - d * 9;
            let (tens, rem) = (n / per_ten, n % per_ten);
            n += d * 9 * tens;
            if rem > d {
                n += d * ((rem - d) / per_min);
            }
        }
        let (ff, s) = (n % fps, n / fps);
        format!("{:02}:{:02}:{:02}{}{:02}", s / 3600, (s / 60) % 60, s % 60, if drop { ';' } else { ':' }, ff)
    }

    /// The timecode of the frame at (or a millisecond off) `ms`.
    pub fn timecode(self, ms: u64, drop: bool) -> String {
        self.timecode_of(self.nearest_frame(ms), drop)
    }

    /// Timecode typed back to a frame: `HH:MM:SS:FF` (or `;`), fewer parts reading from the
    /// right (`SS:FF`, `MM:SS:FF`), or a frame count alone.
    pub fn parse_timecode(self, s: &str, drop: bool) -> Option<u64> {
        let parts: Vec<u64> =
            s.trim().split([':', ';', '.']).map(|p| p.trim().parse::<u64>().ok()).collect::<Option<_>>()?;
        if parts.is_empty() || parts.len() > 4 {
            return None;
        }
        let fps = self.nominal() as u64;
        let mut it = parts.iter().rev();
        let ff = *it.next()?;
        let ss = it.next().copied().unwrap_or(0);
        let mm = it.next().copied().unwrap_or(0);
        let hh = it.next().copied().unwrap_or(0);
        if parts.len() == 1 {
            return Some(ff);
        }
        let minutes = hh * 60 + mm;
        let mut n = ((minutes * 60) + ss) * fps + ff;
        if drop && self.can_drop() {
            let d = fps / 15;
            n -= d * (minutes - minutes / 10);
        }
        Some(n)
    }
}

impl Default for Rate {
    fn default() -> Rate {
        Rate::new(30, 1)
    }
}

impl std::fmt::Display for Rate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.label())
    }
}

/// The rates the Editor offers, in order, with whether timecode drops frames: 29.97 twice
/// (drop and non-drop).
pub const OFFERED: [(Rate, bool); 8] = [
    (Rate { num: 24000, den: 1001 }, false),
    (Rate { num: 24, den: 1 }, false),
    (Rate { num: 25, den: 1 }, false),
    (Rate { num: 30000, den: 1001 }, true),
    (Rate { num: 30000, den: 1001 }, false),
    (Rate { num: 30, den: 1 }, false),
    (Rate { num: 60000, den: 1001 }, true),
    (Rate { num: 60, den: 1 }, false),
];
