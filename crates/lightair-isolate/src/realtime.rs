//! The realtime model as a stream: 48 kHz mono samples in pieces of any size, the isolated voice
//! out as soon as it's final. Each new frame (10 ms) attends to the last 12 s through a ring of
//! keys and values (8-bit per vector) and carries the Mamba blocks' state.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::Arc;

use realfft::num_complex::Complex32;

use crate::Error;
use crate::dsp::{Fft, correction};
use crate::gpu::{Buf, Gpu};
use crate::net::{AttnP, HEADS, Net, RopeP, Scratch};
use crate::weights::Checkpoint;

/// Frames computed together at most (a push of 40 ms or more runs in blocks of four).
const MAX_BLOCK: usize = 4;

/// The realtime model on the GPU; any number of streams share it.
pub struct Realtime {
    net: Net,
    lookahead: usize,
    window: usize,
}

impl Realtime {
    /// Loads the realtime checkpoint at `path` with `lookahead` frames of look-ahead (0, 2 or 4;
    /// each is 10 ms of extra delay and a little more quality).
    pub fn load(path: &Path, lookahead: usize) -> Result<Arc<Realtime>, Error> {
        let ck = Checkpoint::open(path)?;
        if !ck.config.causal {
            return Err(Error::Model("this is the offline model; the stream needs the realtime one".into()));
        }
        let window = ck.config.attention_window_frames;
        if window == 0 {
            return Err(Error::Model("the realtime model has no attention window".into()));
        }
        let net = Net::load(Gpu::new()?, &ck, true, lookahead)?;
        Ok(Arc::new(Realtime { net, lookahead, window }))
    }

    /// Samples an output sample waits for after its input: the analysis window and the
    /// look-ahead (63 ms at two frames).
    pub fn latency(&self) -> usize {
        self.net.cfg.n_fft + self.net.cfg.hop_length * self.lookahead
    }

    pub fn stream(self: &Arc<Self>) -> Result<Stream, Error> {
        Stream::new(self.clone())
    }

    /// GPU time by kernel since the last call (with LIGHTAIR_ISOLATE_PROFILE set).
    pub fn profile(&self) -> Option<String> {
        self.net.gpu.profile_report()
    }
}

pub struct Stream {
    model: Arc<Realtime>,
    kv_f32: bool,
    s: Scratch,
    /// Per attention block: 8-bit keys, their (scale, offset), 8-bit values, theirs.
    kv: Vec<[Buf; 4]>,
    carry: Vec<(Buf, Buf)>,
    ring: usize,
    slot_pos: Buf,
    slots: Buf,
    qpos: Buf,
    cos: Buf,
    sin: Buf,
    inv_freq: Vec<f64>,
    fft: Fft,
    audio: Vec<f32>,
    audio_base: usize,
    frames: usize,
    raw: VecDeque<Vec<f32>>,
    spec: VecDeque<Vec<Complex32>>,
    pending_base: usize,
    emitted: usize,
    ola: Vec<f32>,
    env: Vec<f32>,
    released: usize,
    frame: Vec<f32>,
    delta: Vec<Complex32>,
}

impl Stream {
    fn new(model: Arc<Realtime>) -> Result<Stream, Error> {
        let net = &model.net;
        let g = &net.gpu;
        let ring = model.window + MAX_BLOCK - 1;
        let bh = net.bands.n * HEADS;
        // 8-bit keys and values (one scale and offset per vector): a quarter of float32's memory
        // traffic, 65 dB from the float32 cache's output. The float32 path stays for checking.
        let kv_f32 = false;
        let per = if kv_f32 { 4 } else { 1 };
        let mut kv = Vec::new();
        for _ in 0..net.attention_blocks() {
            kv.push([
                g.buffer(bh * ring * 64 * per)?,
                g.buffer(bh * ring * 8)?,
                g.buffer(bh * ring * 64 * per)?,
                g.buffer(bh * ring * 8)?,
            ]);
        }
        let slot_pos = g.upload(&vec![i32::MIN / 2; ring])?;
        // the rotary frequencies of a head's 32 pairs; angles are taken in f64 so a position
        // far into a long stream rotates as exactly as the first
        let inv_freq = (0..32).map(|i| 10000f64.powf(-(i as f64) / 32.0)).collect();
        Ok(Stream {
            kv_f32,
            s: net.scratch(MAX_BLOCK)?,
            kv,
            carry: net.mamba_states()?,
            ring,
            slot_pos,
            slots: g.buffer(MAX_BLOCK * 4)?,
            qpos: g.buffer(MAX_BLOCK * 4)?,
            cos: g.buffer(MAX_BLOCK * 32 * 4)?,
            sin: g.buffer(MAX_BLOCK * 32 * 4)?,
            inv_freq,
            fft: Fft::new(net.cfg.n_fft),
            audio: Vec::new(),
            audio_base: 0,
            frames: 0,
            raw: VecDeque::new(),
            spec: VecDeque::new(),
            pending_base: 0,
            emitted: 0,
            ola: Vec::new(),
            env: Vec::new(),
            released: 0,
            frame: vec![0.0; net.cfg.n_fft],
            delta: vec![Complex32::default(); net.bins],
            model,
        })
    }

    /// Feeds `input` (48 kHz mono) and appends the output samples that became final to `out`.
    /// In the steady state a push of n samples releases n.
    pub fn push(&mut self, input: &[f32], out: &mut Vec<f32>) -> Result<(), Error> {
        let (n_fft, hop) = (self.model.net.cfg.n_fft, self.model.net.cfg.hop_length);
        self.audio.extend_from_slice(input);
        let total = self.audio_base + self.audio.len();
        let computable = if total >= n_fft / 2 { (total - n_fft / 2) / hop + 1 } else { 0 };
        while self.frames < computable {
            self.run((computable - self.frames).min(MAX_BLOCK))?;
        }
        while self.emitted + self.model.lookahead < self.frames {
            self.synthesize();
        }
        let upto = (self.emitted * hop).saturating_sub(n_fft / 2).min(total);
        self.release(upto, out);
        Ok(())
    }

    fn run(&mut self, count: usize) -> Result<(), Error> {
        let net = &self.model.net;
        let (n_fft, hop, bins) = (net.cfg.n_fft, net.cfg.hop_length, net.bins);
        let row = 2 * bins + 1;
        let mut comps = vec![0f32; count * row];
        let mut spec = vec![Complex32::default(); bins];
        for i in 0..count {
            let f = self.frames + i;
            let start = (f * hop) as isize - (n_fft / 2) as isize;
            for (k, x) in self.frame.iter_mut().enumerate() {
                let at = start + k as isize - self.audio_base as isize;
                *x = if at >= 0 && (at as usize) < self.audio.len() { self.audio[at as usize] } else { 0.0 };
            }
            let frame = std::mem::take(&mut self.frame);
            self.fft.analyze(&frame, &mut spec);
            self.frame = frame;
            for (b, c) in spec.iter().enumerate() {
                comps[i * row + 2 * b] = c.re;
                comps[i * row + 2 * b + 1] = c.im;
            }
            self.spec.push_back(spec.clone());
        }
        self.s.comps.write(0, &comps);
        let mut slots = [0i32; MAX_BLOCK];
        let mut qpos = [0i32; MAX_BLOCK];
        let mut cos = vec![0f32; count * 32];
        let mut sin = vec![0f32; count * 32];
        for i in 0..count {
            let p = self.frames + i;
            let slot = p % self.ring;
            slots[i] = slot as i32;
            qpos[i] = p as i32;
            self.slot_pos.write(slot * 4, &[p as i32]);
            for (j, &f) in self.inv_freq.iter().enumerate() {
                let a = (p as f64 * f).rem_euclid(std::f64::consts::TAU);
                cos[i * 32 + j] = a.cos() as f32;
                sin[i * 32 + j] = a.sin() as f32;
            }
        }
        self.slots.write(0, &slots[..count]);
        self.qpos.write(0, &qpos[..count]);
        self.cos.write(0, &cos);
        self.sin.write(0, &sin);
        let (s, kv, carry) = (&self.s, &self.kv, &self.carry);
        let (slots_b, qpos_b, cos_b, sin_b, slot_pos) = (&self.slots, &self.qpos, &self.cos, &self.sin, &self.slot_pos);
        let ring = self.ring as u32;
        let bh = net.bands.n * HEADS;
        let window = self.model.window as u32;
        let kv_f32 = self.kv_f32 as u32;
        net.gpu.run(|pass| {
            net.encode(pass, s, count);
            net.blocks(
                pass,
                s,
                count,
                |pass, ai| {
                    let (q, _, v) = net.qkv3(s);
                    let [kq, ks, vq, vs] = &kv[ai];
                    pass.kernel("rope_cache_q8")
                        .buf(0, net.qkv(s), 0)
                        .buf(1, cos_b, 0)
                        .buf(2, sin_b, 0)
                        .buf(3, slots_b, 0)
                        .buf(4, q, 0)
                        .buf(5, v, 0)
                        .buf(6, kq, 0)
                        .buf(7, ks, 0)
                        .buf(8, vq, 0)
                        .buf(9, vs, 0)
                        .val(10, &RopeP { t: count as u32, heads: HEADS as u32, r: ring, kv_f32 })
                        .groups([count, HEADS, net.bands.n], [32, 1, 1]);
                    // the float32 cache (for checking) is read the older way, a dimension per lane
                    pass.kernel(if kv_f32 == 0 { "attn_ring_lanes" } else { "attn_ring_q8" })
                        .buf(0, q, 0)
                        .buf(1, kq, 0)
                        .buf(2, ks, 0)
                        .buf(3, vq, 0)
                        .buf(4, vs, 0)
                        .buf(5, slot_pos, 0)
                        .buf(6, qpos_b, 0)
                        .buf(7, v, 0)
                        .buf(8, net.att_out(s), 0)
                        .val(9, &AttnP { t: count as u32, r: ring, window, heads: HEADS as u32, scale: 0.125, kv_f32 })
                        .groups([bh, 1, 1], [256, 1, 1]);
                },
                Some(carry),
            );
            net.decode(pass, s, count);
        })?;
        let mut raw = vec![0f32; count * bins * 4];
        self.s.raw.read(0, &mut raw);
        for i in 0..count {
            self.raw.push_back(raw[i * bins * 4..(i + 1) * bins * 4].to_vec());
        }
        self.frames += count;
        Ok(())
    }

    /// Overlap-adds the next frame, its correction read `lookahead` frames later.
    fn synthesize(&mut self) {
        let net = &self.model.net;
        let (n_fft, hop) = (net.cfg.n_fft, net.cfg.hop_length);
        let e = self.emitted;
        let raw = &self.raw[e + self.model.lookahead - self.pending_base];
        let spec = &self.spec[e - self.pending_base];
        correction(raw, spec, net.cfg.correction_bound, &mut self.delta);
        let delta = std::mem::take(&mut self.delta);
        self.fft.synthesize(&delta, &mut self.frame);
        self.delta = delta;
        let start = (e * hop) as isize - (n_fft / 2) as isize - self.released as isize;
        let end = start + n_fft as isize;
        if end > self.ola.len() as isize {
            self.ola.resize(end as usize, 0.0);
            self.env.resize(end as usize, 0.0);
        }
        for k in 0..n_fft {
            let at = start + k as isize;
            if at >= 0 {
                self.ola[at as usize] += self.frame[k];
                self.env[at as usize] += self.fft.window[k] * self.fft.window[k];
            }
        }
        self.emitted += 1;
        while self.pending_base < self.emitted {
            self.raw.pop_front();
            self.spec.pop_front();
            self.pending_base += 1;
        }
    }

    /// Releases samples [released, upto): the input plus the synthesized change.
    fn release(&mut self, upto: usize, out: &mut Vec<f32>) {
        let net = &self.model.net;
        if upto <= self.released {
            return;
        }
        let n = upto - self.released;
        let from = self.released - self.audio_base;
        for i in 0..n {
            out.push(self.audio[from + i] + self.ola[i] / self.env[i].max(1e-11));
        }
        self.ola.drain(..n);
        self.env.drain(..n);
        self.released = upto;
        let needed = self.released.min((self.frames * net.cfg.hop_length).saturating_sub(net.cfg.n_fft / 2));
        if needed > self.audio_base {
            self.audio.drain(..needed - self.audio_base);
            self.audio_base = needed;
        }
    }
}
