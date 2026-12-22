//! Click sounds (docs/plans/screen-studio-leftovers.md, 6): a short sound at each mouse click of
//! a take, mixed from the take's click log when the project plays or exports. Nothing is written
//! into the take's files; the sounds follow the clip's cuts, speed and fades, and a click inside
//! a stretch whose pointer is hidden is silent.
//!
//! The four sounds are made here, by code, from sine bodies and short noise bursts on decaying
//! envelopes (no recording or third-party sample is used): [`samples`].

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

use lightair_model::ClickKind;
use lightair_store::input_log::{Entry, Log};

use crate::sequence::{SeqRef, TakeRole, TrackKind};

/// The sounds' sample rate.
pub const RATE: u32 = 48_000;

/// One click to sound: when (timeline ms), which sound and how loud.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Click {
    pub at_ms: u64,
    pub kind: ClickKind,
    pub gain: f32,
}

/// A small deterministic noise source (the same sound every time).
struct Noise(u32);

impl Noise {
    fn next(&mut self) -> f32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 17;
        self.0 ^= self.0 << 5;
        (self.0 as f32 / u32::MAX as f32) * 2.0 - 1.0
    }
}

fn sine_decay(out: &mut [f32], at: usize, hz: f32, tau_ms: f32, amp: f32) {
    let r = RATE as f32;
    for (i, o) in out.iter_mut().enumerate().skip(at) {
        let t = (i - at) as f32 / r;
        let attack = ((i - at) as f32 / (0.0007 * r)).min(1.0);
        *o += amp * attack * (-(t * 1000.0) / tau_ms).exp() * (std::f32::consts::TAU * hz * t).sin();
    }
}

/// A burst of noise through a one-pole filter (`low`: low-pass at `hz`, else high-pass).
fn noise_burst(out: &mut [f32], at: usize, hz: f32, low: bool, tau_ms: f32, amp: f32, seed: u32) {
    let r = RATE as f32;
    let mut n = Noise(seed);
    let a = (-std::f32::consts::TAU * hz / r).exp();
    let mut z = 0.0f32;
    for (i, o) in out.iter_mut().enumerate().skip(at) {
        let t = (i - at) as f32 / r;
        let attack = ((i - at) as f32 / (0.0004 * r)).min(1.0);
        let x = n.next();
        z = (1.0 - a) * x + a * z;
        let y = if low { z } else { x - z };
        *o += amp * attack * (-(t * 1000.0) / tau_ms).exp() * y;
    }
}

fn normalised(mut v: Vec<f32>) -> Vec<f32> {
    let peak = v.iter().fold(0.0f32, |p, s| p.max(s.abs())).max(1e-6);
    // the last few milliseconds fade to nothing, so no sound ends on a step
    let tail = (RATE as usize / 200).min(v.len());
    let n = v.len();
    for (k, s) in v[n - tail..].iter_mut().enumerate() {
        *s *= 1.0 - (k as f32 + 1.0) / tail as f32;
    }
    v.iter_mut().for_each(|s| *s *= 0.85 / peak);
    v
}

fn make(kind: ClickKind) -> Vec<f32> {
    let frames = |ms: f32| (ms / 1000.0 * RATE as f32) as usize;
    match kind {
        // a low, rounded thump
        ClickKind::Soft => {
            let mut v = vec![0.0; frames(90.0)];
            sine_decay(&mut v, 0, 140.0, 22.0, 1.0);
            sine_decay(&mut v, 0, 280.0, 9.0, 0.35);
            noise_burst(&mut v, 0, 1_400.0, true, 5.0, 0.9, 0x51F7);
            normalised(v)
        }
        // short and dry
        ClickKind::Tick => {
            let mut v = vec![0.0; frames(40.0)];
            noise_burst(&mut v, 0, 2_500.0, false, 1.6, 1.0, 0x7A11);
            sine_decay(&mut v, 0, 3_300.0, 3.0, 0.6);
            normalised(v)
        }
        // a mechanical key: the press, then the release
        ClickKind::Key => {
            let mut v = vec![0.0; frames(140.0)];
            noise_burst(&mut v, 0, 1_800.0, false, 4.0, 1.0, 0x2C03);
            sine_decay(&mut v, 0, 620.0, 9.0, 0.7);
            sine_decay(&mut v, 0, 1_700.0, 4.0, 0.3);
            let up = frames(62.0);
            noise_burst(&mut v, up, 2_600.0, false, 2.5, 0.45, 0x91B7);
            sine_decay(&mut v, up, 900.0, 5.0, 0.3);
            normalised(v)
        }
        // a bubble that pops: a quick fall in pitch
        ClickKind::Pop => {
            let n = frames(130.0);
            let mut v = vec![0.0; n];
            let r = RATE as f32;
            let mut phase = 0.0f32;
            for (i, o) in v.iter_mut().enumerate() {
                let t = i as f32 / r;
                let hz = 420.0 + 900.0 * (-t * 1000.0 / 14.0).exp();
                phase += std::f32::consts::TAU * hz / r;
                let attack = (i as f32 / (0.0008 * r)).min(1.0);
                *o = attack * (-(t * 1000.0) / 26.0).exp() * phase.sin();
            }
            normalised(v)
        }
    }
}

/// A sound's samples: mono, at [`RATE`], peaking at 0.85.
pub fn samples(kind: ClickKind) -> &'static [f32] {
    static ALL: OnceLock<Vec<Vec<f32>>> = OnceLock::new();
    let all = ALL.get_or_init(|| ClickKind::ALL.iter().map(|k| make(*k)).collect());
    let i = ClickKind::ALL.iter().position(|k| *k == kind).unwrap_or(0);
    &all[i]
}

/// The times (ms on a take's clock) of the clicks in its input log, read once per file change.
fn click_times(folder: &std::path::Path) -> Arc<Vec<u64>> {
    type Key = (PathBuf, Option<SystemTime>);
    static CACHE: Mutex<Option<HashMap<Key, Arc<Vec<u64>>>>> = Mutex::new(None);
    let file = folder.join("input.bin");
    let key = (file.clone(), std::fs::metadata(&file).and_then(|m| m.modified()).ok());
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let cache = cache.get_or_insert_with(HashMap::new);
    if let Some(t) = cache.get(&key) {
        return t.clone();
    }
    let times: Vec<u64> = Log::read(&file)
        .map(|log| {
            log.records
                .iter()
                .filter(|r| matches!(r.entry, Entry::Down { .. }))
                .map(|r| r.at.as_millis() as u64)
                .collect()
        })
        .unwrap_or_default();
    // (a file that changed leaves its old reading behind: only a few are kept)
    if cache.len() > 16 {
        cache.clear();
    }
    let times = Arc::new(times);
    cache.insert(key, times.clone());
    times
}

/// The times (ms of its medium) of the clicks on a take's screen: of two, each has its own.
fn clicks_on(m: &crate::sequence::Media) -> Arc<Vec<u64>> {
    let Some(log) = m.take_log() else { return Arc::default() };
    let (x, y, w, h) = crate::zoom::display(&log);
    let on = |r: &lightair_store::input_log::Record| match r.entry {
        Entry::Down { x: cx, y: cy, .. } => cx >= x && cy >= y && cx < x + w && cy < y + h,
        _ => false,
    };
    Arc::new(log.records.iter().filter(|r| on(r)).map(|r| r.at.as_millis() as u64).collect())
}

/// The clicks to sound in `seq`: every take clip's, for the takes whose look turns click sounds
/// on, placed on the timeline through the clip's cuts and speed, the hidden stretches left out.
pub fn clicks_of(seq: SeqRef<'_>) -> Vec<Click> {
    let mut out = Vec::new();
    for t in seq.seq.tracks.iter().filter(|t| t.kind == TrackKind::Video && !t.hidden) {
        for c in t.clips.iter().filter(|c| c.content.is_none() && !c.muted && c.role != Some(TakeRole::Camera)) {
            let Some(m) = seq.media(c.media) else { continue };
            let Some(folder) = &m.studio_take else { continue };
            let Some(edit) = m.saved_edit() else { continue };
            let sound = edit.click_sound;
            if !sound.on || sound.volume <= 0.0 || edit.pointer.hidden {
                continue;
            }
            let times = if m.screen.is_some() { clicks_on(m) } else { click_times(folder) };
            for &s in times.iter().filter(|&&s| s >= c.in_ms && s < c.out_ms) {
                if edit.pointer_hidden.iter().any(|&(a, b)| a <= s && s < b) {
                    continue;
                }
                let at_ms = c.start_ms + c.rel_of((s - c.in_ms) as f64).round() as u64;
                if at_ms >= c.end_ms() {
                    continue;
                }
                let gain = sound.volume.clamp(0.0, 1.0) * c.gain_at(at_ms) * t.gain();
                if gain > 0.0 {
                    out.push(Click { at_ms, kind: sound.kind, gain });
                }
            }
        }
    }
    out.sort_by_key(|c| c.at_ms);
    out
}

/// Adds the clicks into `out` (interleaved stereo at `rate`, frame `first` onwards).
pub fn add(clicks: &[Click], rate: u32, first: f64, out: &mut [f32]) {
    let frames = out.len() / 2;
    let end = first + frames as f64;
    // a sound lasts at most 150 ms
    let reach = rate as f64 * 0.15;
    let ratio = rate as f64 / RATE as f64;
    let lo = clicks.partition_point(|c| (c.at_ms as f64 / 1000.0 * rate as f64) + reach < first);
    for c in &clicks[lo..] {
        let start = (c.at_ms as f64 / 1000.0 * rate as f64).round();
        if start >= end {
            break;
        }
        let s = samples(c.kind);
        let from = (first - start).max(0.0) as usize;
        for i in from..frames {
            let k = ((first + i as f64 - start) / ratio) as usize;
            let Some(v) = s.get(k) else { break };
            out[i * 2] += v * c.gain;
            out[i * 2 + 1] += v * c.gain;
        }
    }
}

/// The sound `kind` as a WAV file's bytes (mono, 16-bit), for a preview.
pub fn wav(kind: ClickKind) -> Vec<u8> {
    let s = samples(kind);
    let mut b = Vec::with_capacity(44 + s.len() * 2);
    let data = (s.len() * 2) as u32;
    b.extend_from_slice(b"RIFF");
    b.extend_from_slice(&(36 + data).to_le_bytes());
    b.extend_from_slice(b"WAVEfmt ");
    b.extend_from_slice(&16u32.to_le_bytes());
    b.extend_from_slice(&1u16.to_le_bytes());
    b.extend_from_slice(&1u16.to_le_bytes());
    b.extend_from_slice(&RATE.to_le_bytes());
    b.extend_from_slice(&(RATE * 2).to_le_bytes());
    b.extend_from_slice(&2u16.to_le_bytes());
    b.extend_from_slice(&16u16.to_le_bytes());
    b.extend_from_slice(b"data");
    b.extend_from_slice(&data.to_le_bytes());
    for v in s {
        b.extend_from_slice(&((v.clamp(-1.0, 1.0) * 32767.0) as i16).to_le_bytes());
    }
    b
}

/// Plays the sound `kind` once at `volume` (0–1) on the system's output, to hear a choice: a
/// WAV in the temporary folder handed to the system's player, in the background. Nothing on
/// platforms without one.
pub fn preview(kind: ClickKind, volume: f32) {
    let dir = std::env::temp_dir().join("lightair-click-preview");
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join(format!("{kind:?}.wav").to_lowercase());
    if std::fs::write(&path, wav(kind)).is_err() {
        return;
    }
    let volume = volume.clamp(0.0, 1.0);
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("afplay")
            .arg("-v")
            .arg(format!("{:.2}", (volume * 2.0).min(1.0)))
            .arg(&path)
            .spawn();
    }
    #[cfg(windows)]
    {
        let script = format!("(New-Object Media.SoundPlayer '{}').PlaySync()", path.display());
        let _ = std::process::Command::new("powershell").args(["-NoProfile", "-Command", &script]).spawn();
        let _ = volume;
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = (path, volume);
    }
}
