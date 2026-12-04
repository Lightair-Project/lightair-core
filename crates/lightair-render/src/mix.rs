//! A sequence's sound mixed in Rust: the only mix (the player's, the take player's, the
//! export's, the loudness meter's and the captions'), as samples for any stretch of time. Each
//! sounding clip's piece of its sources (run through its chain, voice clean-up and effects, in
//! place of the source when that's been made), sped with its pitch kept, shaped by its volume
//! keys and fades (straight between milliseconds, so they move sample by sample), through its
//! track's fader and pan, placed where it starts to the sample; the parts summed as they are
//! (nothing scaled by how many play at once, so nothing jumps when one ends); music turned down
//! under the voices by the ducking curve; the master fader; and, for an export, brought to a
//! loudness with a limiter holding its peaks ([`Mix::normalize_to`], [`crate::sound::out`]).
//!
//! Ducking is a gain curve worked out ahead of time ([`crate::duck`]): the music goes down by
//! the sequence's amount from the attack before each stretch of speech (so it's down when the
//! first word lands), stays down over the hold, comes back over the release. Not a compressor
//! keyed by the voices: a compressor only reacts after a word has started, its result depends on
//! where a render starts, and it can't be written out as volume keys. The curve sounds the same
//! in the player and the export, for any stretch rendered alone or in a run.
//!
//! Sources are read through the media backend ([`crate::media::backend`]), ten seconds at a
//! time as they're played (an hour's recording isn't decoded whole to play a minute of it), the
//! next ten read ahead on a thread. What's been read is shared by every mix reading the same file
//! at the same rate, so playing again after an edit, the meters beside the player and an export
//! read nothing twice.

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};

use lightair_model::Id;

use crate::loudness::{Loudness, Meter, Normalize};
use crate::media::MediaError;
use crate::sequence::{Clip, SeqRef};
use crate::sound;

/// Stereo.
const CHANNELS: usize = 2;

/// How much of a source is read at once (seconds), and how many such windows each source keeps.
const WINDOW_S: u64 = 10;
const WINDOWS_KEPT: usize = 3;

/// What's been read of a source.
#[derive(Default)]
struct Windows {
    /// Windows read, by index, most recently used last.
    kept: Vec<(u64, Arc<Vec<f32>>)>,
    /// Windows being read now (by another thread).
    reading: Vec<u64>,
    /// The first window that came back short: the source ends in it.
    last: Option<u64>,
}

/// A file's sound at one rate, read in windows as it's needed.
struct Source {
    source: sound::Source,
    rate: u32,
    state: Mutex<Windows>,
    ready: Condvar,
}

/// Which file, which of its tracks, at which rate, and the file's size and time (a file changed
/// on disk is read again).
type SourceKey = (sound::Source, u32, Option<(u64, Option<std::time::SystemTime>)>);

/// Every source some mix reads, by what it reads.
fn sources() -> &'static Mutex<HashMap<SourceKey, Weak<Source>>> {
    static S: OnceLock<Mutex<HashMap<SourceKey, Weak<Source>>>> = OnceLock::new();
    S.get_or_init(Default::default)
}

impl Source {
    /// The source read at `rate`, shared with any mix reading it already; and whether it's new.
    fn shared(source: &sound::Source, rate: u32) -> (Arc<Source>, bool) {
        let stamp = std::fs::metadata(&source.0).ok().map(|m| (m.len(), m.modified().ok()));
        let key = (source.clone(), rate, stamp);
        let mut all = sources().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = all.get(&key).and_then(Weak::upgrade) {
            return (s, false);
        }
        all.retain(|_, w| w.strong_count() > 0);
        let s = Arc::new(Source {
            source: source.clone(),
            rate,
            state: Mutex::new(Windows::default()),
            ready: Condvar::new(),
        });
        all.insert(key, Arc::downgrade(&s));
        (s, true)
    }

    fn window_frames(&self) -> u64 {
        WINDOW_S * self.rate as u64
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Windows> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Reads window `i` (not kept, not being read) and keeps it.
    fn read(&self, i: u64) -> Result<Arc<Vec<f32>>, MediaError> {
        let n = self.window_frames();
        let read = sound::decode_range(&self.source.0, self.source.1, self.rate, CHANNELS as u32, i * n, n as usize);
        let mut s = self.lock();
        s.reading.retain(|w| *w != i);
        let samples = read.map(Arc::new);
        if let Ok(samples) = &samples {
            if samples.len() < n as usize * CHANNELS && s.last.is_none_or(|l| i < l) {
                s.last = Some(i);
            }
            s.kept.retain(|(w, _)| *w != i);
            s.kept.push((i, samples.clone()));
            if s.kept.len() > WINDOWS_KEPT {
                s.kept.remove(0);
            }
        }
        self.ready.notify_all();
        samples
    }

    /// Window `i` (frames `i·window` onwards): kept, or waited for while another thread reads
    /// it, or read now. Empty past the end or where it can't be read (silence: a render can't
    /// fail midway).
    fn window(&self, i: u64) -> Arc<Vec<f32>> {
        let mut s = self.lock();
        loop {
            if let Some(at) = s.kept.iter().position(|(w, _)| *w == i) {
                let w = s.kept.remove(at);
                let samples = w.1.clone();
                s.kept.push(w);
                return samples;
            }
            if !s.reading.contains(&i) {
                break;
            }
            s = self.ready.wait(s).unwrap_or_else(|e| e.into_inner());
        }
        s.reading.push(i);
        drop(s);
        self.read(i).unwrap_or_else(|e| {
            tracing::warn!("mix: {}: {e}", self.source.0.display());
            Arc::new(Vec::new())
        })
    }

    /// Window `i` read on a thread, unless it's kept, being read, or past the end.
    fn read_ahead(self: &Arc<Self>, i: u64) {
        let mut s = self.lock();
        if s.last.is_some_and(|l| i > l) || s.reading.contains(&i) || s.kept.iter().any(|(w, _)| *w == i) {
            return;
        }
        s.reading.push(i);
        drop(s);
        let me = self.clone();
        let spawned = std::thread::Builder::new().name("mix-read-ahead".into()).spawn(move || {
            let _ = me.read(i);
        });
        if spawned.is_err() {
            self.lock().reading.retain(|w| *w != i);
            self.ready.notify_all();
        }
    }

    /// Frames `lo..hi` of the source in one piece (silence past its end); the window after read
    /// ahead once this reaches the last third of its own.
    fn view(self: &Arc<Self>, lo: u64, hi: u64) -> Vec<f32> {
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
        let last = (hi.max(1) - 1) / n;
        if (hi - last * n) * 3 > n * 2 {
            self.read_ahead(last + 1);
        }
        out
    }
}

/// Where a part's sound comes from: a file, or a compound's own mix.
enum Feed {
    File(Arc<Source>),
    Nested(Box<Mix>),
}

impl Feed {
    fn view(&self, lo: u64, hi: u64) -> Vec<f32> {
        match self {
            Feed::File(s) => s.view(lo, hi),
            Feed::Nested(m) => m.mixed(lo as f64, (hi - lo) as usize, None),
        }
    }
}

/// One clip's sound from one source.
struct Part {
    feed: Feed,
    spec: PartSpec,
    /// A sped clip's grains' alignments, by block of grains (most recently used last).
    aligned: Mutex<Vec<(u64, Arc<Vec<f64>>)>>,
}

/// What a part is made of.
#[derive(Debug, Clone, PartialEq)]
struct PartSpec {
    feed: FeedSpec,
    clip: Clip,
    ducked: bool,
    /// Its track, the track's fader (a factor) and its pan (left and right gains).
    track: Id,
    gain: f32,
    pan: (f32, f32),
}

#[derive(Debug, Clone, PartialEq)]
enum FeedSpec {
    File(sound::Source),
    Nested(Box<Recipe>),
}

/// What a sequence's mix is made of, worked out without reading any sound: two equal recipes
/// sound the same (as long as their files don't change).
#[derive(Debug, Clone, PartialEq)]
pub struct Recipe {
    rate: u32,
    parts: Vec<PartSpec>,
    duck: Option<crate::duck::DuckCurve>,
    master: f32,
}

impl Recipe {
    /// The recipe of `seq`'s mix at `rate`; `None` when nothing in it makes a sound.
    pub fn of(seq: SeqRef<'_>, rate: u32) -> Option<Recipe> {
        Self::of_at(seq, rate, 0)
    }

    /// As [`Recipe::of`], `depth` compounds deep (a compound in itself goes no deeper than 8).
    fn of_at(seq: SeqRef<'_>, rate: u32, depth: u8) -> Option<Recipe> {
        let mut parts = Vec::new();
        for (t, c) in sound::sounding(seq) {
            let c: &Clip = &c;
            let spec = |feed| PartSpec {
                feed,
                clip: c.clone(),
                ducked: c.duck,
                track: t.id,
                gain: t.gain(),
                pan: t.balance(),
            };
            // a compound clip: its compound's own mix, read as a source
            if let Some(id) = c.compound {
                if let Some(r) = seq.nested(id).filter(|_| depth < 8).and_then(|n| Self::of_at(n, rate, depth + 1)) {
                    parts.push(spec(FeedSpec::Nested(Box::new(r))));
                }
                continue;
            }
            for source in sound::sound_files(seq, t, c) {
                parts.push(spec(FeedSpec::File(source)));
            }
        }
        (!parts.is_empty()).then(|| Recipe {
            rate,
            parts,
            duck: crate::duck::curve(seq),
            master: 10f32.powf(seq.master_db.clamp(-96.0, 24.0) / 20.0),
        })
    }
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
    /// What the ducked clips are turned down by while someone speaks (`None`: nothing ducks).
    duck: Option<crate::duck::DuckCurve>,
    /// The master fader (a factor).
    master: f32,
    normalize: Option<Normalize>,
}

impl Mix {
    /// The mix of `seq` at `rate` (samples a second); `None` when nothing in it makes a sound.
    /// Each source not read yet by another mix has its first window read now, so an unreadable
    /// one says so here; the rest as it's played.
    pub fn new(seq: SeqRef<'_>, rate: u32) -> Result<Option<Mix>, MediaError> {
        Recipe::of(seq, rate).map(Self::of_recipe).transpose()
    }

    /// The mix a recipe makes.
    pub fn of_recipe(r: Recipe) -> Result<Mix, MediaError> {
        let mut parts = Vec::with_capacity(r.parts.len());
        for spec in r.parts {
            let feed = match &spec.feed {
                FeedSpec::Nested(n) => Feed::Nested(Box::new(Self::of_recipe((**n).clone())?)),
                FeedSpec::File(source) => {
                    let (s, new) = Source::shared(source, r.rate);
                    if new {
                        s.lock().reading.push(0);
                        s.read(0)?;
                    }
                    Feed::File(s)
                }
            };
            parts.push(Part { feed, spec, aligned: Mutex::new(Vec::new()) });
        }
        Ok(Mix { rate: r.rate, parts, duck: r.duck, master: r.master, normalize: None })
    }

    /// The mix `recipe` makes, the one the last caller asked for when it's the same (else made
    /// now, and kept for the next): starting the player again, from anywhere, and the scrubbing
    /// sound find it ready. Never normalised.
    pub fn shared(recipe: Recipe) -> Result<Arc<Mix>, MediaError> {
        static LAST: Mutex<Option<(Recipe, Arc<Mix>)>> = Mutex::new(None);
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((r, m)) = last.as_ref()
            && *r == recipe
        {
            return Ok(m.clone());
        }
        // (the one before is let go after: the sources both read stay read)
        let mix = Arc::new(Self::of_recipe(recipe.clone())?);
        *last = Some((recipe, mix.clone()));
        Ok(mix)
    }

    /// Measures `from_ms..to_ms` as it's mixed (before any normalising) and brings what it
    /// renders to `target` LUFS (`None`: as mixed), its true peak under `ceiling_db`
    /// ([`crate::loudness::CEILING_DB`], or [`crate::loudness::LOSSY_CEILING_DB`] for sound then
    /// encoded lossily). When the limiter takes loudness away, the result is measured again and
    /// the gain raised by what it missed, until it lands within
    /// [`crate::loudness::TOLERANCE_LU`] (at most four times). What it first measured.
    pub fn normalize_to(&mut self, target: Option<f32>, range: (u64, u64), ceiling_db: f32) -> Option<Loudness> {
        let Some(target) = target else {
            self.normalize = None;
            return None;
        };
        let l = self.loudness(range);
        self.normalize = l.normalize_under(target, ceiling_db);
        for _ in 0..4 {
            let Some(mut n) = self.normalize.filter(|n| n.limit) else { break };
            let mut meter = Meter::new(self.rate);
            let mut at = range.0;
            while at < range.1 {
                let ms = (range.1 - at).min(1_000);
                meter.push(&self.normalized(self.frames_of(at), (ms * self.rate as u64 / 1000) as usize, n));
                at += ms;
            }
            let Some(after) = meter.loudness().integrated else { break };
            if (target - after).abs() <= crate::loudness::TOLERANCE_LU {
                break;
            }
            n.gain_db = (n.gain_db + target - after).clamp(-40.0, 60.0);
            self.normalize = Some(n);
        }
        Some(l)
    }

    /// Normalises what it renders by `n` (`None`: as mixed).
    pub fn set_normalize(&mut self, n: Option<Normalize>) {
        self.normalize = n;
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
        self.render_from(self.frames_of(from_ms), frames)
    }

    /// The sound from frame `first` (at the mix's rate, from the sequence's start) for `frames`
    /// frames: what a player or an export reading the mix piece after piece asks for, so the
    /// pieces join to the sample.
    pub fn render_at(&self, first: u64, frames: usize) -> Vec<f32> {
        self.render_from(first as f64, frames)
    }

    fn render_from(&self, first: f64, frames: usize) -> Vec<f32> {
        match self.normalize {
            Some(n) => self.normalized(first, frames, n),
            None => self.mixed(first, frames, None),
        }
    }

    /// As [`Mix::render`], with each track's level over the stretch (for meters).
    pub fn render_levels(&self, from_ms: u64, frames: usize) -> (Vec<f32>, Vec<TrackLevel>) {
        let mut levels = Vec::new();
        let first = self.frames_of(from_ms);
        let mut out = self.mixed(first, frames, Some(&mut levels));
        if let Some(n) = self.normalize {
            out = self.normalized(first, frames, n);
        }
        (out, levels)
    }

    /// Frames from the start at `ms`.
    fn frames_of(&self, ms: u64) -> f64 {
        ms as f64 / 1000.0 * self.rate as f64
    }

    /// The mix (after the master fader, before normalising) from frame `first`, `frames` long,
    /// and each track's level when asked.
    fn mixed(&self, first: f64, frames: usize, levels: Option<&mut Vec<TrackLevel>>) -> Vec<f32> {
        let mut voices = vec![0f32; frames * CHANNELS];
        let mut music = vec![0f32; frames * CHANNELS];
        let ducking = self.duck.is_some();
        let mut tracks: Vec<(Id, Vec<f32>)> = Vec::new();
        for p in &self.parts {
            // music ducks while someone speaks; without a curve, everything is one plain mix
            let into = if p.spec.ducked && ducking { &mut music } else { &mut voices };
            if levels.is_none() {
                self.add(p, first, into);
                continue;
            }
            let mut own = vec![0f32; frames * CHANNELS];
            self.add(p, first, &mut own);
            for (o, v) in into.iter_mut().zip(&own) {
                *o += v;
            }
            match tracks.iter_mut().find(|(id, _)| *id == p.spec.track) {
                Some((_, sum)) => sum.iter_mut().zip(&own).for_each(|(s, v)| *s += v),
                None => tracks.push((p.spec.track, own)),
            }
        }
        if ducking {
            self.duck(first, &mut music);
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

    /// The mix brought to a loudness: turned up or down, then (when its peaks need it) through the
    /// true-peak limiter, started a third of a second before so a stretch sounds the same alone
    /// or in a run.
    fn normalized(&self, first: f64, frames: usize, n: Normalize) -> Vec<f32> {
        if !n.limit {
            let g = n.gain();
            let mut v = self.mixed(first, frames, None);
            v.iter_mut().for_each(|s| *s *= g);
            return v;
        }
        let lead = (self.rate as f64 * 0.3).min(first).floor() as usize;
        let tail = crate::loudness::limiter_tail(self.rate);
        let v = self.mixed(first - lead as f64, lead + frames + tail, None);
        crate::loudness::limit(&v, n.gain(), n.ceiling_db, self.rate, lead, frames)
    }

    /// Adds one part's sound into `out` (frame `first` onwards).
    fn add(&self, p: &Part, first: f64, out: &mut [f32]) {
        let rate = self.rate as f64;
        let c = &p.spec.clip;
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
        let (g0, starts) = if plain { (0, Vec::new()) } else { self.grain_starts(p, u0, u1) };
        let reach = if plain { 0.0 } else { grain + search(rate) as f64 };
        let lo = (source_at + advance_frames(c, (u0 - grain).max(0.0), rate) - reach).max(0.0).floor() as u64;
        let hi = (source_at + advance_frames(c, u1 + grain, rate) + reach).ceil() as u64 + 2;
        let view = p.feed.view(lo, hi);
        let base = lo as f64;
        // the clip's gain at the millisecond a frame is in and the next, straight between
        let mut at_ms = u64::MAX;
        let (mut g_now, mut g_next) = (0f32, 0f32);
        for i in 0..frames {
            let at = first + i as f64;
            let t = at / rate * 1000.0;
            let t_ms = t as u64;
            if t_ms < start || t_ms >= end {
                continue;
            }
            if t_ms != at_ms {
                at_ms = t_ms;
                g_now = c.gain_at(t_ms);
                g_next = c.gain_at((t_ms + 1).min(end));
            }
            let gain = (g_now + (g_next - g_now) * (t - t_ms as f64) as f32) * p.spec.gain;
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
            out[i * 2] += l * gain * p.spec.pan.0;
            out[i * 2 + 1] += r * gain * p.spec.pan.1;
        }
    }

    /// Where the grains covering `u0..u1` (frames into the clip) start in its source (frames
    /// from its in point), aligned: the first grain's number, and each one's start.
    fn grain_starts(&self, p: &Part, u0: f64, u1: f64) -> (i64, Vec<f64>) {
        let hop = hop(self.rate as f64);
        let g0 = ((u0 / hop).floor() as i64 - 1).max(0);
        let g1 = (u1 / hop).ceil() as i64 + 1;
        let mut out = Vec::with_capacity((g1 - g0 + 1) as usize);
        let mut block: Option<(u64, Arc<Vec<f64>>)> = None;
        for g in g0..=g1 {
            let b = g as u64 / ALIGN_BLOCK;
            if block.as_ref().is_none_or(|(k, _)| *k != b) {
                block = Some((b, self.aligned(p, b)));
            }
            let (_, starts) = block.as_ref().expect("just set");
            out.push(starts[(g as u64 - b * ALIGN_BLOCK) as usize]);
        }
        (g0, out)
    }

    /// The starts of block `b`'s grains, aligned (kept, or worked out now).
    fn aligned(&self, p: &Part, b: u64) -> Arc<Vec<f64>> {
        let mut kept = p.aligned.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(at) = kept.iter().position(|(k, _)| *k == b) {
            let e = kept.remove(at);
            let starts = e.1.clone();
            kept.push(e);
            return starts;
        }
        let before = b.checked_sub(1).and_then(|a| kept.iter().find(|(k, _)| *k == a)).map(|(_, s)| s.clone());
        drop(kept);
        let starts = Arc::new(self.align(p, b, before.as_ref().map(|s| s.as_slice())));
        let mut kept = p.aligned.lock().unwrap_or_else(|e| e.into_inner());
        kept.push((b, starts.clone()));
        if kept.len() > 32 {
            kept.remove(0);
        }
        starts
    }

    /// Block `b`'s grains' starts (frames from the clip's in point): each where the speed has got
    /// to, moved by up to [`search`] frames to where the source most looks like what the grain
    /// before would have played next, so overlapping grains add up in phase (a tone stays a
    /// steady tone, not a flutter). Carried on from the block before when that's been worked out
    /// (playing or exporting in order, always); after a seek, from a few grains before, where
    /// the speed puts the first.
    fn align(&self, p: &Part, b: u64, before: Option<&[f64]>) -> Vec<f64> {
        let rate = self.rate as f64;
        let c = &p.spec.clip;
        let hop = hop(rate);
        let d = search(rate);
        let source_at = c.in_ms as f64 / 1000.0 * rate;
        let first = b * ALIGN_BLOCK;
        let last = first + ALIGN_BLOCK - 1;
        let nominal = |g: u64| (source_at + advance_frames(c, g as f64 * hop, rate)).round() as i64;
        // where the chain starts: the grain before, as it was aligned; or a few grains before,
        // as the speed puts it
        let (from, start) = match before.and_then(|s| s.last()) {
            Some(x) => (first - 1, (source_at + x).round() as i64),
            None => {
                let from = first.saturating_sub(ALIGN_LEAD);
                (from, nominal(from))
            }
        };
        let len = hop.floor() as usize;
        let lo = (start.min(nominal(from)) - d - 2).max(0);
        let hi = nominal(last) + d + (2.0 * hop).ceil() as i64 + 4;
        let view = p.feed.view(lo as u64, hi as u64);
        // the sound as one channel, from frame `lo`
        let mono: Vec<f32> = view.as_chunks::<CHANNELS>().0.iter().map(|f| f[0] + f[1]).collect();
        let at = |x: i64| -> f32 { mono.get((x - lo) as usize).copied().unwrap_or(0.0) };
        let mut out = Vec::with_capacity(ALIGN_BLOCK as usize);
        let mut prev = start;
        if from == first {
            out.push(prev as f64 - source_at);
        }
        for g in from + 1..=last {
            let target = prev + hop.round() as i64;
            let s = nominal(g);
            let score = |x: i64, step: usize| -> f64 {
                let (mut xy, mut yy) = (0f64, 0f64);
                let mut j = 0;
                while j < len {
                    let (a, b) = (at(target + j as i64) as f64, at(x + j as i64) as f64);
                    xy += a * b;
                    yy += b * b;
                    j += step;
                }
                if yy <= 1e-12 { 0.0 } else { xy / yy.sqrt() }
            };
            // coarse, then fine around the best
            let (lowest, highest) = ((s - d).max(0), s + d);
            let mut best = (s.max(0), f64::MIN);
            let mut x = lowest;
            while x <= highest {
                let v = score(x, 4);
                if v > best.1 {
                    best = (x, v);
                }
                x += 4;
            }
            let around = best.0;
            best.1 = f64::MIN;
            for x in (around - 3).max(lowest)..=(around + 3).min(highest) {
                let v = score(x, 1);
                if v > best.1 {
                    best = (x, v);
                }
            }
            prev = best.0;
            if g >= first {
                out.push(prev as f64 - source_at);
            }
        }
        out
    }

    /// The music turned down by the ducking curve, frame by frame.
    fn duck(&self, first: f64, music: &mut [f32]) {
        let Some(curve) = &self.duck else { return };
        let ms = 1000.0 / self.rate as f64;
        for (i, m) in music.as_chunks_mut::<CHANNELS>().0.iter_mut().enumerate() {
            let g = curve.gain_at((first + i as f64) * ms);
            m[0] *= g;
            m[1] *= g;
        }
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

/// Grains aligned together, and how many grains before a block its alignment starts from.
const ALIGN_BLOCK: u64 = 32;
const ALIGN_LEAD: u64 = 8;

/// How far apart grains start (frames).
fn hop(rate: f64) -> f64 {
    (GRAIN_MS / 1000.0 * rate).max(4.0) / 2.0
}

/// How far a grain may move from where the speed puts it to line up (frames): 10 ms.
fn search(rate: f64) -> i64 {
    (rate / 100.0).round() as i64
}

/// How far a clip's source has played (frames) `u` frames into it: its speed, or its ramp.
fn advance_frames(c: &Clip, u: f64, rate: f64) -> f64 {
    c.advance(u / rate * 1000.0) / 1000.0 * rate
}

/// A sped-up, slowed-down or ramped source with its pitch kept, at output position `u` (frames
/// into the clip): overlapping grains, each read at the source's own rate from where the speed
/// has got to when it starts, lined up with the grain before (`starts`, from grain `g0`), faded
/// in and out (Hann windows summing to one).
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
