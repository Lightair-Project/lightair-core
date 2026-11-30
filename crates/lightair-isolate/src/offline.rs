//! The offline model over a recording: 8 s windows overlapping by 2 s with linear crossfades, each
//! seen whole (two-way attention and Mamba along time).

use std::path::Path;

use realfft::num_complex::Complex32;

use crate::Error;
use crate::dsp::{Fft, correction};
use crate::gpu::Gpu;
use crate::net::{HEADS, Mm, Net, RopeP, Scratch, mm};
use crate::weights::Checkpoint;

/// Heads whose attention scores are held at once (4 bands' worth).
const SCORE_BATCH: usize = 32;

pub struct Offline {
    net: Net,
}

impl Offline {
    pub fn load(path: &Path) -> Result<Offline, Error> {
        let ck = Checkpoint::open(path)?;
        if ck.config.causal {
            return Err(Error::Model("this is the realtime model; recordings need the offline one".into()));
        }
        Ok(Offline { net: Net::load(Gpu::new()?, &ck, false, 0)? })
    }

    /// GPU time by kernel since the last call (with LIGHTAIR_ISOLATE_PROFILE set).
    pub fn profile(&self) -> Option<String> {
        self.net.gpu.profile_report()
    }

    /// The voice of `audio` (48 kHz mono), as long as it. `progress` hears the share done, 0..1.
    pub fn isolate(&self, audio: &[f32], mut progress: impl FnMut(f32)) -> Result<Vec<f32>, Error> {
        let cfg = &self.net.cfg;
        let sr = cfg.sample_rate as f64;
        let chunk = (cfg.chunk_seconds * sr) as usize;
        let overlap = ((cfg.overlap_seconds * sr) as usize).min(chunk / 2);
        let n = audio.len();
        if n == 0 {
            return Ok(Vec::new());
        }
        let frames = 1 + n.min(chunk) / self.net.cfg.hop_length;
        let s = self.net.scratch(frames, SCORE_BATCH)?;
        if n <= chunk {
            let out = self.forward(audio, &s)?;
            progress(1.0);
            return Ok(out);
        }
        let mut starts: Vec<usize> = (0..n - chunk).step_by(chunk - overlap).collect();
        starts.push(n - chunk);
        let mut out = vec![0f64; n];
        let mut weight = vec![0f64; n];
        for (i, &start) in starts.iter().enumerate() {
            let end = start + chunk;
            let mut w = vec![1f64; chunk];
            if i > 0 {
                let fade_in = starts[i - 1] + chunk - overlap - start;
                w[..fade_in].fill(0.0);
                for k in 0..overlap {
                    w[fade_in + k] = k as f64 / (overlap - 1).max(1) as f64;
                }
            }
            if end < n {
                for k in 0..overlap {
                    w[chunk - overlap + k] = 1.0 - k as f64 / (overlap - 1).max(1) as f64;
                }
            }
            let y = self.forward(&audio[start..end], &s)?;
            for k in 0..chunk {
                out[start + k] += y[k] as f64 * w[k];
                weight[start + k] += w[k];
            }
            progress((i + 1) as f32 / starts.len() as f32);
        }
        Ok(out.iter().zip(&weight).map(|(o, w)| (o / w.max(1e-6)) as f32).collect())
    }

    /// One window, seen whole.
    fn forward(&self, audio: &[f32], s: &Scratch) -> Result<Vec<f32>, Error> {
        let net = &self.net;
        let (n_fft, hop, bins) = (net.cfg.n_fft, net.cfg.hop_length, net.bins);
        let len = audio.len();
        let pad = n_fft / 2;
        // centred frames, the ends mirrored (or silent for a clip shorter than half a window)
        let padded: Vec<f32> = (0..len + 2 * pad)
            .map(|i| {
                let j = i as isize - pad as isize;
                if len > pad {
                    let j = if j < 0 {
                        -j
                    } else if j >= len as isize {
                        2 * (len as isize - 1) - j
                    } else {
                        j
                    };
                    audio[j as usize]
                } else if j >= 0 && (j as usize) < len {
                    audio[j as usize]
                } else {
                    0.0
                }
            })
            .collect();
        let t = 1 + len / hop;
        let mut fft = Fft::new(n_fft);
        let row = 2 * bins + 1;
        let mut comps = vec![0f32; t * row];
        let mut specs = vec![Complex32::default(); t * bins];
        for f in 0..t {
            let spec = &mut specs[f * bins..(f + 1) * bins];
            fft.analyze(&padded[f * hop..f * hop + n_fft], spec);
            for (b, c) in spec.iter().enumerate() {
                comps[f * row + 2 * b] = c.re;
                comps[f * row + 2 * b + 1] = c.im;
            }
        }
        s.comps.write(0, &comps);
        let mut cos = vec![0f32; t * 32];
        let mut sin = vec![0f32; t * 32];
        for p in 0..t {
            for j in 0..32 {
                let a = p as f64 * 10000f64.powf(-(j as f64) / 32.0);
                cos[p * 32 + j] = a.cos() as f32;
                sin[p * 32 + j] = a.sin() as f32;
            }
        }
        let cos_b = net.gpu.upload(&cos)?;
        let sin_b = net.gpu.upload(&sin)?;
        let bh = net.bands.n * HEADS;
        net.gpu.run(|pass| {
            net.encode(pass, s, t);
            net.blocks(
                pass,
                s,
                t,
                |pass, _| {
                    let (q, k, v, att) = net.qkvo(s);
                    pass.kernel("rope_split")
                        .buf(0, net.qkv(s), 0)
                        .buf(1, &cos_b, 0)
                        .buf(2, &sin_b, 0)
                        .buf(3, q, 0)
                        .buf(4, k, 0)
                        .buf(5, v, 0)
                        .val(6, &RopeP { t: t as u32, heads: HEADS as u32, r: 0, kv_f32: 0 })
                        .groups([t, HEADS, net.bands.n], [32, 1, 1]);
                    let scores = net.scores(s);
                    let head = t * 64;
                    // score rows padded to a multiple of 16, the padding zeroed by the softmax, so
                    // both multiplies take the prefetching kernel
                    let tp = t.next_multiple_of(16);
                    for g0 in (0..bh).step_by(SCORE_BATCH) {
                        let nb = SCORE_BATCH.min(bh - g0);
                        let at = g0 * head * 4;
                        mm(
                            pass,
                            &Mm {
                                a: (q, at),
                                lda: 64,
                                b: (k, at),
                                ldb: 64,
                                half_b: false,
                                trans_b: true,
                                c: (scores, 0),
                                ldc: tp,
                                bias: None,
                                res: None,
                                m: t,
                                n: t,
                                k: 64,
                                act: 0,
                                alpha: 0.125,
                                batch: nb,
                                sa: head,
                                sb: head,
                                sc: t * tp,
                                sr: 0,
                                sbias: 0,
                            },
                        );
                        pass.kernel("softmax_rows")
                            .buf(0, scores, 0)
                            .val(1, &[(nb * t) as u32, t as u32, tp as u32, 0])
                            .groups([nb * t, 1, 1], [32, 1, 1]);
                        mm(
                            pass,
                            &Mm {
                                a: (scores, 0),
                                lda: tp,
                                b: (v, at),
                                ldb: 64,
                                half_b: false,
                                trans_b: false,
                                c: (att, at),
                                ldc: 64,
                                bias: None,
                                res: None,
                                m: t,
                                n: 64,
                                k: tp,
                                act: 0,
                                alpha: 1.0,
                                batch: nb,
                                sa: t * tp,
                                sb: head,
                                sc: head,
                                sr: 0,
                                sbias: 0,
                            },
                        );
                    }
                    pass.kernel("exclusive_out")
                        .buf(0, att, 0)
                        .buf(1, v, 0)
                        .buf(2, net.att_out(s), 0)
                        .val(3, &[t as u32, HEADS as u32])
                        .groups([t, bh, 1], [32, 1, 1]);
                },
                None,
            );
            net.decode(pass, s, t);
        })?;
        let mut raw = vec![0f32; t * bins * 4];
        s.raw.read(0, &mut raw);
        // the corrected frames, overlap-added and normalised by the window's envelope
        let total = n_fft + hop * (t - 1);
        let mut acc = vec![0f32; total];
        let mut env = vec![0f32; total];
        let mut delta = vec![Complex32::default(); bins];
        let mut frame = vec![0f32; n_fft];
        for f in 0..t {
            correction(
                &raw[f * bins * 4..(f + 1) * bins * 4],
                &specs[f * bins..(f + 1) * bins],
                net.cfg.correction_bound,
                &mut delta,
            );
            fft.synthesize(&delta, &mut frame);
            for k in 0..n_fft {
                acc[f * hop + k] += frame[k];
                env[f * hop + k] += fft.window[k] * fft.window[k];
            }
        }
        Ok((0..len)
            .map(|i| {
                let e = env[pad + i];
                audio[i] + if e > 1e-11 { acc[pad + i] / e } else { 0.0 }
            })
            .collect())
    }
}
