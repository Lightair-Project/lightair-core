//! A stereo delay that lines a signal up with slower ones (an output waiting for the slowest
//! path through the mixer's effects). A change of delay crossfades (no click, no pitch bend).

/// Frames a change of delay crossfades over.
const FADE: usize = 480;

/// A stereo delay, processed in place a block at a time. Real-time safe once made.
pub struct Delay {
    l: Box<[f32]>,
    r: Box<[f32]>,
    write: usize,
    /// The delay heard, the one faded to, and how far the fade is.
    from: usize,
    to: usize,
    done: usize,
}

impl Delay {
    /// A delay of up to `most` frames for blocks of up to `block` frames.
    pub fn new(most: usize, block: usize) -> Self {
        let len = (most + block + 1).next_power_of_two();
        Self {
            l: vec![0.0; len].into_boxed_slice(),
            r: vec![0.0; len].into_boxed_slice(),
            write: 0,
            from: 0,
            to: 0,
            done: FADE,
        }
    }

    /// The longest delay it gives blocks of `n` frames.
    pub fn most(&self, n: usize) -> usize {
        self.l.len().saturating_sub(n + 1)
    }

    /// Delays `l` and `r` (the same length) by `delay` frames (at most [`Self::most`]), fading
    /// from the last delay when it changed.
    pub fn process(&mut self, l: &mut [f32], r: &mut [f32], delay: usize) {
        let n = l.len().min(r.len());
        let delay = delay.min(self.most(n));
        if delay != self.to {
            if self.done >= FADE {
                self.from = self.to;
            }
            self.to = delay;
            self.done = 0;
        }
        let len = self.l.len();
        let mask = len - 1;
        for i in 0..n {
            self.l[(self.write + i) & mask] = l[i];
            self.r[(self.write + i) & mask] = r[i];
        }
        if self.to == 0 && self.done >= FADE {
            self.write = (self.write + n) & mask;
            return;
        }
        for i in 0..n {
            let at = |d: usize| (self.write + i + len - d) & mask;
            if self.done < FADE {
                let t = self.done as f32 / FADE as f32;
                let (a, b) = (at(self.from), at(self.to));
                l[i] = self.l[a] * (1.0 - t) + self.l[b] * t;
                r[i] = self.r[a] * (1.0 - t) + self.r[b] * t;
                self.done += 1;
                if self.done >= FADE {
                    self.from = self.to;
                }
            } else {
                let b = at(self.to);
                l[i] = self.l[b];
                r[i] = self.r[b];
            }
        }
        self.write = (self.write + n) & mask;
    }
}
