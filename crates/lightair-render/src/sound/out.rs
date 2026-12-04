//! The sequence's sound as it's delivered (an export's sound track, speech recognition's input):
//! the mix over a stretch of time, made mono when asked, at the rate asked (the sinc
//! resampler), brought to a loudness, given piece after piece in order, each piece straight
//! after the last to the sample.
//!
//! Brought to a loudness (ITU-R BS.1770, EBU R128), measured on what's delivered (after the
//! mono mix and the rate change): the whole stretch measured once, then turned up or down by a
//! single gain. When that gain would push the true peak over the ceiling, the true-peak limiter
//! holds it, the result is measured again and the gain made up by what the limiter took, until
//! it lands within [`crate::loudness::TOLERANCE_LU`]. Only then is anything given out, so a
//! writer streaming it (an encoder) gets the final sound in one pass.

use std::path::{Path, PathBuf};

use super::RATE;
use super::resample::{Quality, Resample};
use crate::loudness::{self, Loudness, Meter, Normalize};
use crate::media::MediaError;
use crate::mix::Mix;
use crate::sequence::SeqRef;

/// How sound is delivered: samples a second, and channels (1 or 2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Format {
    pub rate: u32,
    pub channels: u16,
}

impl Format {
    /// What speech recognition takes: 16 kHz mono.
    pub const SPEECH: Format = Format { rate: 16_000, channels: 1 };
    /// The mix as it is: 48 kHz stereo.
    pub const MIX: Format = Format { rate: RATE, channels: 2 };

    /// What an export's settings ask for; `None` when it has no sound.
    pub fn of_export(s: &crate::exporter::ExportSettings) -> Option<Format> {
        let codec = s.audio.filter(|_| s.container.has_audio())?;
        // Opus is 48 kHz only
        let rate =
            if codec == crate::exporter::AudioCodec::Opus { 48_000 } else { s.sample_rate.clamp(8_000, 192_000) };
        Some(Format { rate, channels: s.channels.clamp(1, 2) as u16 })
    }
}

/// A loudness to bring sound to (LUFS), its true peak held under a ceiling (dBTP).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Target {
    pub lufs: f32,
    pub ceiling_db: f32,
}

impl Target {
    /// What an export's settings ask for; `None`: as mixed.
    pub fn of_export(s: &crate::exporter::ExportSettings) -> Option<Target> {
        let lufs = s.loudness.lufs()?;
        let lossy = s.audio.is_some_and(|a| a.lossy());
        Some(Target { lufs, ceiling_db: if lossy { loudness::LOSSY_CEILING_DB } else { loudness::CEILING_DB } })
    }
}

/// Mix frames rendered at a time.
const BLOCK: usize = RATE as usize / 10;

/// One run through the stretch.
struct Pass {
    /// The next mix frame to render.
    mix_at: u64,
    resample: Resample,
    /// Stereo at the delivered rate, before any gain (mono: the same on both sides), from
    /// delivered frame `raw_start`.
    raw: Vec<f32>,
    raw_start: u64,
    /// Delivered frames made so far, and what's made but not given yet.
    made: u64,
    ready: Vec<f32>,
    meter: Meter,
}

/// A sequence's sound over a stretch, delivered in a format, read in order.
pub struct SoundOut {
    mix: Mix,
    /// The stretch's first frame in the mix.
    first: u64,
    /// Delivered frames in all.
    frames: u64,
    format: Format,
    normalize: Option<Normalize>,
    /// The loudness before normalising (when it was asked for).
    before: Option<Loudness>,
    pass: Pass,
}

impl SoundOut {
    /// The sound of `seq` over `from_ms..to_ms` (clamped to its length) in `format`, brought to
    /// `target` when one is given (measured here, over the whole stretch, before this returns);
    /// `None` when nothing in it makes a sound.
    pub fn new(
        seq: SeqRef<'_>,
        (from_ms, to_ms): (u64, u64),
        format: Format,
        target: Option<Target>,
    ) -> Result<Option<SoundOut>, MediaError> {
        let Some(mix) = Mix::new(seq, RATE)? else { return Ok(None) };
        let to_ms = to_ms.min(seq.duration_ms());
        let from_ms = from_ms.min(to_ms);
        let format = Format { rate: format.rate.max(1), channels: format.channels.clamp(1, 2) };
        let mut out = SoundOut {
            first: from_ms * RATE as u64 / 1000,
            frames: (to_ms - from_ms) * format.rate as u64 / 1000,
            pass: Self::pass(format, 0),
            mix,
            format,
            normalize: None,
            before: None,
        };
        if let Some(t) = target {
            let before = out.measure(None);
            out.normalize = before.normalize_under(t.lufs, t.ceiling_db);
            out.before = Some(before);
            // the limiter took some loudness: made up by iterating gain, limit, measure on the
            // gain (secant steps, a bounded number of passes), and the closest gain kept
            if let Some(mut n) = out.normalize.filter(|n| n.limit) {
                let mut tried: Vec<(f32, f32)> = Vec::new(); // (gain dB, loudness after)
                let mut best: Option<(f32, f32)> = None; // (error, gain)
                for _ in 0..12 {
                    let Some(after) = out.measure(Some(n)).integrated else { break };
                    let err = t.lufs - after;
                    if best.is_none_or(|(e, _)| err.abs() < e) {
                        best = Some((err.abs(), n.gain_db));
                    }
                    if err.abs() <= loudness::TOLERANCE_LU * 0.5 {
                        break;
                    }
                    tried.push((n.gain_db, after));
                    // the limiter takes back part of each dB added: the slope of loudness on gain
                    // is between 0 and 1, from the last two passes when they say it
                    let slope = match tried.as_slice() {
                        [.., (g0, l0), (g1, l1)] if (g1 - g0).abs() > 1e-4 => ((l1 - l0) / (g1 - g0)).clamp(0.05, 1.0),
                        _ => 1.0,
                    };
                    n.gain_db = (n.gain_db + err / slope).clamp(-40.0, 60.0);
                }
                if let Some((_, gain)) = best {
                    n.gain_db = gain;
                    out.normalize = Some(n);
                }
            }
        }
        out.pass = Self::pass(format, out.first);
        Ok(Some(out))
    }

    fn pass(format: Format, first: u64) -> Pass {
        Pass {
            mix_at: first,
            resample: Resample::new(RATE, format.rate, 2, Quality::Best),
            raw: Vec::new(),
            raw_start: 0,
            made: 0,
            ready: Vec::new(),
            meter: Meter::new(format.rate),
        }
    }

    /// The whole stretch through `n`, measured (nothing given out).
    fn measure(&mut self, n: Option<Normalize>) -> Loudness {
        let keep = self.normalize;
        self.normalize = n;
        self.pass = Self::pass(self.format, self.first);
        while self.pass.made < self.frames {
            self.make();
            self.pass.ready.clear();
        }
        self.normalize = keep;
        self.pass.meter.loudness()
    }

    pub fn format(&self) -> Format {
        self.format
    }

    /// Delivered frames in all.
    pub fn frames(&self) -> u64 {
        self.frames
    }

    /// The loudness it was measured at before it was brought to its target (`None`: no target).
    pub fn loudness_before(&self) -> Option<Loudness> {
        self.before
    }

    /// The loudness of what's been given so far.
    pub fn loudness(&self) -> Loudness {
        self.pass.meter.loudness()
    }

    /// The next piece, at most `max_frames` long: interleaved in its format, straight after the
    /// last piece. `None` once it's all been given.
    pub fn read(&mut self, max_frames: usize) -> Option<Vec<f32>> {
        let c = self.format.channels as usize;
        while self.pass.ready.is_empty() && self.pass.made < self.frames {
            self.make();
        }
        if self.pass.ready.is_empty() {
            return None;
        }
        let n = (max_frames.max(1) * c).min(self.pass.ready.len());
        Some(self.pass.ready.drain(..n).collect())
    }

    /// Stereo at the delivered rate up to delivered frame `until` (the mix past the stretch, or
    /// silence past the sequence, where the limiter looks ahead).
    fn fill(&mut self, until: u64) {
        let mono = self.format.channels == 1;
        let p = &mut self.pass;
        while p.raw_start + ((p.raw.len() / 2) as u64) < until {
            let mut piece = self.mix.render_at(p.mix_at, BLOCK);
            p.mix_at += BLOCK as u64;
            if mono {
                for f in piece.as_chunks_mut::<2>().0 {
                    let m = 0.5 * (f[0] + f[1]);
                    *f = [m, m];
                }
            }
            p.resample.push(&piece, &mut p.raw);
        }
    }

    /// Makes up to a second more of what's delivered, measured, into `ready`.
    fn make(&mut self) {
        let rate = self.format.rate;
        let at = self.pass.made;
        let count = (self.frames - at).min(rate as u64) as usize;
        let lead_max = rate as u64 * 3 / 10;
        let stereo = match self.normalize {
            Some(n) if n.limit => {
                let tail = loudness::limiter_tail(rate);
                self.fill(at + count as u64 + tail as u64);
                let p = &self.pass;
                // a third of a second before settles the limiter; its look-ahead after
                let lead = (at - p.raw_start).min(lead_max) as usize;
                let from = (at - p.raw_start) as usize - lead;
                let v = &p.raw[from * 2..(from + lead + count + tail) * 2];
                loudness::limit(v, n.gain(), n.ceiling_db, rate, lead, count)
            }
            n => {
                self.fill(at + count as u64);
                let p = &self.pass;
                let from = (at - p.raw_start) as usize;
                let g = n.map_or(1.0, |n| n.gain());
                p.raw[from * 2..(from + count) * 2].iter().map(|v| v * g).collect()
            }
        };
        let p = &mut self.pass;
        p.made += count as u64;
        // what the next second's lead needs is kept
        let keep_from = p.made.saturating_sub(lead_max).max(p.raw_start);
        p.raw.drain(..((keep_from - p.raw_start) as usize * 2).min(p.raw.len()));
        p.raw_start = keep_from;
        if self.format.channels == 1 {
            let mono: Vec<f32> = stereo.as_chunks::<2>().0.iter().map(|f| f[0]).collect();
            // measured as one channel
            p.meter.push(&mono.iter().flat_map(|m| [*m, 0.0]).collect::<Vec<f32>>());
            p.ready.extend(mono);
        } else {
            p.meter.push(&stereo);
            p.ready.extend(stereo);
        }
    }
}

/// How samples are written into a WAV.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Samples {
    /// 32-bit float (what an encoder reads: nothing lost, peaks over full scale kept).
    Float,
    /// 16-bit (what speech recognition reads), rounded and clipped.
    Int16,
}

/// Writes `sound` into the WAV `out` (whole, then put in place). The loudness it ended at.
pub fn write(sound: &mut SoundOut, out: &Path, samples: Samples) -> Result<Loudness, MediaError> {
    if let Some(d) = out.parent() {
        std::fs::create_dir_all(d)?;
    }
    let spec = hound::WavSpec {
        channels: sound.format.channels,
        sample_rate: sound.format.rate,
        bits_per_sample: if samples == Samples::Float { 32 } else { 16 },
        sample_format: if samples == Samples::Float { hound::SampleFormat::Float } else { hound::SampleFormat::Int },
    };
    let part = super::part_beside(out);
    let wav_err = |e: hound::Error| MediaError::Failed(format!("couldn't write the sound: {e}"));
    let result = (|| {
        let mut w = hound::WavWriter::create(&part, spec).map_err(wav_err)?;
        while let Some(piece) = sound.read(RATE as usize) {
            for v in piece {
                match samples {
                    Samples::Float => w.write_sample(v),
                    Samples::Int16 => w.write_sample((v * 32_767.0).round().clamp(-32_768.0, 32_767.0) as i16),
                }
                .map_err(wav_err)?;
            }
        }
        w.finalize().map_err(wav_err)?;
        std::fs::rename(&part, out)?;
        Ok(sound.loudness())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    result
}

/// The sequence's sound over `range` in `format` (brought to `target` when one is given),
/// written into a WAV in the cache; `None` when it makes none. The caller removes the file.
pub fn into_cache(
    seq: SeqRef<'_>,
    range: (u64, u64),
    format: Format,
    target: Option<Target>,
) -> Result<Option<PathBuf>, MediaError> {
    let Some(mut sound) = SoundOut::new(seq, range, format, target)? else { return Ok(None) };
    let wav = super::cache().join(format!("export-{}.wav", lightair_model::Id::new()));
    write(&mut sound, &wav, Samples::Float)?;
    Ok(Some(wav))
}

/// The sequence's sound over `range` as an export asks for it (its rate, its channels, its
/// loudness), in a WAV in the cache ([`into_cache`]); `None` when the export has no sound or
/// the sequence makes none.
pub fn for_export(
    seq: SeqRef<'_>,
    range: (u64, u64),
    settings: &crate::exporter::ExportSettings,
) -> Result<Option<PathBuf>, MediaError> {
    let Some(format) = Format::of_export(settings) else { return Ok(None) };
    into_cache(seq, range, format, Target::of_export(settings))
}

/// What FFmpeg's encoder is given for a sound made here (the WAV, read as it is): its inputs
/// and the sound's filter (`None`: no sound).
pub fn encoder_input(wav: Option<&Path>) -> (Vec<PathBuf>, Option<String>) {
    match wav {
        Some(w) => (vec![w.to_path_buf()], Some("[1:a]anull[aout]".to_string())),
        None => (Vec::new(), None),
    }
}

/// A stretch of one of a file's audio tracks (`from_ms..to_ms`), played backwards, into the WAV
/// `out` (stereo float at [`RATE`]): read ten seconds at a time from the end.
pub fn reversed(file: &Path, track: Option<u32>, (from_ms, to_ms): (u64, u64), out: &Path) -> Result<(), MediaError> {
    if let Some(d) = out.parent() {
        std::fs::create_dir_all(d)?;
    }
    let (first, last) = (from_ms * RATE as u64 / 1000, to_ms * RATE as u64 / 1000);
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: RATE,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let part = super::part_beside(out);
    let wav_err = |e: hound::Error| MediaError::Failed(format!("couldn't write the sound: {e}"));
    let result = (|| {
        let mut w = hound::WavWriter::create(&part, spec).map_err(wav_err)?;
        let step = 10 * RATE as u64;
        let mut end = last;
        while end > first {
            let start = end.saturating_sub(step).max(first);
            let mut piece = super::decode_range(file, track, RATE, 2, start, (end - start) as usize)?;
            // (a file shorter than asked: silence where it ends)
            piece.resize((end - start) as usize * 2, 0.0);
            for f in piece.as_chunks::<2>().0.iter().rev() {
                w.write_sample(f[0]).map_err(wav_err)?;
                w.write_sample(f[1]).map_err(wav_err)?;
            }
            end = start;
        }
        w.finalize().map_err(wav_err)?;
        std::fs::rename(&part, out)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    result
}
