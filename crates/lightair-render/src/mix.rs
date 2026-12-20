//! A sequence's sound mixed in Rust: the only mix (the player's, the take player's, the
//! export's, the loudness meter's and the captions'), as samples for any stretch of time. Each
//! sounding clip's piece of its sources (run through its chain, voice clean-up and effects, in
//! place of the source when that's been made), sped with its pitch kept, shaped by its volume
//! keys and fades (straight between milliseconds, so they move sample by sample), placed where it
//! starts to the sample; the parts summed per track as they are (nothing scaled by how many play
//! at once, so nothing jumps when one ends), music turned down under the voices by the ducking
//! curve; then each track through its strip as Live's mixer runs one (trim and polarity, mono,
//! its effects on the whole track, fader and pan: [`Stage`]); the master fader; and, for an
//! export, brought to a loudness with a limiter holding its peaks ([`Mix::normalize_to`],
//! [`crate::sound::out`]).
//!
//! A track's effects run on a stream: they keep their state from one render to the next when the
//! renders follow on (the player, an export), and start fresh a second before when a render
//! jumps (a seek), so a compressor, a reverb or a plugin hears the track as one piece, as it does
//! live. A track with no effects is worked out sample by sample, the same for any stretch.
//!
//! Ducking is a gain curve worked out ahead of time ([`crate::duck`]): the music goes down by
//! the sequence's amount from the attack before each stretch of speech (so it's down when the
//! first word lands), stays down over the hold, comes back over the release. Not a compressor
//! keyed by the voices: a compressor only reacts after a word has started, its result depends on
//! where a render starts, and it can't be written out as volume keys. The curve sounds the same
//! in the player and the export, for any stretch rendered alone or in a run.
//!
//! A web composition's own sounds (its `<audio>` and `<video>` elements, the page muted) are
//! placed as clips of their own in the composition clip's time: each from where it starts in the
//! composition, trimmed, at its rate (its pitch kept), its volume and fades, looped when it loops,
//! under the composition clip's volume, fades and track as the clip's own sound would be.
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
use crate::sequence::{Clip, InnerAudio, Media, MediaKind, SeqRef, VolumeKey};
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
    /// Its cross-fades over transitions (equal-power, so the middle keeps its loudness).
    xfade: XFade,
    ducked: bool,
    /// Its track (its strip: [`TrackSpec`]).
    track: Id,
    /// A sound inside a composition: the composition's clip, whose volume and fades it plays
    /// under (`clip` is the sound placed in that clip's time).
    outer: Option<Clip>,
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
    /// Each sounding track's strip, in the sequence's order.
    tracks: Vec<TrackSpec>,
    duck: Option<crate::duck::DuckCurve>,
    master: f32,
    /// The takes' click sounds ([`crate::clicks`]), placed on the timeline.
    clicks: Vec<crate::clicks::Click>,
}

impl Recipe {
    /// The recipe of `seq`'s mix at `rate`; `None` when nothing in it makes a sound.
    pub fn of(seq: SeqRef<'_>, rate: u32) -> Option<Recipe> {
        Self::of_at(seq, rate, 0)
    }

    /// As [`Recipe::of`], `depth` compounds deep (a compound in itself goes no deeper than 8).
    fn of_at(seq: SeqRef<'_>, rate: u32, depth: u8) -> Option<Recipe> {
        let mut parts = Vec::new();
        let mut tracks: Vec<TrackSpec> = Vec::new();
        for (t, c) in sound::sounding(seq) {
            let c: &Clip = &c;
            // (its track's sound held back by its sync offset)
            let (mut clip, mut xfade) = across_cuts(seq, c);
            clip.start_ms += t.sync();
            xfade.shift(t.sync());
            if !tracks.iter().any(|s: &TrackSpec| s.id == t.id) {
                tracks.push(TrackSpec {
                    id: t.id,
                    trim: t.trim(),
                    mono: t.mono,
                    gain: t.gain(),
                    pan: t.balance(),
                    effects: t.audio_effects.iter().filter(|e| e.on).cloned().collect(),
                });
            }
            let spec = |feed| PartSpec { feed, clip: clip.clone(), xfade, ducked: c.duck, track: t.id, outer: None };
            // a compound clip: its compound's own mix, read as a source
            if let Some(id) = c.compound {
                if let Some(r) = seq.nested(id).filter(|_| depth < 8).and_then(|n| Self::of_at(n, rate, depth + 1)) {
                    parts.push(spec(FeedSpec::Nested(Box::new(r))));
                }
                continue;
            }
            // a composition clip: the sounds inside it
            if let Some(m) = seq.media(c.media).filter(|m| m.kind == MediaKind::Composition) {
                for (inner, file) in inner_clips(m, c) {
                    parts.push(PartSpec { clip: inner, outer: Some(c.clone()), ..spec(FeedSpec::File((file, None))) });
                }
                continue;
            }
            for source in sound::sound_files(seq, t, c) {
                parts.push(spec(FeedSpec::File(source)));
            }
        }
        // a transition's whoosh, centred on it
        for v in
            seq.seq.tracks.iter().filter(|t| t.kind == crate::sequence::TrackKind::Video).flat_map(|t| t.clips.iter())
        {
            let Some(tn) = v.transition.filter(|_| seq.before(v.id).is_some()) else { continue };
            let Some(m) = tn.sound.whoosh.and_then(|w| seq.media(w)) else { continue };
            let (s0, e0) = tn.window(v.start_ms);
            let len = m.duration_ms.max(1);
            let at = (s0 + (e0 - s0) / 2).saturating_sub(len / 2);
            let whoosh = Clip::new(m.id, at, len);
            if !tracks.iter().any(|s| s.id == v.id) {
                tracks.push(TrackSpec {
                    id: v.id,
                    trim: 1.0,
                    mono: false,
                    gain: 1.0,
                    pan: (1.0, 1.0),
                    effects: Vec::new(),
                });
            }
            parts.push(PartSpec {
                feed: FeedSpec::File((m.path.clone(), None)),
                clip: whoosh,
                xfade: XFade::default(),
                ducked: false,
                track: v.id,
                outer: None,
            });
        }
        let clicks = if depth == 0 { crate::clicks::clicks_of(seq) } else { Vec::new() };
        (!parts.is_empty() || !clicks.is_empty()).then(|| Recipe {
            rate,
            parts,
            tracks,
            clicks,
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
    /// Each sounding track's strip, and its parts.
    stages: Vec<Stage>,
    /// What the ducked clips are turned down by while someone speaks (`None`: nothing ducks).
    duck: Option<crate::duck::DuckCurve>,
    /// The master fader (a factor).
    master: f32,
    clicks: Vec<crate::clicks::Click>,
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
        Self::made(r, false)
    }

    /// The mix a recipe makes; `played`: it's the player's (its plugins' instances are the ones
    /// their windows show).
    fn made(r: Recipe, played: bool) -> Result<Mix, MediaError> {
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
        let mut stages: Vec<Stage> = r
            .tracks
            .into_iter()
            .map(|spec| {
                let of: Vec<usize> =
                    parts.iter().enumerate().filter(|(_, p)| p.spec.track == spec.id).map(|(i, _)| i).collect();
                Stage::new(spec, of, r.rate, played)
            })
            .collect();
        let ids: Vec<Id> = stages.iter().map(|s| s.spec.id).collect();
        for s in &mut stages {
            s.find_keys(&ids);
        }
        Ok(Mix { rate: r.rate, parts, stages, duck: r.duck, master: r.master, clicks: r.clicks, normalize: None })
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
        let mix = Arc::new(Self::made(recipe.clone(), true)?);
        *last = Some((recipe, mix.clone()));
        Ok(mix)
    }

    /// Measures `from_ms..to_ms` as it's mixed (before any normalising) and brings what it
    /// renders to `target` LUFS (`None`: as mixed), its true peak under `ceiling_db`
    /// ([`crate::loudness::CEILING_DB`], or [`crate::loudness::LOSSY_CEILING_DB`] for sound then
    /// encoded lossily). When the limiter takes loudness away, the result is measured again and
    /// the gain raised by what it missed, by secant steps
    /// ([`Normalize::made_up`]: at most 12 passes, the closest gain kept). What it first measured.
    pub fn normalize_to(&mut self, target: Option<f32>, range: (u64, u64), ceiling_db: f32) -> Option<Loudness> {
        let Some(target) = target else {
            self.normalize = None;
            return None;
        };
        let l = self.loudness(range);
        self.normalize = l.normalize_under(target, ceiling_db);
        if let Some(n) = self.normalize.filter(|n| n.limit) {
            self.normalize = Some(n.made_up(target, |n| {
                let mut meter = Meter::new(self.rate);
                let mut at = range.0;
                while at < range.1 {
                    let ms = (range.1 - at).min(1_000);
                    meter.push(&self.normalized(self.frames_of(at), (ms * self.rate as u64 / 1000) as usize, n));
                    at += ms;
                }
                meter.loudness().integrated
            }));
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
        let mut out = vec![0f32; frames * CHANNELS];
        let mut tracks: Vec<TrackLevel> = Vec::new();
        // a keyed effect's key: its key track through that track's strip (with a state of its
        // own, following the keyed track's stretch), mono after its fader; a key track's own keys
        // aren't followed further
        let none: KeyOf = &|_, _, _, _| None;
        let key = |src: usize, run: &mut Option<Run>, from: f64, n: usize| -> Option<Vec<f32>> {
            let s = self.stages.get(src)?;
            let out = s.render_with(run, from, n, |f, m| self.track_sum(s, f, m), none);
            Some(out.as_chunks::<CHANNELS>().0.iter().map(|f| (f[0] + f[1]) * 0.5).collect())
        };
        for st in &self.stages {
            let sum = st.render(first, frames, |from, n| self.track_sum(st, from, n), &key);
            if levels.is_some() {
                let peak = sum
                    .as_chunks::<CHANNELS>()
                    .0
                    .iter()
                    .fold((0f32, 0f32), |(l, r), f| (l.max(f[0].abs()), r.max(f[1].abs())));
                tracks.push(TrackLevel { track: st.spec.id, peak });
            }
            for (o, v) in out.iter_mut().zip(&sum) {
                *o += v;
            }
        }
        if !self.clicks.is_empty() {
            crate::clicks::add(&self.clicks, self.rate, first, &mut out);
        }
        if self.master != 1.0 {
            out.iter_mut().for_each(|v| *v *= self.master);
        }
        if let Some(levels) = levels {
            levels.extend(tracks);
        }
        out
    }

    /// A track's parts summed from frame `first`, `n` long, before its strip: music turned down
    /// under the voices (when the sequence ducks).
    fn track_sum(&self, st: &Stage, first: f64, n: usize) -> Vec<f32> {
        let mut sum = vec![0f32; n * CHANNELS];
        for &i in &st.parts {
            let p = &self.parts[i];
            if p.spec.ducked && self.duck.is_some() {
                let mut own = vec![0f32; n * CHANNELS];
                self.add(p, first, &mut own);
                self.duck(first, &mut own);
                sum.iter_mut().zip(&own).for_each(|(s, v)| *s += v);
            } else {
                self.add(p, first, &mut sum);
            }
        }
        sum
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
                // (a composition's sound: under its clip's level too)
                let gain_at = |t: u64| {
                    c.gain_at(t) * p.spec.xfade.gain_at(t) * p.spec.outer.as_ref().map_or(1.0, |o| o.gain_at(t))
                };
                g_now = gain_at(t_ms);
                g_next = gain_at((t_ms + 1).min(end));
            }
            let gain = g_now + (g_next - g_now) * (t - t_ms as f64) as f32;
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
            out[i * 2] += l * gain;
            out[i * 2 + 1] += r * gain;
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

/// A track's strip in the mix, as Live's mixer has one: trim (a factor, negative: polarity
/// inverted), mono, its effects in order, its fader (a factor) and its pan (left and right gains).
#[derive(Debug, Clone, PartialEq)]
struct TrackSpec {
    id: Id,
    trim: f32,
    mono: bool,
    gain: f32,
    pan: (f32, f32),
    effects: Vec<crate::sequence::ClipEffect>,
}

/// How far before a jump a track's effects start, so they've settled where it lands (a second:
/// a compressor's release, a delay's echoes, most of a room's reverb).
const SETTLE_S: f64 = 1.0;

/// A track's strip, running: its effects' params, and their state between renders.
struct Stage {
    spec: TrackSpec,
    /// Its parts (indexes into the mix's).
    parts: Vec<usize>,
    params: Vec<lightair_audio::dsp::Params>,
    /// For each effect keyed by another track (a ducker), that track's stage (index into the
    /// mix's).
    keys: Vec<Option<usize>>,
    rate: u32,
    run: Mutex<Option<Run>>,
}

/// A track's effects as they've run: the processors, how far the track's sound has been fed to
/// them (frame), what they've made that hasn't been asked for yet (from frame `ready_from`), and
/// for each keyed effect its key track's strip running alongside (its own state, so the key
/// follows the same stretch).
struct Run {
    chain: Vec<Box<dyn lightair_audio::dsp::Processor>>,
    fed: f64,
    ready_from: f64,
    ready: std::collections::VecDeque<f32>,
    key_runs: Vec<Option<Run>>,
}

/// A keyed effect's key for a stretch: the key track's stage (index), its own running state, the
/// first frame and how many; mono, after the key track's fader (as Live keys it).
type KeyOf<'a> = &'a dyn Fn(usize, &mut Option<Run>, f64, usize) -> Option<Vec<f32>>;

impl Stage {
    fn new(spec: TrackSpec, parts: Vec<usize>, rate: u32, played: bool) -> Stage {
        let params: Vec<lightair_audio::dsp::Params> = spec
            .effects
            .iter()
            .filter_map(|e| {
                if e.kind == crate::plugin_host::KIND {
                    let plugin = crate::plugin_host::load(e.id, &e.settings, rate, played);
                    return Some(lightair_audio::dsp::Params::Plugin(lightair_audio::dsp::PluginParams { plugin }));
                }
                sound::effect_params(e)
            })
            .collect();
        let keys = vec![None; params.len()];
        Stage { spec, parts, params, keys, rate, run: Mutex::new(None) }
    }

    /// Ties each keyed effect to its key track's stage, once every track's is made.
    fn find_keys(&mut self, ids: &[Id]) {
        for (k, p) in self.keys.iter_mut().zip(&self.params) {
            *k = p.sidechain().and_then(|src| ids.iter().position(|id| id.0.as_u128() == src && *id != self.spec.id));
        }
    }

    /// Trim (and polarity) and mono, before the effects.
    fn front(&self, buf: &mut [f32]) {
        let (trim, mono) = (self.spec.trim, self.spec.mono);
        if trim == 1.0 && !mono {
            return;
        }
        for f in buf.as_chunks_mut::<CHANNELS>().0 {
            let (l, r) = if mono { lightair_audio::strip::mono(f[0], f[1]) } else { (f[0], f[1]) };
            (f[0], f[1]) = (l * trim, r * trim);
        }
    }

    /// Fader and pan, after the effects.
    fn back(&self, buf: &mut [f32]) {
        let (g, (pl, pr)) = (self.spec.gain, self.spec.pan);
        if g == 1.0 && pl == 1.0 && pr == 1.0 {
            return;
        }
        for f in buf.as_chunks_mut::<CHANNELS>().0 {
            f[0] *= g * pl;
            f[1] *= g * pr;
        }
    }

    /// The track through its strip from frame `first`, `frames` long, with its own state; `sum`
    /// gives its parts summed for any stretch, `key` a keyed effect's key.
    fn render(&self, first: f64, frames: usize, sum: impl Fn(f64, usize) -> Vec<f32>, key: KeyOf) -> Vec<f32> {
        if self.params.is_empty() {
            let mut b = sum(first, frames);
            self.front(&mut b);
            self.back(&mut b);
            return b;
        }
        let mut run = self.run.lock().unwrap_or_else(|e| e.into_inner());
        self.render_with(&mut run, first, frames, sum, key)
    }

    /// As [`Stage::render`], with the state given (a keyed effect's key track runs with one of
    /// its own).
    fn render_with(
        &self,
        run: &mut Option<Run>,
        first: f64,
        frames: usize,
        sum: impl Fn(f64, usize) -> Vec<f32>,
        key: KeyOf,
    ) -> Vec<f32> {
        if self.params.is_empty() {
            let mut b = sum(first, frames);
            self.front(&mut b);
            self.back(&mut b);
            return b;
        }
        // a render that doesn't follow the last one: the effects start fresh, a little before
        if run.as_ref().is_none_or(|r| (r.ready_from - first).abs() > 1e-6) {
            let chain: Vec<Box<dyn lightair_audio::dsp::Processor>> =
                self.params.iter().map(|p| p.make(self.rate as f32)).collect();
            let latency: usize = chain.iter().map(|p| p.latency()).sum();
            let fed = (first - SETTLE_S * self.rate as f64).max(0.0).floor();
            let key_runs = (0..chain.len()).map(|_| None).collect();
            *run = Some(Run { chain, fed, ready_from: fed - latency as f64, ready: Default::default(), key_runs });
        }
        let Run { chain, fed, ready_from, ready, key_runs } = run.as_mut().expect("made above");
        let want = first + frames as f64;
        let (mut l, mut rr) = (vec![0f32; lightair_audio::MAX_BLOCK], vec![0f32; lightair_audio::MAX_BLOCK]);
        while *ready_from + (ready.len() / CHANNELS) as f64 + 1e-6 < want {
            let n = lightair_audio::MAX_BLOCK;
            let mut block = sum(*fed, n);
            self.front(&mut block);
            for (i, f) in block.as_chunks::<CHANNELS>().0.iter().enumerate() {
                (l[i], rr[i]) = (f[0], f[1]);
            }
            for (j, p) in chain.iter_mut().enumerate() {
                let k = self.keys[j].and_then(|src| key(src, &mut key_runs[j], *fed, n));
                let ctx = lightair_audio::dsp::Ctx { sample_rate: self.rate as f32, key: k.as_deref() };
                p.process(&mut l[..n], &mut rr[..n], &ctx);
            }
            for i in 0..n {
                ready.push_back(l[i]);
                ready.push_back(rr[i]);
            }
            *fed += n as f64;
        }
        // what came before `first` (the settling, the effects' latency) isn't heard
        let skip = ((first - *ready_from).round().max(0.0) as usize).min(ready.len() / CHANNELS);
        ready.drain(..skip * CHANNELS);
        let mut out: Vec<f32> = ready.drain(..(frames * CHANNELS).min(ready.len())).collect();
        out.resize(frames * CHANNELS, 0.0);
        *ready_from = first + frames as f64;
        self.back(&mut out);
        out
    }
}

/// A sound file's length (seconds), read once per file (its size and time: changed, read again).
fn sound_length_s(path: &std::path::Path) -> Option<f64> {
    type Key = (std::path::PathBuf, Option<(u64, Option<std::time::SystemTime>)>);
    static KNOWN: Mutex<Option<HashMap<Key, Option<f64>>>> = Mutex::new(None);
    let stamp = std::fs::metadata(path).ok().map(|m| (m.len(), m.modified().ok()));
    let key = (path.to_path_buf(), stamp);
    let mut known = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
    let known = known.get_or_insert_with(HashMap::new);
    if let Some(l) = known.get(&key) {
        return *l;
    }
    let l = crate::media::contents(path).ok().map(|c| c.duration_ms as f64 / 1000.0).filter(|l| *l > 0.0);
    if known.len() > 512 {
        known.clear();
    }
    known.insert(key, l);
    l
}

/// The sounds inside composition `m` played by its clip `c`, each as a clip of its own on the
/// timeline (its piece of its file, at the composition clip's speed times its rate, its volume and
/// its fades as volume keys) with its file: those the clip's stretch of the composition reaches,
/// a looped one once per time round.
fn inner_clips(m: &Media, c: &Clip) -> Vec<(Clip, std::path::PathBuf)> {
    let Some(info) = &m.composition else { return Vec::new() };
    let speed = c.speed.max(0.05) as f64;
    // the composition's time the clip plays (seconds)
    let (shown_from, shown_to) = (c.in_ms as f64 / 1000.0, c.out_ms as f64 / 1000.0);
    let mut out = Vec::new();
    for a in &info.audio {
        let file = m.path.join(&a.path);
        let rate = if a.rate > 0.0 { a.rate } else { 1.0 };
        let from = a.media_start_s.max(0.0);
        // its whole span in the composition, and how long one time through lasts
        let length = if a.looped || a.duration_s.is_none() { sound_length_s(&file) } else { None };
        let once = length.map(|l| (l - from).max(0.0) / rate).filter(|l| *l > 0.001);
        let span_end = match a.duration_s {
            Some(d) => a.start_s + d.max(0.0),
            None if a.looped => shown_to,
            None => once.map_or(shown_to, |o| a.start_s + o),
        };
        let round = if a.looped { once.unwrap_or(span_end - a.start_s) } else { span_end - a.start_s };
        if round <= 0.001 {
            continue;
        }
        let mut k = ((shown_from - a.start_s) / round).floor().max(0.0);
        loop {
            let begin = a.start_s + k * round;
            if begin >= span_end.min(shown_to) {
                break;
            }
            let (u0, u1) = (begin.max(shown_from), (begin + round).min(span_end).min(shown_to));
            if u1 > u0 + 0.0005 {
                out.push((inner_clip(c, a, (u0, u1), begin, span_end, speed, rate, from), file.clone()));
            }
            if !a.looped {
                break;
            }
            k += 1.0;
        }
    }
    out
}

/// One stretch `u0..u1` of the composition's time of sound `a` (this time round begun at `begin`,
/// its whole span ending at `end`) as a clip on the timeline, inside composition clip `c`.
#[allow(clippy::too_many_arguments)]
fn inner_clip(
    c: &Clip,
    a: &InnerAudio,
    (u0, u1): (f64, f64),
    begin: f64,
    end: f64,
    speed: f64,
    rate: f64,
    from: f64,
) -> Clip {
    let shown_from = c.in_ms as f64 / 1000.0;
    let mut clip = Clip::new(c.media, 0, 0);
    clip.id = c.id;
    clip.start_ms = c.start_ms + ((u0 - shown_from) * 1000.0 / speed).round() as u64;
    clip.in_ms = ((from + (u0 - begin) * rate) * 1000.0).round() as u64;
    clip.out_ms = clip.in_ms + ((u1 - u0) * rate * 1000.0).round().max(1.0) as u64;
    clip.speed = (speed * rate) as f32;
    clip.volume = a.volume.max(0.0) as f32;
    clip.duck = c.duck;
    // its fades (over its whole span, in the composition's time) as volume keys: straight lines
    if a.fade_in_s > 0.0 || a.fade_out_s > 0.0 {
        let level = |u: f64| {
            let fin = if a.fade_in_s > 0.0 { ((u - a.start_s) / a.fade_in_s).clamp(0.0, 1.0) } else { 1.0 };
            let fout = if a.fade_out_s > 0.0 { ((end - u) / a.fade_out_s).clamp(0.0, 1.0) } else { 1.0 };
            (a.volume.max(0.0) * fin * fout) as f32
        };
        let mut at: Vec<f64> = vec![u0, a.start_s + a.fade_in_s, end - a.fade_out_s, u1];
        at.retain(|u| (u0..=u1).contains(u));
        at.sort_by(f64::total_cmp);
        at.dedup_by(|x, y| (*x - *y).abs() < 0.0005);
        clip.volume_keys = at
            .into_iter()
            .map(|u| VolumeKey { at_ms: ((u - u0) * 1000.0 / speed).round() as u64, volume: level(u), bend: 0.0 })
            .collect();
    }
    clip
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

/// A sounding clip as it plays around transitions (lightair-docs plans/transitions.md, sound):
/// at a cut with a transition, on the clip's own picture or its linked picture's, the sound
/// either side cross-fades over the transition's stretch, and a J cut brings the next clip's
/// sound in early (an L cut lets the clip before run on) by the transition's offset.
/// A sound's cross-fades over transitions (timeline ms): faded in over one stretch and out over
/// another, equal-power (sine and cosine), so two sounds cross-fading hold their loudness.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
struct XFade {
    fade_in: Option<(u64, u64)>,
    fade_out: Option<(u64, u64)>,
}

impl XFade {
    fn shift(&mut self, ms: u64) {
        for w in [&mut self.fade_in, &mut self.fade_out].into_iter().flatten() {
            *w = (w.0 + ms, w.1 + ms);
        }
    }

    fn gain_at(&self, t: u64) -> f32 {
        let k = |(s, e): (u64, u64)| ((t.saturating_sub(s)) as f32 / (e - s).max(1) as f32).clamp(0.0, 1.0);
        let q = std::f32::consts::FRAC_PI_2;
        self.fade_in.map_or(1.0, |w| (k(w) * q).sin()) * self.fade_out.map_or(1.0, |w| (k(w) * q).cos())
    }
}

fn across_cuts(seq: SeqRef<'_>, c: &Clip) -> (Clip, XFade) {
    let mut out = c.clone();
    let mut xfade = XFade::default();
    let same = |a: &Clip, b: &Clip| a.id == b.id || (a.link.is_some() && a.link == b.link);
    let pictures =
        || seq.seq.tracks.iter().filter(|t| t.kind == crate::sequence::TrackKind::Video).flat_map(|t| t.clips.iter());
    let grow_end = |out: &mut Clip, ms: u64| {
        out.out_ms += (ms as f64 * out.speed as f64).round() as u64;
    };
    let shift_start = |out: &mut Clip, ms: i64| {
        // earlier (negative, never before its file's start) or later
        let sp = out.speed.max(0.05) as f64;
        let ms = if ms < 0 { -((-ms) as f64).min(out.in_ms as f64 / sp) } else { ms as f64 };
        out.start_ms = (out.start_ms as f64 + ms).max(0.0).round() as u64;
        out.in_ms = (out.in_ms as f64 + ms * sp).max(0.0).round() as u64;
    };
    for v in pictures() {
        let Some(tn) = v.transition else { continue };
        let Some(prev) = seq.before(v.id) else { continue };
        let (s0, e0) = tn.window(v.start_ms);
        // how far the sound after the cut can start early: as much of its file as there is
        // before its in point (the least of its picture's and its sound's)
        let room = seq
            .seq
            .tracks
            .iter()
            .flat_map(|t| t.clips.iter())
            .filter(|x| same(v, x) && x.start_ms == v.start_ms)
            .map(|x| (x.in_ms as f64 / x.speed.max(0.05) as f64) as u64)
            .min()
            .unwrap_or(0);
        // a J cut leads by no more than that, so no gap opens before it
        let off = match tn.sound.offset_ms {
            o if o < 0 => -(((-o) as u64).min(room) as i64),
            o => o,
        };
        // it's the clip after the cut
        if same(v, c) && c.start_ms == v.start_ms {
            if off != 0 {
                shift_start(&mut out, off);
            }
            if tn.sound.crossfade {
                let early = v.start_ms.saturating_sub(s0);
                shift_start(&mut out, -(early as i64));
                // over what it overlaps (all of the transition when there's room before it)
                xfade.fade_in = Some((out.start_ms, e0.max(out.start_ms + 1)));
            }
        }
        // it's the clip before the cut
        if same(prev, c) && c.end_ms() == v.start_ms {
            if off > 0 {
                grow_end(&mut out, off as u64);
            } else if off < 0 {
                out.out_ms =
                    out.out_ms.saturating_sub(((-off) as f64 * out.speed as f64).round() as u64).max(out.in_ms + 1);
            }
            if tn.sound.crossfade {
                grow_end(&mut out, e0.saturating_sub(v.start_ms));
                xfade.fade_out = Some((s0, e0.max(s0 + 1)));
            }
        }
    }
    (out, xfade)
}
