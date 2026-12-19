//! Delay compensation: a strip's (or mix's) signal kept in a ring after its inserts, read back
//! by each path it feeds at that path's own delay, so every path into a sum arrives aligned
//! however much latency the effects on the other paths add.

/// A stereo history ring, written a block at a time. Real-time safe once built.
pub(crate) struct Line {
    l: Box<[f32]>,
    r: Box<[f32]>,
    /// Where the next frame goes.
    write: usize,
}

/// Frames a compensating delay crossfades over when it changes (no click, no pitch bend).
pub(crate) const FADE: usize = 480;

/// One path's delay from a [`Line`]: the delay heard now, and the one it's fading to.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Tap {
    from: usize,
    to: usize,
    done: usize,
}

impl Default for Tap {
    fn default() -> Self {
        Self { from: 0, to: 0, done: FADE }
    }
}

impl Tap {
    /// Settled at `delay` frames.
    pub fn at(delay: usize) -> Self {
        Self { from: delay, to: delay, done: FADE }
    }

    /// The delay it's at (or fading to).
    pub fn delay(&self) -> usize {
        self.to
    }

    /// Fades to `delay` frames (from wherever it is now).
    pub fn set(&mut self, delay: usize) {
        if delay == self.to {
            return;
        }
        if self.done >= FADE {
            self.from = self.to;
        }
        self.to = delay;
        self.done = 0;
    }

    /// No delay and none fading: the path reads the signal itself.
    pub fn idle(&self) -> bool {
        self.to == 0 && self.done >= FADE
    }

    /// Takes over another tap's state (a graph swap), fading to this one's delay.
    pub fn continue_from(&mut self, old: &Tap) {
        let to = self.to;
        *self = *old;
        self.set(to);
    }
}

impl Default for Line {
    fn default() -> Self {
        Self { l: Box::new([]), r: Box::new([]), write: 0 }
    }
}

impl Line {
    /// A ring holding `frames` (rounded up to a power of two), or none when `frames` is 0.
    pub fn new(frames: usize) -> Self {
        if frames == 0 {
            return Self::default();
        }
        let len = frames.next_power_of_two();
        Self { l: vec![0.0; len].into_boxed_slice(), r: vec![0.0; len].into_boxed_slice(), write: 0 }
    }

    /// The longest delay it can give a block of `n` frames.
    pub fn most(&self, n: usize) -> usize {
        self.l.len().saturating_sub(n + 1)
    }

    /// Takes over another line's history (a graph swap) when it's the same size.
    pub fn continue_from(&mut self, old: &mut Line) {
        if self.l.len() == old.l.len() && !self.l.is_empty() {
            std::mem::swap(&mut self.l, &mut old.l);
            std::mem::swap(&mut self.r, &mut old.r);
            self.write = old.write;
        }
    }

    /// Appends a block.
    pub fn push(&mut self, l: &[f32], r: &[f32]) {
        let len = self.l.len();
        if len == 0 {
            return;
        }
        let mask = len - 1;
        for i in 0..l.len() {
            self.l[(self.write + i) & mask] = l[i];
            self.r[(self.write + i) & mask] = r[i];
        }
        self.write = (self.write + l.len()) & mask;
    }

    /// The block just pushed (`n` frames), as `tap` delays it, into `out_l`/`out_r`.
    pub fn read(&self, tap: &mut Tap, n: usize, out_l: &mut [f32], out_r: &mut [f32]) {
        let len = self.l.len();
        if len == 0 {
            out_l[..n].fill(0.0);
            out_r[..n].fill(0.0);
            return;
        }
        let mask = len - 1;
        let most = self.most(n);
        let (from, to) = (tap.from.min(most), tap.to.min(most));
        // frame i of the block sits at write − n + i
        let base = self.write + len - n;
        for i in 0..n {
            let at = |d: usize| (base + i + len - d) & mask;
            if tap.done < FADE {
                let t = tap.done as f32 / FADE as f32;
                let (a, b) = (at(from), at(to));
                out_l[i] = self.l[a] * (1.0 - t) + self.l[b] * t;
                out_r[i] = self.r[a] * (1.0 - t) + self.r[b] * t;
                tap.done += 1;
                if tap.done >= FADE {
                    tap.from = tap.to;
                }
            } else {
                let b = at(to);
                out_l[i] = self.l[b];
                out_r[i] = self.r[b];
            }
        }
    }
}
