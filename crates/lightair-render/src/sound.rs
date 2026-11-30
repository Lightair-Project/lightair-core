//! A sequence's sound (docs/plans/video-editor.md, phase 4): every clip's sound cut, sped,
//! faded, shaped by its volume keys, through its track's fader and pan, and mixed (as an FFmpeg
//! filter, for the export and the player), music ducked under voices as the sequence's ducking
//! says, then the master fader; each clip's voice clean-up and effects chain (its own, then its
//! track's) made offline by the audio engine and cached; loudness measured; waveforms.

use std::hash::{Hash, Hasher};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;

use lightair_audio::dsp::Params;

use crate::loudness::{Loudness, Meter, Normalize, TOLERANCE_LU};
use crate::media::{self, MediaError};
use crate::sequence::{Clip, ClipEffect, MediaKind, SeqRef, Track, TrackKind, VoiceClean};

/// The rate sound is decoded, cleaned and played at.
pub const RATE: u32 = 48_000;
/// Waveform columns per second.
pub const PEAKS_PER_SECOND: u32 = 100;

static CACHE: OnceLock<PathBuf> = OnceLock::new();

/// Where cleaned voices are kept (the app sets its data folder's cache; a temporary folder
/// otherwise). Set once, before any sound is made.
pub fn set_cache(dir: PathBuf) {
    let _ = CACHE.set(dir);
}

/// A name for a file being written beside `path`, unique to this process and this write, so
/// two threads making the same file can't write into one another's (each then renames its own
/// into place, whole).
pub(crate) fn part_beside(path: &Path) -> PathBuf {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let name = path.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
    path.with_file_name(format!(".{name}.{}-{n}.part", std::process::id()))
}

/// The cache folder (cleaned voices, proxies).
pub fn cache() -> PathBuf {
    CACHE.get().cloned().unwrap_or_else(|| std::env::temp_dir().join("lightair-sound"))
}

/// A file's sound, decoded: interleaved f32 with `channels` at `rate`.
pub fn decode(path: &Path, rate: u32, channels: u32) -> Result<Vec<f32>, MediaError> {
    decode_track(path, None, rate, channels)
}

/// One of a file's audio tracks (`None`: its first), decoded (through the media backend).
pub fn decode_track(path: &Path, track: Option<u32>, rate: u32, channels: u32) -> Result<Vec<f32>, MediaError> {
    media::backend().audio(path, track, rate, channels)
}

/// A stretch of an audio track through the media backend: `frames` frames from frame `from`
/// (both at `rate`).
pub fn decode_range(
    path: &Path,
    track: Option<u32>,
    rate: u32,
    channels: u32,
    from: u64,
    frames: usize,
) -> Result<Vec<f32>, MediaError> {
    media::backend().audio_range(path, track, rate, channels, from, frames)
}

/// FFmpeg's decoding of a stretch of an audio track. It's sought to a fifth of a second before
/// the stretch and that lead-in dropped: a compressed track's decoder (AAC's overlapping frames)
/// needs a moment after a seek to give what decoding from the start would. From the start, no seek
/// at all (even a seek to 0 changes the first second's decoding).
pub(crate) fn ffmpeg_decode_range(
    path: &Path,
    track: Option<u32>,
    rate: u32,
    channels: u32,
    from: u64,
    frames: usize,
) -> Result<Vec<f32>, MediaError> {
    let lead = from.min(rate as u64 / 5);
    let start = from - lead;
    let map = format!("0:a:{}", track.unwrap_or(0));
    let length = format!("{:.6}", (lead as f64 + frames as f64) / rate as f64 + 0.05);
    // a fast seek to a second before `start` (FFmpeg 9 lands a seek into AAC a frame late, 896
    // samples at 48 kHz), then FFmpeg's own sample-exact seek over the rest
    let exact = start.min(rate as u64);
    let coarse = start - exact;
    let mut cmd = media::command(media::ffmpeg()?);
    cmd.args(["-v", "error"]);
    if coarse > 0 {
        cmd.args(["-ss", &format!("{:.6}", coarse as f64 / rate as f64)]);
    }
    cmd.arg("-i").arg(path);
    if exact > 0 {
        cmd.args(["-ss", &format!("{:.6}", exact as f64 / rate as f64)]);
    }
    let mut child = cmd
        .args(["-t", &length, "-map", &map, "-f", "f32le", "-ac", &channels.to_string(), "-ar", &rate.to_string(), "-"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut bytes = Vec::new();
    child.stdout.take().ok_or_else(|| MediaError::Failed("no output".into()))?.read_to_end(&mut bytes)?;
    if !child.wait()?.success() && bytes.is_empty() {
        return Err(MediaError::Unreadable(path.to_path_buf()));
    }
    let c = channels as usize;
    let samples: Vec<f32> = bytes.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect();
    let skip = (lead as usize * c).min(samples.len());
    Ok(samples[skip..(skip + frames * c).min(samples.len())].to_vec())
}

/// FFmpeg's decoding of an audio track (its media backend's).
pub(crate) fn ffmpeg_decode_track(
    path: &Path,
    track: Option<u32>,
    rate: u32,
    channels: u32,
) -> Result<Vec<f32>, MediaError> {
    let map = format!("0:a:{}", track.unwrap_or(0));
    let mut child = media::command(media::ffmpeg()?)
        .args(["-v", "error", "-i"])
        .arg(path)
        .args(["-map", &map, "-f", "f32le", "-ac", &channels.to_string(), "-ar", &rate.to_string(), "-"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut bytes = Vec::new();
    child.stdout.take().ok_or_else(|| MediaError::Failed("no output".into()))?.read_to_end(&mut bytes)?;
    if !child.wait()?.success() && bytes.is_empty() {
        return Err(MediaError::Unreadable(path.to_path_buf()));
    }
    Ok(bytes.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect())
}

/// A file's waveform: the loudest sample in each 1/[`PEAKS_PER_SECOND`] of a second (0..1).
pub fn peaks(path: &Path) -> Result<Vec<f32>, MediaError> {
    peaks_of(path, None)
}

/// One of a file's audio tracks' waveform.
pub fn peaks_of(path: &Path, track: Option<u32>) -> Result<Vec<f32>, MediaError> {
    const R: u32 = 8_000;
    let samples = decode_track(path, track, R, 1)?;
    Ok(samples
        .chunks((R / PEAKS_PER_SECOND) as usize)
        .map(|c| c.iter().fold(0f32, |m, s| m.max(s.abs())).min(1.0))
        .collect())
}

/// The waveform of sounds played together: theirs added up, as they're mixed.
pub fn combine(peaks: &[&[f32]]) -> Vec<f32> {
    let n = peaks.iter().map(|p| p.len()).max().unwrap_or(0);
    (0..n).map(|i| peaks.iter().map(|p| p.get(i).copied().unwrap_or(0.0)).sum::<f32>().min(1.0)).collect()
}

/// Writes interleaved stereo f32 as a WAV.
pub fn write_wav(out: &Path, stereo: &[f32], rate: u32) -> std::io::Result<()> {
    if let Some(d) = out.parent() {
        std::fs::create_dir_all(d)?;
    }
    let data = (stereo.len() * 4) as u32;
    let mut f = std::io::BufWriter::new(std::fs::File::create(out)?);
    f.write_all(b"RIFF")?;
    f.write_all(&(36 + data).to_le_bytes())?;
    f.write_all(b"WAVEfmt ")?;
    f.write_all(&16u32.to_le_bytes())?;
    // IEEE float, 2 channels
    f.write_all(&3u16.to_le_bytes())?;
    f.write_all(&2u16.to_le_bytes())?;
    f.write_all(&rate.to_le_bytes())?;
    f.write_all(&(rate * 8).to_le_bytes())?;
    f.write_all(&8u16.to_le_bytes())?;
    f.write_all(&32u16.to_le_bytes())?;
    f.write_all(b"data")?;
    f.write_all(&data.to_le_bytes())?;
    for s in stereo {
        f.write_all(&s.to_le_bytes())?;
    }
    f.flush()
}

/// The audio engine's effects a clip or a track can have (all made offline: ducking, which
/// listens to another track, and hosted plugins can't be).
pub const SOUND_EFFECTS: &[&str] = &[
    "audio.voice",
    "audio.noise",
    "audio.eq",
    "audio.compressor",
    "audio.gate",
    "audio.deesser",
    "audio.limiter",
    "audio.gain",
    "audio.reverb",
    "audio.delay",
    "audio.pitch",
];

/// An effect's settings as the audio engine's (its kind's defaults where a setting is missing);
/// `None` for a kind not in [`SOUND_EFFECTS`].
pub fn effect_params(e: &ClipEffect) -> Option<Params> {
    use lightair_audio::dsp::*;
    if !SOUND_EFFECTS.contains(&e.kind.as_str()) {
        return None;
    }
    let mut s = lightair_model::catalog::def(&e.kind)?.defaults();
    for (k, v) in &e.settings {
        s.insert(k.clone(), v.clone());
    }
    let num = |k: &str, d: f32| s.get(k).and_then(|v| v.as_f64()).map_or(d, |v| v as f32);
    let flag = |k: &str, d: bool| s.get(k).and_then(|v| v.as_bool()).unwrap_or(d);
    Some(match e.kind.as_str() {
        "audio.voice" => Params::Voice(VoiceParams {
            amount: num("amount", 0.5).clamp(0.0, 1.0),
            podcast: num("character", 0.0) >= 0.5 || flag("podcast", false),
            noise: flag("noise", true),
            gate: flag("gate", true),
            deess: flag("deess", true),
            eq: flag("eq", true),
            compress: flag("compress", true),
            limit: flag("limit", true),
        }),
        "audio.noise" => Params::Noise(NoiseParams {
            strength: num("strength", 1.0).clamp(0.0, 1.0),
            vad_threshold: num("vad_threshold", 0.0).clamp(0.0, 0.95),
            model: if num("model", 0.0) as i64 == lightair_model::catalog::NOISE_ISOLATION {
                NoiseModel::Isolation
            } else {
                NoiseModel::Light
            },
        }),
        "audio.eq" => {
            let mut p = EqParams::default();
            for (i, b) in p.bands.iter_mut().enumerate() {
                let n = i + 1;
                let slope = (num(&format!("b{n}_slope"), 24.0) as u8).clamp(12, 48);
                let kind = s.get(&format!("b{n}_type")).and_then(|v| v.as_str()).unwrap_or("bell");
                *b = Band {
                    on: flag(&format!("b{n}_on"), false),
                    kind: match kind {
                        "hp" => BandKind::HighPass(slope),
                        "lp" => BandKind::LowPass(slope),
                        "ls" => BandKind::LowShelf,
                        "hs" => BandKind::HighShelf,
                        "notch" => BandKind::Notch,
                        _ => BandKind::Bell,
                    },
                    freq: num(&format!("b{n}_freq"), 1000.0).clamp(20.0, 20_000.0),
                    gain_db: num(&format!("b{n}_gain"), 0.0).clamp(-24.0, 24.0),
                    q: num(&format!("b{n}_q"), 0.9).clamp(0.1, 10.0),
                };
            }
            p.output_db = num("output_db", 0.0);
            Params::Eq(p)
        }
        "audio.compressor" => Params::Compressor(CompressorParams {
            threshold_db: num("threshold_db", -18.0),
            ratio: num("ratio", 3.0).max(1.0),
            knee_db: num("knee_db", 6.0),
            attack_ms: num("attack_ms", 10.0),
            release_ms: num("release_ms", 120.0),
            makeup_db: num("makeup_db", 0.0),
            auto_makeup: flag("auto_makeup", true),
            mix: num("mix", 1.0).clamp(0.0, 1.0),
            sidechain_hpf: num("sidechain_hpf", 80.0),
        }),
        "audio.gate" => Params::Gate(GateParams {
            threshold_db: num("threshold_db", -45.0),
            range_db: num("range_db", 40.0).max(0.0),
            ratio: num("ratio", 10.0).max(1.0),
            attack_ms: num("attack_ms", 1.0),
            hold_ms: num("hold_ms", 80.0),
            release_ms: num("release_ms", 150.0),
            hysteresis_db: num("hysteresis_db", 4.0),
        }),
        "audio.deesser" => Params::DeEsser(DeEsserParams {
            freq: num("freq", 6000.0),
            threshold_db: num("threshold_db", -30.0),
            range_db: num("range_db", 8.0).max(0.0),
            split: flag("split", true),
            listen: flag("listen", false),
        }),
        "audio.limiter" => Params::Limiter(LimiterParams {
            ceiling_db: num("ceiling_db", -1.0),
            release_ms: num("release_ms", 80.0),
            input_db: num("input_db", 0.0),
        }),
        "audio.gain" => Params::Gain(GainParams {
            db: num("db", 0.0),
            invert: flag("invert", false),
            mono: flag("mono", false),
            swap: flag("swap", false),
        }),
        "audio.reverb" => Params::Reverb(ReverbParams {
            size: num("size", 0.5),
            damping: num("damping", 0.5),
            pre_delay_ms: num("pre_delay_ms", 15.0),
            width: num("width", 1.0),
            mix: num("mix", 0.25),
        }),
        "audio.delay" => Params::Delay(DelayParams {
            time_ms: num("time_ms", 350.0),
            feedback: num("feedback", 0.35).clamp(0.0, 0.95),
            tone_hz: num("tone_hz", 6000.0),
            ping_pong: flag("ping_pong", false),
            mix: num("mix", 0.25),
        }),
        "audio.pitch" => Params::Pitch(PitchParams {
            semitones: num("semitones", 0.0).clamp(-12.0, 12.0),
            robot: flag("robot", false),
            mix: num("mix", 1.0).clamp(0.0, 1.0),
        }),
        _ => return None,
    })
}

/// What's done to a clip's sound before it's mixed, offline: its voice clean-up, then its own
/// effects, then its track's (those switched on, of the kinds in [`SOUND_EFFECTS`]).
#[derive(Debug, Clone, PartialEq)]
pub struct Chain {
    pub voice: Option<VoiceClean>,
    pub effects: Vec<ClipEffect>,
}

impl Chain {
    pub fn of(track: &Track, c: &Clip) -> Chain {
        Chain {
            voice: c.voice,
            effects: c
                .audio_effects
                .iter()
                .chain(&track.audio_effects)
                .filter(|e| e.on && effect_params(e).is_some())
                .cloned()
                .collect(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.voice.is_none() && self.effects.is_empty()
    }

    /// The audio engine's params, in order. Voice isolation isn't among them: it runs first, over
    /// the whole file ([`Chain::isolates`]).
    pub fn params(&self) -> Vec<Params> {
        use lightair_audio::dsp::{NoiseModel, VoiceParams};
        let voice = self.voice.map(|v| {
            Params::Voice(VoiceParams {
                amount: v.amount.clamp(0.0, 1.0),
                podcast: v.podcast,
                noise: !v.isolate,
                ..VoiceParams::default()
            })
        });
        voice
            .into_iter()
            .chain(self.effects.iter().filter_map(effect_params))
            .filter(|p| !matches!(p, Params::Noise(n) if n.model == NoiseModel::Isolation))
            .collect()
    }

    /// Whether the sound goes through the voice isolator first: voice clean-up asks for it, or a
    /// Noise suppression effect set to Voice isolation does.
    pub fn isolates(&self) -> bool {
        use lightair_audio::dsp::NoiseModel;
        self.voice.is_some_and(|v| v.isolate)
            || self
                .effects
                .iter()
                .filter_map(effect_params)
                .any(|p| matches!(p, Params::Noise(n) if n.model == NoiseModel::Isolation))
    }

    /// What names its result: the settings, not the effects' ids (copies share what's made).
    fn hash_into(&self, h: &mut impl Hasher) {
        if let Some(v) = self.voice {
            ((v.amount * 100.0).round() as i32).hash(h);
            v.podcast.hash(h);
            v.isolate.hash(h);
        }
        for e in &self.effects {
            e.kind.hash(h);
            serde_json::to_string(&e.settings).unwrap_or_default().hash(h);
        }
    }
}

/// Where one of a file's audio tracks run through `chain` is kept (named by the file, its size
/// and time, and the chain's settings).
pub fn processed_path(file: &Path, track: Option<u32>, chain: &Chain) -> PathBuf {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    file.hash(&mut h);
    track.hash(&mut h);
    if let Ok(m) = std::fs::metadata(file) {
        m.len().hash(&mut h);
        m.modified().ok().hash(&mut h);
    }
    chain.hash_into(&mut h);
    cache().join(format!("sound-{:016x}.wav", h.finish()))
}

/// Runs one of a file's audio tracks through `chain` into `out` (a WAV), in time with the
/// original and as long (the effects' delays made up; a reverb's tail past the end cut).
pub fn process_track(file: &Path, track: Option<u32>, chain: &Chain, out: &Path) -> Result<(), MediaError> {
    use lightair_audio::dsp::Ctx;
    let mut audio = decode_track(file, track, RATE, 2)?;
    if chain.isolates() {
        isolate_voice(&mut audio)?;
    }
    let mut chain: Vec<Box<dyn lightair_audio::dsp::Processor>> =
        chain.params().iter().map(|p| p.make(RATE as f32)).collect();
    let ctx = Ctx { sample_rate: RATE as f32, key: None };
    let lat: usize = chain.iter().map(|p| p.latency()).sum();
    let frames_in = audio.len() / 2;
    // its delay made up: silence after, the same length cut from the front
    audio.extend(std::iter::repeat_n(0.0, lat * 2));
    let frames = audio.len() / 2;
    let mut l = vec![0f32; lightair_audio::MAX_BLOCK];
    let mut r = vec![0f32; lightair_audio::MAX_BLOCK];
    let mut at = 0;
    while at < frames {
        let n = (frames - at).min(lightair_audio::MAX_BLOCK);
        for i in 0..n {
            l[i] = audio[(at + i) * 2];
            r[i] = audio[(at + i) * 2 + 1];
        }
        for p in &mut chain {
            p.process(&mut l[..n], &mut r[..n], &ctx);
        }
        for i in 0..n {
            audio[(at + i) * 2] = l[i];
            audio[(at + i) * 2 + 1] = r[i];
        }
        at += n;
    }
    let part = part_beside(out);
    write_wav(&part, &audio[(lat * 2).min(audio.len())..][..frames_in * 2], RATE)?;
    std::fs::rename(&part, out)?;
    Ok(())
}

/// Keeps only the voice of interleaved stereo `audio` at [`RATE`]: the offline voice isolator
/// over its mono mix, the result on both channels.
fn isolate_voice(audio: &mut [f32]) -> Result<(), MediaError> {
    let model = lightair_isolate::shared::offline().map_err(|e| MediaError::Isolation(e.to_string()))?;
    let mono: Vec<f32> = audio.as_chunks::<2>().0.iter().map(|f| 0.5 * (f[0] + f[1])).collect();
    let voice = model.isolate(&mono, |_| {}).map_err(|e| MediaError::Isolation(e.to_string()))?;
    for (f, v) in audio.as_chunks_mut::<2>().0.iter_mut().zip(voice) {
        f[0] = v;
        f[1] = v;
    }
    Ok(())
}

/// A source to run through a chain, offline.
#[derive(Debug, Clone, PartialEq)]
pub struct SoundJob {
    pub file: PathBuf,
    pub track: Option<u32>,
    pub chain: Chain,
    /// A ramped clip's piece of the source (through its chain, made first), stretched along its
    /// speed curve with its pitch kept, for the FFmpeg graph (which can't vary its tempo). The
    /// Rust mix stretches as it plays and needs none.
    pub ramp: Option<Clip>,
}

impl SoundJob {
    /// Where its result goes.
    pub fn out(&self) -> PathBuf {
        match &self.ramp {
            Some(c) => ramp_path(&self.file, self.track, &self.chain, c),
            None => processed_path(&self.file, self.track, &self.chain),
        }
    }

    /// Makes it.
    pub fn make(&self) -> Result<(), MediaError> {
        let Some(c) = &self.ramp else { return process_track(&self.file, self.track, &self.chain, &self.out()) };
        // from the chain's result when there is one
        let (file, track) = if self.chain.is_empty() {
            (self.file.clone(), self.track)
        } else {
            let made = processed_path(&self.file, self.track, &self.chain);
            if !made.is_file() {
                process_track(&self.file, self.track, &self.chain, &made)?;
            }
            (made, None)
        };
        let source = decode_track(&file, track, RATE, 2)?;
        let out = self.out();
        let part = part_beside(&out);
        write_wav(&part, &crate::mix::stretch_clip(&source, c, RATE), RATE)?;
        std::fs::rename(&part, out)?;
        Ok(())
    }
}

/// Where a ramped clip's sound from one of a file's audio tracks (through `chain`) is kept:
/// named by the file, the chain and the clip's piece and speed curve.
pub fn ramp_path(file: &Path, track: Option<u32>, chain: &Chain, c: &Clip) -> PathBuf {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    processed_path(file, track, chain).hash(&mut h);
    (c.in_ms, c.out_ms, c.speed.to_bits()).hash(&mut h);
    serde_json::to_string(c.keys_of("speed")).unwrap_or_default().hash(&mut h);
    cache().join(format!("ramp-{:016x}.wav", h.finish()))
}

/// FFmpeg's `atempo` stages for `speed` (each takes 0.5..100): halves until what's left is in
/// range.
fn tempo_chain(speed: f64) -> String {
    let mut s = speed.clamp(crate::keys::SPEED_MIN as f64, crate::keys::SPEED_MAX as f64);
    let mut out = Vec::new();
    while s < 0.5 {
        out.push("atempo=0.5".to_string());
        s /= 0.5;
    }
    out.push(format!("atempo={s:.6}"));
    out.join(",")
}

/// Where a sound comes from: a file, and which of its audio tracks (`None`: its first).
pub type Source = (PathBuf, Option<u32>);

/// What a clip's sound comes from, before any clean-up: a take's stems, or the file's audio
/// track the clip plays (every track, for a video clip whose sound isn't apart).
pub fn sources(seq: SeqRef<'_>, c: &Clip, video_track: bool) -> Vec<Source> {
    let Some(m) = seq.media(c.media) else { return Vec::new() };
    // a picture track's clips play their own sound (a video's, or a sound file's: a multicam's
    // sound angle); stills, and videos without sound, have none
    if m.kind == MediaKind::Image || (video_track && m.kind == MediaKind::Video && m.audio.is_empty()) {
        return Vec::new();
    }
    // a take's stems: files of their own
    if !m.audio.is_empty() && m.audio.iter().any(|f| *f != m.path) {
        return m.audio.iter().map(|f| (f.clone(), None)).collect();
    }
    match c.stream {
        Some(n) => vec![(m.path.clone(), Some(n))],
        None if m.tracks.len() > 1 => (0..m.tracks.len() as u32).map(|n| (m.path.clone(), Some(n))).collect(),
        None => vec![(m.path.clone(), None)],
    }
}

/// What a clip's sound is played from: its sources, each run through its chain in place of it
/// once that's been made (as it is until then). With `ramps`, a ramped clip's stretched sound
/// in place of each once made (true beside it: it's the clip's whole sound, from its start).
pub(crate) fn sound_files(seq: SeqRef<'_>, t: &Track, c: &Clip, ramps: bool) -> Vec<(Source, bool)> {
    let files = sources(seq, c, t.kind == TrackKind::Video);
    let chain = Chain::of(t, c);
    files
        .into_iter()
        .map(|(f, s)| {
            if ramps && c.speed_ramped() {
                let made = ramp_path(&f, s, &chain, c);
                if made.is_file() {
                    return ((made, None), true);
                }
            }
            if !chain.is_empty() {
                let made = processed_path(&f, s, &chain);
                if made.is_file() {
                    return ((made, None), false);
                }
            }
            ((f, s), false)
        })
        .collect()
}

/// The clips that sound, with their tracks: unmuted, on an unmuted track (a video track's own
/// sound isn't muted with it: its sound is on the audio tracks), and while any track is soloed,
/// only the soloed tracks'. A multicam cut comes as its sound angle plays
/// ([`crate::multicam::sound_clip`]).
pub(crate) fn sounding<'a>(seq: SeqRef<'a>) -> impl Iterator<Item = (&'a Track, std::borrow::Cow<'a, Clip>)> {
    use std::borrow::Cow;
    let solo = seq.seq.tracks.iter().any(|t| t.solo);
    seq.seq.tracks.iter().filter(move |t| (!t.muted || t.kind == TrackKind::Video) && (!solo || t.solo)).flat_map(
        move |t| {
            t.clips
                .iter()
                .filter(|c| !c.muted && c.content.is_none() && (c.volume > 0.0 || !c.volume_keys.is_empty()))
                .filter_map(move |c| match c.angle {
                    Some(_) => crate::multicam::sound_clip(seq, c).map(Cow::Owned),
                    None => Some(Cow::Borrowed(c)),
                })
                .map(move |c| (t, c))
        },
    )
}

/// The sources the sequence asks to be run through a chain (voice clean-up, effects) that
/// haven't been yet, each once (alike when what they make is: the same file through the same
/// settings, whichever effects' ids).
pub fn sounds_to_make(seq: SeqRef<'_>) -> Vec<SoundJob> {
    let mut out = Vec::new();
    sounds_to_make_at(seq, 0, &mut out);
    out
}

/// As [`sounds_to_make`], into `out`, `depth` compounds deep (compound clips' compounds too).
fn sounds_to_make_at(seq: SeqRef<'_>, depth: u8, out: &mut Vec<SoundJob>) {
    for (_, c) in sounding(seq) {
        let c: &Clip = &c;
        if let Some(n) = c.compound.and_then(|id| seq.nested(id)).filter(|_| depth < 8) {
            sounds_to_make_at(n, depth + 1, out);
        }
    }
    for (t, c) in sounding(seq) {
        let c: &Clip = &c;
        let chain = Chain::of(t, c);
        if chain.is_empty() {
            continue;
        }
        for (file, track) in sources(seq, c, t.kind == TrackKind::Video) {
            let job = SoundJob { file, track, chain: chain.clone(), ramp: None };
            if !job.out().is_file() && !out.iter().any(|j| j.out() == job.out()) {
                out.push(job);
            }
        }
    }
    // ramped clips' stretched sound, after the chains they're made from
    for (t, c) in sounding(seq).filter(|(_, c)| c.speed_ramped()) {
        let c: &Clip = &c;
        let chain = Chain::of(t, c);
        for (file, track) in sources(seq, c, t.kind == TrackKind::Video) {
            let job = SoundJob { file, track, chain: chain.clone(), ramp: Some(c.clone()) };
            if !job.out().is_file() && !out.iter().any(|j| j.out() == job.out()) {
                out.push(job);
            }
        }
    }
}

/// Makes every chained sound the sequence asks for that isn't made yet.
pub fn prepare(seq: SeqRef<'_>) -> Result<(), MediaError> {
    for job in sounds_to_make(seq) {
        job.make()?;
    }
    Ok(())
}

/// A clip's volume over its own time `t` (seconds from its start) as an FFmpeg expression.
fn volume_expr(c: &Clip) -> String {
    let k = &c.volume_keys;
    if k.is_empty() {
        return format!("{:.4}", c.volume);
    }
    let mut e = format!("{:.4}", k[k.len() - 1].volume);
    for i in (0..k.len() - 1).rev() {
        let (a, b) = (&k[i], &k[i + 1]);
        let (ta, tb) = (a.at_ms as f64 / 1000.0, b.at_ms as f64 / 1000.0);
        e = format!(
            "if(lt(t,{tb:.3}),{:.4}+({:.4})*(max(t,{ta:.3})-{ta:.3})/{:.3},{e})",
            a.volume,
            b.volume - a.volume,
            (tb - ta).max(0.001)
        );
    }
    e
}

/// The sound of the whole sequence as an FFmpeg filter over `inputs` (in order, from input
/// 1), or `None` when nothing makes a sound.
pub fn mix_of(seq: SeqRef<'_>) -> (Vec<PathBuf>, Option<String>) {
    mix_of_at(seq, 0)
}

/// A compound's mix put inside another's: its inputs numbered from after `base`, its labels
/// given `prefix` (so its `[aout]` is `[<prefix>aout]`).
fn relabel(graph: &str, base: usize, prefix: &str) -> String {
    let mut out = String::with_capacity(graph.len() + 64);
    let mut rest = graph;
    while let Some(i) = rest.find('[') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        let Some(j) = after.find(']') else {
            out.push_str(&rest[i..]);
            return out;
        };
        let label = &after[..j];
        match label.split_once(':') {
            // an input: `[3:a]`, `[3:a:1]`
            Some((n, tail)) if n.chars().all(|c| c.is_ascii_digit()) && !n.is_empty() => {
                let n: usize = n.parse().unwrap_or(0);
                out.push_str(&format!("[{}:{tail}]", n + base));
            }
            _ => out.push_str(&format!("[{prefix}{label}]")),
        }
        rest = &after[j + 1..];
    }
    out.push_str(rest);
    out
}

fn mix_of_at(seq: SeqRef<'_>, depth: u8) -> (Vec<PathBuf>, Option<String>) {
    let mut inputs: Vec<PathBuf> = Vec::new();
    let mut parts = Vec::new();
    // compounds' own mixes, which parts read
    let mut nested: Vec<String> = Vec::new();
    // which parts are turned down under the others
    let mut ducked: Vec<bool> = Vec::new();
    for (t, c) in sounding(seq) {
        let c: &Clip = &c;
        // a compound clip's sound: its compound's mix, read as a file's sound would be
        let mut feeds: Vec<(String, bool)> = Vec::new();
        if let Some(id) = c.compound {
            if let Some(n) = seq.nested(id).filter(|_| depth < 8)
                && let (more, Some(graph)) = mix_of_at(n, depth + 1)
            {
                let prefix = format!("n{}_", nested.len());
                nested.push(relabel(&graph, inputs.len(), &prefix));
                inputs.extend(more);
                feeds.push((format!("[{prefix}aout]"), false));
            }
        } else {
            for ((f, track), ramped) in sound_files(seq, t, c, true) {
                inputs.push(f);
                let pick = track.map_or(String::new(), |n| format!(":{n}"));
                feeds.push((format!("[{}:a{pick}]", inputs.len()), ramped));
            }
        }
        for (feed, ramped) in feeds {
            let len = c.len_ms() as f64 / 1000.0;
            // a ramp made: the clip's sound from its start, as it plays; not made yet: at its
            // average speed, so it fits
            let (from, to, tempo) = if ramped {
                (0.0, len, "anull".to_string())
            } else if c.speed_ramped() {
                let avg = (c.out_ms - c.in_ms) as f64 / c.len_ms().max(1) as f64;
                (c.in_ms as f64 / 1000.0, c.out_ms as f64 / 1000.0, tempo_chain(avg))
            } else {
                (c.in_ms as f64 / 1000.0, c.out_ms as f64 / 1000.0, tempo_chain(c.speed as f64))
            };
            let mut shape = format!("volume='{}':eval=frame", volume_expr(c));
            if c.fade_in_ms > 0 {
                shape.push_str(&format!(",afade=t=in:st=0:d={:.3}", c.fade_in_ms as f64 / 1000.0));
            }
            if c.fade_out_ms > 0 {
                let d = (c.fade_out_ms as f64 / 1000.0).min(len);
                shape.push_str(&format!(",afade=t=out:st={:.3}:d={d:.3}", len - d));
            }
            // its track's fader and pan
            let g = t.gain();
            if (g - 1.0).abs() > 1e-6 {
                shape.push_str(&format!(",volume={g:.6}"));
            }
            if t.pan != 0.0 {
                let (l, r) = t.balance();
                shape.push_str(&format!(",aformat=channel_layouts=stereo,pan=stereo|c0={l:.4}*c0|c1={r:.4}*c1"));
            }
            parts.push(format!(
                "{feed}atrim=start={from:.3}:end={to:.3},asetpts=PTS-STARTPTS,{tempo},{shape},adelay={}|{}[s{}]",
                c.start_ms,
                c.start_ms,
                parts.len()
            ));
            ducked.push(c.duck);
        }
    }
    if parts.is_empty() {
        return (inputs, None);
    }
    // the compounds' mixes first, then the parts that read them
    let body: String = nested.iter().chain(&parts).cloned().collect::<Vec<_>>().join(";");
    let labels = |pick: &dyn Fn(bool) -> bool| -> (String, usize) {
        let l: Vec<String> = (0..parts.len()).filter(|k| pick(ducked[*k])).map(|k| format!("[s{k}]")).collect();
        (l.concat(), l.len())
    };
    let (voices, nv) = labels(&|d| !d);
    let (music, nm) = labels(&|d| d);
    // the music down by the ducking curve while someone speaks: multiplied by its gain track
    let duck =
        (nv > 0 && nm > 0).then(|| crate::duck::curve(seq)).flatten().and_then(|c| {
            match crate::duck::gain_track(&c, seq.duration_ms() + 1_000) {
                Ok(path) => Some(path),
                Err(e) => {
                    tracing::warn!("ducking: {e}");
                    None
                }
            }
        });
    let f = match duck {
        Some(track) => {
            inputs.push(track);
            let g = inputs.len();
            format!(
                "{body};{voices}amix=inputs={nv}:normalize=0:dropout_transition=0[vmix];{music}amix=inputs={nm}:normalize=0:dropout_transition=0,aformat=sample_fmts=fltp:sample_rates={RATE}:channel_layouts=stereo[music];[{g}:a]aresample={RATE},aformat=sample_fmts=fltp:channel_layouts=mono,pan=stereo|c0=c0|c1=c0[gain];[music][gain]amultiply[ducked];[vmix][ducked]amix=inputs=2:normalize=0:dropout_transition=0[aout]"
            )
        }
        None => {
            let (all, n) = labels(&|_| true);
            format!("{body};{all}amix=inputs={n}:normalize=0:dropout_transition=0[aout]")
        }
    };
    // the master fader; then timestamps counted by samples from 0 (a sped part's leave the
    // ducked branch's off, and a trim or a seek after the mix goes by them)
    let master = if seq.master_db != 0.0 { format!("volume={:.3}dB,", seq.master_db) } else { String::new() };
    let f = format!("{}[premaster];[premaster]{master}asetpts=N/SR/TB[aout]", f.strip_suffix("[aout]").unwrap_or(&f));
    (inputs, Some(f))
}

/// FFmpeg reading the sequence's sound, its mix at `[aout]`; `None` if it has none.
fn mixing(seq: SeqRef<'_>) -> Result<Option<Command>, MediaError> {
    let (inputs, mix) = mix_of(seq);
    let Some(mix) = mix else { return Ok(None) };
    let mut cmd = media::command(media::ffmpeg()?);
    cmd.args(["-v", "error", "-y"]);
    for i in &inputs {
        cmd.arg("-i").arg(i);
    }
    // the inputs are numbered from 1 in the mix (0 is the pictures, when exporting)
    let f = (1..=inputs.len()).fold(mix, |f, n| f.replace(&format!("[{n}:a"), &format!("[{}:a", n - 1)));
    cmd.args(["-filter_complex", &f, "-map", "[aout]"]);
    Ok(Some(cmd))
}

/// The sequence's sound alone, mixed into `out` (a WAV, 16 kHz mono, for speech). False if it
/// has none.
pub fn sound_to(seq: SeqRef<'_>, out: &Path) -> Result<bool, MediaError> {
    prepare(seq)?;
    let Some(mut cmd) = mixing(seq)? else { return Ok(false) };
    let ok = cmd.args(["-ac", "1", "-ar", "16000"]).arg(out).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
    if ok { Ok(true) } else { Err(MediaError::Failed("couldn't mix the sound".into())) }
}

/// The sequence's sound from `from_ms`, as it's mixed: FFmpeg writing interleaved stereo f32 at
/// `rate` to its stdout (for the player). Voices not yet cleaned play as they are.
pub fn stream(seq: SeqRef<'_>, from_ms: u64, rate: u32) -> Result<Option<Child>, MediaError> {
    let Some(mut cmd) = mixing(seq)? else { return Ok(None) };
    cmd.args([
        "-ss",
        &format!("{:.3}", from_ms as f64 / 1000.0),
        "-f",
        "f32le",
        "-ac",
        "2",
        "-ar",
        &rate.to_string(),
        "-",
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::null());
    Ok(Some(cmd.spawn()?))
}

/// The sequence's mix over `from_ms..to_ms`, as FFmpeg makes it: interleaved stereo f32 at
/// [`RATE`], handed to `each` in pieces. False when nothing in it makes a sound.
fn read_mix(
    seq: SeqRef<'_>,
    (from_ms, to_ms): (u64, u64),
    mut each: impl FnMut(&[f32]) -> Result<(), MediaError>,
) -> Result<bool, MediaError> {
    let Some(mut cmd) = mixing(seq)? else { return Ok(false) };
    let to_ms = to_ms.min(seq.duration_ms()).max(from_ms);
    cmd.args([
        "-ss",
        &format!("{:.3}", from_ms as f64 / 1000.0),
        "-t",
        &format!("{:.3}", (to_ms - from_ms) as f64 / 1000.0),
        "-f",
        "f32le",
        "-ac",
        "2",
        "-ar",
        &RATE.to_string(),
        "-",
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::null());
    let mut child = cmd.spawn()?;
    let mut out = child.stdout.take().ok_or_else(|| MediaError::Failed("no sound".into()))?;
    let mut buf = vec![0u8; 1 << 16];
    let mut left: Vec<u8> = Vec::new();
    loop {
        let n = out.read(&mut buf)?;
        if n == 0 {
            break;
        }
        left.extend_from_slice(&buf[..n]);
        let whole = left.len() / 8 * 8;
        let samples: Vec<f32> = left[..whole].as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect();
        each(&samples)?;
        left.drain(..whole);
    }
    child.wait()?;
    Ok(true)
}

/// The sequence's loudness over `from_ms..to_ms` as it's mixed (FFmpeg mixing, the meter here);
/// `None` when nothing in it makes a sound. Sounds whose chain isn't made yet are measured as
/// they play until then.
pub fn loudness(seq: SeqRef<'_>, range: (u64, u64)) -> Result<Option<Loudness>, MediaError> {
    let mut meter = Meter::new(RATE);
    let any = read_mix(seq, range, |s| {
        meter.push(s);
        Ok(())
    })?;
    Ok(any.then(|| meter.loudness()))
}

/// A WAV of stereo f32 written as it comes, its sizes filled in at the end.
struct WavWriter {
    file: std::io::BufWriter<std::fs::File>,
    samples: u64,
}

impl WavWriter {
    fn create(path: &Path) -> std::io::Result<WavWriter> {
        let mut file = std::io::BufWriter::new(std::fs::File::create(path)?);
        file.write_all(&[0u8; 44])?;
        Ok(WavWriter { file, samples: 0 })
    }

    fn write(&mut self, stereo: &[f32]) -> std::io::Result<()> {
        for v in stereo {
            self.file.write_all(&v.to_le_bytes())?;
        }
        self.samples += stereo.len() as u64;
        Ok(())
    }

    fn finish(self) -> std::io::Result<()> {
        use std::io::Seek;
        let data = (self.samples * 4) as u32;
        let mut f = self.file.into_inner().map_err(|e| e.into_error())?;
        f.seek(std::io::SeekFrom::Start(0))?;
        let mut h = Vec::with_capacity(44);
        h.extend_from_slice(b"RIFF");
        h.extend_from_slice(&(36 + data).to_le_bytes());
        h.extend_from_slice(b"WAVEfmt ");
        h.extend_from_slice(&16u32.to_le_bytes());
        h.extend_from_slice(&3u16.to_le_bytes()); // IEEE float
        h.extend_from_slice(&2u16.to_le_bytes());
        h.extend_from_slice(&RATE.to_le_bytes());
        h.extend_from_slice(&(RATE * 8).to_le_bytes());
        h.extend_from_slice(&8u16.to_le_bytes());
        h.extend_from_slice(&32u16.to_le_bytes());
        h.extend_from_slice(b"data");
        h.extend_from_slice(&data.to_le_bytes());
        f.write_all(&h)?;
        f.flush()
    }
}

/// The sequence's sound over `range` brought to `target` LUFS with its true peak under
/// `ceiling_db`, written into a WAV in the cache (stereo f32 at [`RATE`], exactly the range):
/// what an export with a loudness target encodes. The mix is read once into the cache, then
/// turned up or down; when its peaks need the true-peak limiter, the result is measured and the
/// gain made up by what the limiter took, until it lands within [`TOLERANCE_LU`] (at most five
/// passes). `None` when it's silent. The WAV, and the loudness it ended at.
pub fn normalized_mix(
    seq: SeqRef<'_>,
    range: (u64, u64),
    target: f32,
    ceiling_db: f32,
) -> Result<Option<(PathBuf, Loudness)>, MediaError> {
    std::fs::create_dir_all(cache())?;
    let id = lightair_model::Id::new();
    let raw = cache().join(format!("mix-{id}.f32"));
    let wav = cache().join(format!("loud-{id}.wav"));
    let result = (|| {
        // the mix, once, measured as it's kept
        let mut meter = Meter::new(RATE);
        let mut keep = std::io::BufWriter::new(std::fs::File::create(&raw)?);
        let any = read_mix(seq, range, |s| {
            meter.push(s);
            for v in s {
                keep.write_all(&v.to_le_bytes())?;
            }
            Ok(())
        })?;
        keep.flush()?;
        drop(keep);
        let Some(mut n) = meter.loudness().normalize_under(target, ceiling_db).filter(|_| any) else {
            return Ok(None);
        };
        let frames = (std::fs::metadata(&raw)?.len() / 8) as usize;
        let mut ended = meter.loudness();
        for _ in 0..5 {
            ended = write_normalized(&raw, frames, n, &wav)?;
            let Some(now) = ended.integrated else { break };
            if !n.limit || (target - now).abs() <= TOLERANCE_LU {
                break;
            }
            n.gain_db = (n.gain_db + target - now).clamp(-40.0, 60.0);
        }
        Ok(Some((wav.clone(), ended)))
    })();
    let _ = std::fs::remove_file(&raw);
    if !matches!(result, Ok(Some(_))) {
        let _ = std::fs::remove_file(&wav);
    }
    result
}

/// `raw` (stereo f32, `frames` long) through `n` into the WAV `out`, measured as it's written.
fn write_normalized(raw: &Path, frames: usize, n: Normalize, out: &Path) -> Result<Loudness, MediaError> {
    use std::io::{Seek, SeekFrom};
    let mut file = std::fs::File::open(raw)?;
    let mut read = |from: usize, count: usize| -> std::io::Result<Vec<f32>> {
        file.seek(SeekFrom::Start(from as u64 * 8))?;
        let mut bytes = vec![0u8; count * 8];
        let mut got = 0;
        while got < bytes.len() {
            let k = file.read(&mut bytes[got..])?;
            if k == 0 {
                break;
            }
            got += k;
        }
        bytes.truncate(got / 8 * 8);
        Ok(bytes.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect())
    };
    let mut wav = WavWriter::create(out)?;
    let mut meter = Meter::new(RATE);
    let chunk = RATE as usize * 10;
    let (lead_max, tail) = (RATE as usize * 3 / 10, crate::loudness::limiter_tail(RATE));
    let mut at = 0;
    while at < frames {
        let count = chunk.min(frames - at);
        let piece = if n.limit {
            // a third of a second before, to settle it; its look-ahead after (silence past the end)
            let lead = lead_max.min(at);
            let mut v = read(at - lead, lead + count + tail)?;
            v.resize((lead + count + tail) * 2, 0.0);
            crate::loudness::limit(&v, n.gain(), n.ceiling_db, RATE, lead, count)
        } else {
            let g = n.gain();
            read(at, count)?.into_iter().map(|v| v * g).collect()
        };
        meter.push(&piece);
        wav.write(&piece)?;
        at += count;
    }
    wav.finish()?;
    Ok(meter.loudness())
}

#[cfg(test)]
mod tests {
    use crate::sequence::{Clip, VolumeKey};
    use lightair_model::Id;

    #[test]
    fn volume_keys_make_a_curve() {
        let mut c = Clip::new(Id::nil(), 1_000, 4_000);
        c.volume_keys = vec![VolumeKey { at_ms: 1_000, volume: 1.0 }, VolumeKey { at_ms: 3_000, volume: 0.2 }];
        assert_eq!(c.volume_at(1_500), 1.0, "before the first key");
        assert!((c.volume_at(3_000) - 0.6).abs() < 1e-4, "halfway, in a straight line");
        assert_eq!(c.volume_at(4_500), 0.2);
        c.fade_in_ms = 1_000;
        assert!((c.gain_at(1_500) - 0.5).abs() < 1e-4, "half faded in");
        c.muted = true;
        assert_eq!(c.gain_at(2_500), 0.0);
    }
}
