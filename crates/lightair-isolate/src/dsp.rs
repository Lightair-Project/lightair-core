//! The CPU side: the STFT's frames and their inverse, and the correction the network's output
//! encodes (a bounded complex mask plus a bounded residual per bin).

use std::sync::Arc;

use realfft::num_complex::Complex32;
use realfft::{ComplexToReal, RealFftPlanner, RealToComplex};

pub(crate) struct Fft {
    pub(crate) n: usize,
    fwd: Arc<dyn RealToComplex<f32>>,
    inv: Arc<dyn ComplexToReal<f32>>,
    /// The periodic Hann window.
    pub(crate) window: Vec<f32>,
    buf: Vec<f32>,
    spec: Vec<Complex32>,
}

impl Fft {
    pub(crate) fn new(n: usize) -> Fft {
        let mut planner = RealFftPlanner::<f32>::new();
        let window =
            (0..n).map(|i| (0.5 - 0.5 * (2.0 * std::f64::consts::PI * i as f64 / n as f64).cos()) as f32).collect();
        Fft {
            n,
            fwd: planner.plan_fft_forward(n),
            inv: planner.plan_fft_inverse(n),
            window,
            buf: vec![0.0; n],
            spec: vec![Complex32::default(); n / 2 + 1],
        }
    }

    /// The spectrum of one frame of `n` samples (windowed here).
    pub(crate) fn analyze(&mut self, frame: &[f32], out: &mut [Complex32]) {
        for ((b, &x), &w) in self.buf.iter_mut().zip(frame).zip(&self.window) {
            *b = x * w;
        }
        let _ = self.fwd.process(&mut self.buf, out);
    }

    /// The windowed inverse of one spectrum, into `out` (`n` samples).
    pub(crate) fn synthesize(&mut self, spec: &[Complex32], out: &mut [f32]) {
        self.spec.copy_from_slice(spec);
        let last = self.spec.len() - 1;
        self.spec[0].im = 0.0;
        self.spec[last].im = 0.0;
        let _ = self.inv.process(&mut self.spec, out);
        let scale = 1.0 / self.n as f32;
        for (o, &w) in out.iter_mut().zip(&self.window) {
            *o *= scale * w;
        }
    }
}

/// The change to one frame's spectrum the network's output `raw` ([bins, 4]) encodes:
/// spectrum · (2 tanh(r0) + 2i tanh(r1)) + a residual of direction tanh(r2, r3) whose size is
/// bounded by `bound` times the bin's magnitude.
pub(crate) fn correction(raw: &[f32], spec: &[Complex32], bound: f32, out: &mut [Complex32]) {
    for ((r, s), o) in raw.as_chunks::<4>().0.iter().zip(spec).zip(out.iter_mut()) {
        let mask = Complex32::new(2.0 * r[0].tanh(), 2.0 * r[1].tanh());
        let (c0, c1) = (r[2].tanh(), r[3].tanh());
        let norm = (c0 * c0 + c1 * c1).sqrt().max(1.0);
        let size = bound * s.norm() / norm;
        *o = s * mask + Complex32::new(c0 * size, c1 * size);
    }
}
