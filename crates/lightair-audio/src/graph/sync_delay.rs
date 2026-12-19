//! A track's sync offset: its sound delayed by a whole number of frames, read from a ring.

use crate::MAX_BLOCK;

/// Stereo delay line. A change of delay crossfades from the old tap to the new one over
/// `fade` frames (no click, no pitch bend). Real-time safe once built.
pub(super) struct SyncDelay {
    l: Box<[f32]>,
    r: Box<[f32]>,
    write: usize,
    /// The delay (frames) heard now, and the one being faded to.
    from: usize,
    to: usize,
    /// Frames of the crossfade done, out of `fade`; `fade` when settled on `to`.
    done: usize,
    fade: usize,
}

impl SyncDelay {
    /// `max_frames`: the longest delay; `fade`: crossfade length in frames.
    pub fn new(max_frames: usize, fade: usize, delay: usize) -> Self {
        let len = max_frames + MAX_BLOCK + 1;
        let d = delay.min(max_frames);
        Self {
            l: vec![0.0; len].into_boxed_slice(),
            r: vec![0.0; len].into_boxed_slice(),
            write: 0,
            from: d,
            to: d,
            done: fade.max(1),
            fade: fade.max(1),
        }
    }

    /// Takes over another line's history and fade state (after a graph swap).
    pub fn continue_from(&mut self, old: &mut SyncDelay) {
        if self.l.len() == old.l.len() {
            std::mem::swap(&mut self.l, &mut old.l);
            std::mem::swap(&mut self.r, &mut old.r);
            self.write = old.write;
            let target = self.to;
            self.from = old.to;
            self.to = target;
            self.done = if self.from == self.to { self.fade } else { 0 };
        }
    }

    pub fn process(&mut self, l: &mut [f32], r: &mut [f32]) {
        let len = self.l.len();
        if self.from == 0 && self.to == 0 && self.done >= self.fade {
            for i in 0..l.len() {
                self.l[self.write] = l[i];
                self.r[self.write] = r[i];
                self.write = (self.write + 1) % len;
            }
            return;
        }
        for i in 0..l.len() {
            self.l[self.write] = l[i];
            self.r[self.write] = r[i];
            let tap = |d: usize| (self.write + len - d) % len;
            let (a, b) = (tap(self.from), tap(self.to));
            if self.done < self.fade {
                let t = self.done as f32 / self.fade as f32;
                l[i] = self.l[a] * (1.0 - t) + self.l[b] * t;
                r[i] = self.r[a] * (1.0 - t) + self.r[b] * t;
                self.done += 1;
                if self.done >= self.fade {
                    self.from = self.to;
                }
            } else {
                l[i] = self.l[b];
                r[i] = self.r[b];
            }
            self.write = (self.write + 1) % len;
        }
    }
}
