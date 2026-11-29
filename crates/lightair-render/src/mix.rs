//! A sequence's sound mixed in Rust: the same mix as [`crate::sound::mix_of`]'s FFmpeg graph, as
//! samples for any stretch of time. Each sounding clip's piece of its sources (run through its
//! chain, voice clean-up and effects, in place of the source when that's been made), sped with
//! its pitch kept, shaped by its volume keys and fades, through its track's fader and pan,
//! placed where it starts; music pressed down under the voices by a sidechain compressor with
//! the sequence's ducking, as the graph does; the master fader; and, for an export, brought to a
//! loudness with a limiter holding its peaks ([`Mix::set_normalize`]). Sources are read through the media backend
//! ([`crate::media::backend`]), so a phone mixes with its own decoders, a few seconds at a time
//! as they're played: an hour's recording isn't decoded whole to play a minute of it.
//!
//! The desktop exports and plays through the graph as before; this is what a player or an export
//! without FFmpeg uses, and what a mix can be tested with, sample by sample.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use lightair_model::Id;

use crate::loudness::{CEILING_DB, Loudness, Meter, Normalize};
use crate::media::MediaError;
use crate::sequence::{Clip, Ducking, SeqRef};
use crate::sound;

/// Stereo.
const CHANNELS: usize = 2;

/// How much of a source is read at once (seconds), and how many such windows each source keeps.
const WINDOW_S: u64 = 10;
const WINDOWS_KEPT: usize = 3;

/// A source's sound, read in windows as it's needed; or a compound's own mix.
struct Source {
    source: sound::Source,
    rate: u32,
    /// Windows read, by index, most recently used last.
    windows: Mutex<Vec<(u64, Arc<Vec<f32>>)>>,
    nested: Option<Mix>,
}

impl Source {
    fn window_frames(&self) -> u64 {
        WINDOW_S * self.rate as u64
    }

    /// Window `i` (frames `i·window` onwards), read if it isn't kept; empty past the end or
    /// where it can't be read (silence: a render can't fail midway).
    fn window(&self, i: u64) -> Arc<Vec<f32>> {
        let mut kept = self.windows.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(at) = kept.iter().position(|(w, _)| *w == i) {
            let w = kept.remove(at);
            let samples = w.1.clone();
            kept.push(w);
            return samples;
        }
        let n = self.window_frames();
        let read = sound::decode_range(&self.source.0, self.source.1, self.rate, CHANNELS as u32, i * n, n as usize)
            .unwrap_or_else(|e| {
                tracing::warn!("mix: {}: {e}", self.source.0.display());
                Vec::new()
            });
        let samples = Arc::new(read);
        kept.push((i, samples.clone()));
        if kept.len() > WINDOWS_KEPT {
            kept.remove(0);
        }
        samples
    }

    /// Frames `lo..hi` of the source in one piece (silence past its end).
    fn view(&self, lo: u64, hi: u64) -> Vec<f32> {
        if let Some(m) = &self.nested {
            return m.mixed(lo as f64, (hi - lo) as usize, None);
        }
        let n = self.window_frames();
        let mut out = Vec::with_capacity(((hi - lo) as usize) * CHANNELS);
        let mut at = lo;
        while at < hi {
            let i = at / n;
            let w = self.window(i);
            let from = ((at - i * n) as usize) * CHANNELS;
            let until = (((hi.min((i + 1) * n)) - i * n) as usize) * CHANNELS;
            let have = w.len().min(until);
            if from < have {
                out.extend_from_slice(&w[from..have]);
            }
            // past what the window held: silence up to its end (or `hi`)
            out.resize(((hi.min((i + 1) * n) - lo) as usize) * CHANNELS, 0.0);
            at = (i + 1) * n;
        }
        out
    }
}

/// One clip's sound from one source.
struct Part {
    source: Arc<Source>,
    clip: Clip,
    ducked: bool,
    /// Its track, the track's fader (a factor) and its pan (left and right gains).
    track: Id,
    gain: f32,
    pan: (f32, f32),
}

/// A track's level over a stretch rendered: its loudest sample, left and right (after its fader
/// and pan, before the master and ducking).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TrackLevel {
    pub track: Id,
    pub peak: (f32, f32),
}

/// A sequence's sound, ready to be rendered for any stretch of time.
pub struct Mix {
    rate: u32,
    parts: Vec<Part>,
    ducking: Ducking,
    /// The master fader (a factor).
    master: f32,
    normalize: Option<Normalize>,
}

impl Mix {
    /// The mix of `seq` at `rate` (samples a second); `None` when nothing in it makes a sound.
    /// Each source's first window is read now, so an unreadable one says so here; the rest as
    /// it's played.
    pub fn new(seq: SeqRef<'_>, rate: u32) -> Result<Option<Mix>, MediaError> {
        Self::new_at(seq, rate, 0)
    }

    /// As [`Mix::new`], `depth` compounds deep (a compound in itself goes no deeper than 8).
    fn new_at(seq: SeqRef<'_>, rate: u32, depth: u8) -> Result<Option<Mix>, MediaError> {
        let mut read: HashMap<sound::Source, Arc<Source>> = HashMap::new();
        let mut parts = Vec::new();
        for (t, c) in sound::sounding(seq) {
            // a compound clip: its compound's own mix, read as a source
            if let Some(id) = c.compound {
                let nested = match seq.nested(id).filter(|_| depth < 8) {
                    Some(n) => Self::new_at(n, rate, depth + 1)?,
                    None => None,
                };
                if let Some(m) = nested {
                    parts.push(Part {
                        source: Arc::new(Source {
                            source: (std::path::PathBuf::new(), None),
                            rate,
                            windows: Mutex::new(Vec::new()),
                            nested: Some(m),
                        }),
                        clip: c.clone(),
                        ducked: c.duck,
                        track: t.id,
                        gain: t.gain(),
                        pan: t.balance(),
                    });
                }
                continue;
            }
            for (source, _) in sound::sound_files(seq, t, c, false) {
                let s = match read.get(&source) {
                    Some(s) => s.clone(),
                    None => {
                        let first = sound::decode_range(
                            &source.0,
                            source.1,
                            rate,
                            CHANNELS as u32,
                            0,
                            (WINDOW_S * rate as u64) as usize,
                        )?;
                        let s = Arc::new(Source {
                            source: source.clone(),
                            rate,
                            windows: Mutex::new(vec![(0, Arc::new(first))]),
                            nested: None,
                        });
                        read.insert(source, s.clone());
                        s
                    }
                };
                parts.push(Part {
                    source: s,
                    clip: c.clone(),
                    ducked: c.duck,
                    track: t.id,
                    gain: t.gain(),
                    pan: t.balance(),
                });
            }
        }
        Ok((!parts.is_empty()).then_some(Mix {
            rate,
            parts,
            ducking: seq.ducking,
            master: 10f32.powf(seq.master_db.clamp(-96.0, 24.0) / 20.0),
            normalize: None,
        }))
    }

    /// Brings what it renders to a loudness (see [`Loudness::normalize_to`]); `None`: as mixed.
    pub fn set_normalize(&mut self, n: Option<Normalize>) {
        self.normalize = n;
    }

    /// Measures `from_ms..to_ms` as it's mixed (before any normalising) and brings what it
    /// renders to `target` LUFS (`None`: as mixed). What it measured.
    pub fn normalize_to(&mut self, target: Option<f32>, range: (u64, u64)) -> Option<Loudness> {
        let Some(target) = target else {
            self.normalize = None;
            return None;
        };
        let l = self.loudness(range);
        self.normalize = l.normalize_to(target);
        // what a limiter took, made up once (as `sound::normalize_plan` does)
        if let Some(mut n) = self.normalize.filter(|n| n.limit) {
            let mut meter = Meter::new(self.rate);
            let mut at = range.0;
            while at < range.1 {
                let ms = (range.1 - at).min(1_000);
                meter.push(&self.normalized(at, (ms * self.rate as u64 / 1000) as usize, n));
                at += ms;
            }
            if let Some(after) = meter.loudness().integrated
                && (target - after).abs() > 1.0
            {
                n.gain_db = (n.gain_db + target - after).clamp(-40.0, 40.0);
                self.normalize = Some(n);
            }
        }
        Some(l)
    }

    /// The loudness of `from_ms..to_ms` as it's mixed (before any normalising).
    pub fn loudness(&self, (from_ms, to_ms): (u64, u64)) -> Loudness {
        let mut meter = Meter::new(self.rate);
        let mut at = from_ms;
        while at < to_ms {
            let ms = (to_ms - at).min(1_000);
            let frames = (ms * self.rate as u64 / 1000) as usize;
            meter.push(&self.mixed(self.frames_of(at), frames, None));
            at += ms;
        }
        meter.loudness()
    }

    pub fn rate(&self) -> u32 {
        self.rate
    }

    /// The sound from `from_ms` for `frames` frames: interleaved stereo f32 at the mix's rate.
    pub fn render(&self, from_ms: u64, frames: usize) -> Vec<f32> {
        match self.normalize {
            Some(n) => self.normalized(from_ms, frames, n),
            None => self.mixed(self.frames_of(from_ms), frames, None),
        }
    }

    /// As [`Mix::render`], with each track's level over the stretch (for meters).
    pub fn render_levels(&self, from_ms: u64, frames: usize) -> (Vec<f32>, Vec<TrackLevel>) {
        let mut levels = Vec::new();
        let mut out = self.mixed(self.frames_of(from_ms), frames, Some(&mut levels));
        if let Some(n) = self.normalize {
            out = self.normalized(from_ms, frames, n);
        }
        (out, levels)
    }

    /// The mix (after the master fader, before normalising), and each track's level when asked.
    /// Frames from the start at `ms`.
    fn frames_of(&self, ms: u64) -> f64 {
        ms as f64 / 1000.0 * self.rate as f64
    }

    /// The mix from frame `first`, `frames` long.
    fn mixed(&self, first: f64, frames: usize, levels: Option<&mut Vec<TrackLevel>>) -> Vec<f32> {
        let mut voices = vec![0f32; frames * CHANNELS];
        let mut music = vec![0f32; frames * CHANNELS];
        let any_music = self.parts.iter().any(|p| p.ducked);
        let any_voice = self.parts.iter().any(|p| !p.ducked);
        let mut tracks: Vec<(Id, Vec<f32>)> = Vec::new();
        for p in &self.parts {
            // music only ducks under voices; without either, everything is one plain mix
            let into = if p.ducked && any_voice { &mut music } else { &mut voices };
            if levels.is_none() {
                self.add(p, first, into);
                continue;
            }
            let mut own = vec![0f32; frames * CHANNELS];
            self.add(p, first, &mut own);
            for (o, v) in into.iter_mut().zip(&own) {
                *o += v;
            }
            match tracks.iter_mut().find(|(id, _)| *id == p.track) {
                Some((_, sum)) => sum.iter_mut().zip(&own).for_each(|(s, v)| *s += v),
                None => tracks.push((p.track, own)),
            }
        }
        if any_music && any_voice {
            self.duck(first, &voices, &mut music);
            for (v, m) in voices.iter_mut().zip(&music) {
                *v += m;
            }
        }
        if self.master != 1.0 {
            voices.iter_mut().for_each(|v| *v *= self.master);
        }
        if let Some(levels) = levels {
            levels.extend(tracks.into_iter().map(|(track, sum)| {
                let peak = sum
                    .as_chunks::<CHANNELS>()
                    .0
                    .iter()
                    .fold((0f32, 0f32), |(l, r), f| (l.max(f[0].abs()), r.max(f[1].abs())));
                TrackLevel { track, peak }
            }));
        }
        voices
    }

    /// The mix brought to a loudness: turned up or down, then (when its peaks need it) through a
    /// limiter, started a fifth of a second before so a stretch sounds the same alone or in a run,
    /// its delay made up.
    fn normalized(&self, from_ms: u64, frames: usize, n: Normalize) -> Vec<f32> {
        use lightair_audio::dsp::{Ctx, LimiterParams, Params};
        let g = 10f32.powf(n.gain_db / 20.0);
        if !n.limit {
            let mut v = self.mixed(self.frames_of(from_ms), frames, None);
            v.iter_mut().for_each(|s| *s *= g);
            return v;
        }
        let rate = self.rate as f32;
        let mut limiter =
            Params::Limiter(LimiterParams { ceiling_db: CEILING_DB, release_ms: 80.0, input_db: 0.0 }).make(rate);
        let lat = limiter.latency();
        let lead_ms = from_ms.min(200);
        let lead = (lead_ms * self.rate as u64 / 1000) as usize;
        let mut v = self.mixed(self.frames_of(from_ms - lead_ms), lead + frames + lat, None);
        let ctx = Ctx { sample_rate: rate, key: None };
        let (mut l, mut r) = (vec![0f32; lightair_audio::MAX_BLOCK], vec![0f32; lightair_audio::MAX_BLOCK]);
        for block in v.chunks_mut(lightair_audio::MAX_BLOCK * CHANNELS) {
            let n = block.len() / CHANNELS;
            for i in 0..n {
                l[i] = block[i * 2] * g;
                r[i] = block[i * 2 + 1] * g;
            }
            limiter.process(&mut l[..n], &mut r[..n], &ctx);
            for i in 0..n {
                block[i * 2] = l[i];
                block[i * 2 + 1] = r[i];
            }
        }
        v[(lead + lat) * CHANNELS..(lead + lat + frames) * CHANNELS].to_vec()
    }

    /// Adds one part's sound into `out` (frame `first` onwards).
    fn add(&self, p: &Part, first: f64, out: &mut [f32]) {
        let rate = self.rate as f64;
        let c = &p.clip;
        let (start, end) = (c.start_ms, c.end_ms());
        let frames = out.len() / CHANNELS;
        // the clip's stretch of this render (frames into the clip), and the source it reads
        let clip_from = start as f64 / 1000.0 * rate;
        let clip_to = end as f64 / 1000.0 * rate;
        let (u0, u1) = ((first - clip_from).max(0.0), (first + frames as f64).min(clip_to) - clip_from);
        if u1 <= u0 {
            return;
        }
        let source_at = c.in_ms as f64 / 1000.0 * rate;
        let grain = (GRAIN_MS / 1000.0 * rate).max(4.0);
        let plain = c.speed == 1.0 && !c.speed_ramped();
        // where each grain starts in the source (frames from the clip's in point)
        let (g0, starts) = grain_starts(c, u0, u1, rate);
        let lo = (source_at + advance_frames(c, (u0 - grain).max(0.0), rate) - grain).max(0.0).floor() as u64;
        let hi = (source_at + advance_frames(c, u1 + grain, rate) + grain).ceil() as u64 + 2;
        let view = p.source.view(lo, hi);
        let base = lo as f64;
        for i in 0..frames {
            let at = first + i as f64;
            let t_ms = (at / rate * 1000.0) as u64;
            if t_ms < start || t_ms >= end {
                continue;
            }
            let gain = c.gain_at(t_ms) * p.gain;
            if gain == 0.0 {
                continue;
            }
            // time into the clip (frames), and where that is in its source (in the view)
            let u = at - clip_from;
            let (l, r) = if plain {
                frame(&view, source_at + u - base)
            } else {
                stretched(&view, source_at - base, u, g0, &starts, rate)
            };
            out[i * 2] += l * gain * p.pan.0;
            out[i * 2 + 1] += r * gain * p.pan.1;
        }
    }

    /// The music pressed down by the voices: a compressor keyed by the voices' level, with the
    /// sequence's ducking (as the graph's: threshold, ratio, attack, release, and the dry part
    /// that holds how far it goes down). Its envelope starts settled half a
    /// second before `from_ms`, so a stretch sounds the same rendered alone or in a run.
    fn duck(&self, first: f64, voices: &[f32], music: &mut [f32]) {
        let rate = self.rate as f32;
        let d = self.ducking;
        let (threshold, ratio, mix) = (d.threshold().max(0.001), d.ratio(), d.mix());
        let attack = (-1.0 / (d.attack() / 1000.0 * rate)).exp();
        let release = (-1.0 / (d.release() / 1000.0 * rate)).exp();
        let mut env = 0f32;
        let mut follow = |level: f32| {
            let k = if level > env { attack } else { release };
            env = level + k * (env - level);
            env
        };
        // the voices just before, to settle the envelope
        let lead = (rate as f64 / 2.0).min(first).floor() as usize;
        if lead > 0 {
            let before = self.voices_only(first - lead as f64, lead);
            for f in before.as_chunks::<CHANNELS>().0 {
                follow(f[0].abs().max(f[1].abs()));
            }
        }
        for (v, m) in voices.as_chunks::<CHANNELS>().0.iter().zip(music.as_chunks_mut::<CHANNELS>().0) {
            let e = follow(v[0].abs().max(v[1].abs()));
            if e > threshold {
                let g = (threshold + (e - threshold) / ratio) / e;
                let g = g * mix + (1.0 - mix);
                m[0] *= g;
                m[1] *= g;
            }
        }
    }

    fn voices_only(&self, first: f64, frames: usize) -> Vec<f32> {
        let mut out = vec![0f32; frames * CHANNELS];
        for p in self.parts.iter().filter(|p| !p.ducked) {
            self.add(p, first, &mut out);
        }
        out
    }
}

/// A source's frame at fractional position `at` (frames), between its neighbours.
fn frame(s: &[f32], at: f64) -> (f32, f32) {
    if at < 0.0 {
        return (0.0, 0.0);
    }
    let i = at.floor() as usize;
    let k = (at - i as f64) as f32;
    let get = |j: usize| -> (f32, f32) { s.get(j * 2..j * 2 + 2).map_or((0.0, 0.0), |f| (f[0], f[1])) };
    let (a, b) = (get(i), get(i + 1));
    (a.0 + (b.0 - a.0) * k, a.1 + (b.1 - a.1) * k)
}

/// Grains of the stretch: 40 ms, half overlapping.
const GRAIN_MS: f64 = 40.0;

/// How far a clip's source has played (frames) `u` frames into it: its speed, or its ramp.
fn advance_frames(c: &Clip, u: f64, rate: f64) -> f64 {
    c.advance(u / rate * 1000.0) / 1000.0 * rate
}

/// Where the grains covering `u0..u1` (frames into the clip) start in its source (frames from its
/// in point): the first grain's number, and each one's start.
fn grain_starts(c: &Clip, u0: f64, u1: f64, rate: f64) -> (i64, Vec<f64>) {
    let hop = (GRAIN_MS / 1000.0 * rate).max(4.0) / 2.0;
    let g0 = ((u0 / hop).floor() as i64 - 1).max(0);
    let g1 = (u1 / hop).ceil() as i64 + 1;
    (g0, (g0..=g1).map(|g| advance_frames(c, g as f64 * hop, rate)).collect())
}

/// A sped-up, slowed-down or ramped source with its pitch kept, at output position `u` (frames
/// into the clip): overlapping grains, each read at the source's own rate from where the speed
/// has got to when it starts (`starts`, from grain `g0`), faded in and out (Hann windows summing
/// to one). Any position computes on its own, so any stretch of time renders the same alone or
/// in a run.
fn stretched(s: &[f32], source_at: f64, u: f64, g0: i64, starts: &[f64], rate: f64) -> (f32, f32) {
    let n = (GRAIN_MS / 1000.0 * rate).max(4.0);
    let hop = n / 2.0;
    let k = (u / hop).floor();
    let mut out = (0.0f32, 0.0f32);
    // the two grains covering u: the one starting at k·hop and the one before it
    for g in [k - 1.0, k] {
        if g < 0.0 {
            continue;
        }
        let into = u - g * hop;
        if !(0.0..n).contains(&into) {
            continue;
        }
        let Some(start) = starts.get((g as i64 - g0).max(0) as usize) else { continue };
        let w = 0.5 - 0.5 * (std::f64::consts::TAU * into / n).cos();
        let (l, r) = frame(s, source_at + start + into);
        out.0 += l * w as f32;
        out.1 += r * w as f32;
    }
    out
}

/// A whole clip's sound stretched along its speed (or ramp), pitch kept: `source` is its source
/// decoded from the start (interleaved stereo at `rate`). As long as the clip.
pub(crate) fn stretch_clip(source: &[f32], c: &Clip, rate: u32) -> Vec<f32> {
    let rate = rate as f64;
    let len = (c.len_ms() as f64 / 1000.0 * rate).round() as usize;
    let source_at = c.in_ms as f64 / 1000.0 * rate;
    let (g0, starts) = grain_starts(c, 0.0, len as f64, rate);
    let mut out = Vec::with_capacity(len * CHANNELS);
    for i in 0..len {
        let (l, r) = stretched(source, source_at, i as f64, g0, &starts, rate);
        out.push(l);
        out.push(r);
    }
    out
}
