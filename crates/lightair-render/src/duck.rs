//! Ducking as broadcast mixes do it: the ducked clips (music) go down by a fixed amount while
//! someone speaks, worked out ahead of time from the unducked clips (voices). Speech is found
//! from a clip's transcript where it has one (its words), else from its level (10 ms steps,
//! opening above the threshold and closing 6 dB under it), through the clip's volume and its
//! track's fader. Each stretch of speech is held over the gaps between words; the bed starts
//! down before the first word (by the attack, so it's down when the word lands) and comes back
//! up after the hold (over the release). The result is one gain curve, in dB, that the mix
//! ([`crate::mix`]) multiplies the ducked clips by, sample by sample, and that can be written as
//! a clip's volume keys. Not a compressor keyed by the voices: the curve looks ahead, gives the
//! same sound whichever moment a render starts at, and can be edited by hand.

use std::hash::{Hash, Hasher};
use std::path::Path;

use crate::media::MediaError;
use crate::sequence::{Clip, Ducking, SeqRef};

/// Level steps (ms).
const STEP_MS: u64 = 10;
/// The hysteresis: speech that's been heard goes on until the level falls this far under the
/// threshold (dB).
const HYSTERESIS_DB: f32 = 6.0;

/// The gain the ducked clips get over time: dB at moments (timeline ms), in a straight line
/// between them, 0 before the first and after the last.
#[derive(Debug, Clone, PartialEq)]
pub struct DuckCurve {
    pub points: Vec<(u64, f32)>,
}

impl DuckCurve {
    /// The gain (dB) at `t` (timeline ms).
    pub fn db_at(&self, t: f64) -> f32 {
        let p = &self.points;
        let i = p.partition_point(|(at, _)| (*at as f64) <= t);
        match (i.checked_sub(1).map(|j| p[j]), p.get(i)) {
            (Some((a, da)), Some((b, db))) => {
                let k = ((t - a as f64) / (b - a).max(1) as f64) as f32;
                da + (db - da) * k
            }
            (Some((_, d)), None) => d,
            _ => 0.0,
        }
    }

    /// The gain (a factor) at `t`.
    pub fn gain_at(&self, t: f64) -> f32 {
        10f32.powf(self.db_at(t) / 20.0)
    }

    /// Where it ends (after it the gain is 1).
    pub fn end_ms(&self) -> u64 {
        self.points.last().map_or(0, |(t, _)| *t)
    }
}

/// The ducking curve of `seq`: `None` when ducking is off, nothing is ducked, or no one speaks.
pub fn curve(seq: SeqRef<'_>) -> Option<DuckCurve> {
    let d = seq.ducking;
    if !d.on {
        return None;
    }
    let sounding: Vec<_> = crate::sound::sounding(seq).collect();
    if !sounding.iter().any(|(_, c)| c.duck) {
        return None;
    }
    let mut speech: Vec<(u64, u64)> = Vec::new();
    for (t, c) in sounding.iter().filter(|(_, c)| !c.duck && c.compound.is_none()) {
        speech.extend(speech_of(seq, t, c, &d));
    }
    if speech.is_empty() {
        return None;
    }
    // held over the gaps between words
    speech.sort();
    let hold = d.hold_ms.max(0.0) as u64;
    let mut runs: Vec<(u64, u64)> = Vec::new();
    for (a, b) in speech {
        match runs.last_mut() {
            Some(last) if a <= last.1 + hold => last.1 = last.1.max(b),
            _ => runs.push((a, b)),
        }
    }
    for r in &mut runs {
        r.1 += hold;
    }
    Some(shape(&runs, &d))
}

/// Runs of speech as a curve: down before each (by the attack), back up after (the release).
/// Where the next run would start down before the last one is back up, it stays down between
/// them (no dip and swell in a short pause).
fn shape(runs: &[(u64, u64)], d: &Ducking) -> DuckCurve {
    let (amount, attack, release) =
        (-d.amount_db.clamp(0.0, 60.0), d.attack_ms.max(1.0) as u64, d.release_ms.max(1.0) as u64);
    let mut points: Vec<(u64, f32)> = Vec::new();
    for (i, &(a, b)) in runs.iter().enumerate() {
        let down_from = a.saturating_sub(attack);
        // still down from the run before: stay down
        let joined = i > 0 && down_from <= runs[i - 1].1 + release;
        if !joined {
            points.push((down_from, 0.0));
            points.push((a.max(down_from + 1), amount));
        } else if let Some(last) = points.last_mut() {
            // the release before is cut short: it holds at the amount until this run
            *last = (runs[i - 1].1, amount);
        }
        points.push((b, amount));
        points.push((b + release, 0.0));
    }
    // a ramp down that starts at 0 would make two points at one moment
    points.dedup_by(|b, a| a.0 == b.0 && a.1 == b.1);
    DuckCurve { points }
}

/// Where a voice clip speaks (timeline ms): its transcript's words, else its level.
fn speech_of(seq: SeqRef<'_>, t: &crate::sequence::Track, c: &Clip, d: &Ducking) -> Vec<(u64, u64)> {
    let (start, end) = (c.start_ms, c.end_ms());
    let to_timeline = |s: u64| -> Option<u64> {
        (s >= c.in_ms && s <= c.out_ms).then(|| start + c.rel_of((s - c.in_ms) as f64).round() as u64)
    };
    if let Some(tr) = seq.media(c.media).and_then(|m| m.transcript.as_ref())
        && !tr.words.is_empty()
    {
        return tr
            .words
            .iter()
            .filter(|w| w.end_ms > c.in_ms && w.start_ms < c.out_ms)
            .filter_map(|w| {
                let a = to_timeline(w.start_ms.max(c.in_ms))?;
                let b = to_timeline(w.end_ms.min(c.out_ms))?;
                (b > a).then_some((a.max(start), b.min(end)))
            })
            .collect();
    }
    // its level, through its volume and its track's fader
    let mut out = Vec::new();
    let (open_db, close_db) = (d.threshold_db, d.threshold_db - HYSTERESIS_DB);
    for (file, track) in crate::sound::sound_files(seq, t, c) {
        let Ok(levels) = levels(&file, track) else { continue };
        let mut open: Option<u64> = None;
        let mut at = start;
        while at < end {
            let src = c.source_at(at).unwrap_or(c.in_ms);
            let level = levels.get((src / STEP_MS) as usize).copied().unwrap_or(-120.0);
            let gain = c.gain_at(at) * t.gain();
            let db = level + 20.0 * gain.max(1e-6).log10();
            match open {
                None if db > open_db => open = Some(at),
                Some(a) if db < close_db => {
                    out.push((a, at));
                    open = None;
                }
                _ => {}
            }
            at += STEP_MS;
        }
        if let Some(a) = open {
            out.push((a, end));
        }
    }
    out
}

/// A file's sound level every 10 ms (RMS in dBFS, both channels), from its start: worked out
/// once and kept in the cache, named by the file, its size and time.
pub fn levels(file: &Path, track: Option<u32>) -> Result<Vec<f32>, MediaError> {
    levels_with(file, track, 0, &|_| true)
}

/// [`levels`], read a minute at a time (a long recording never sits in memory whole), telling
/// `go` how far it is (0..1 of `duration_ms`, when known) and stopping when it answers false; a
/// stopped read returns what it has and isn't kept.
pub fn levels_with(
    file: &Path,
    track: Option<u32>,
    duration_ms: u64,
    go: &dyn Fn(f32) -> bool,
) -> Result<Vec<f32>, MediaError> {
    const CHUNK_S: u64 = 60;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    file.hash(&mut h);
    track.hash(&mut h);
    if let Ok(m) = std::fs::metadata(file) {
        m.len().hash(&mut h);
        m.modified().ok().hash(&mut h);
    }
    let kept = crate::sound::cache().join(format!("levels-{:016x}.bin", h.finish()));
    if let Ok(bytes) = std::fs::read(&kept) {
        return Ok(bytes.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect());
    }
    let rate = 16_000u32;
    let step = (rate as u64 * STEP_MS / 1000) as usize * 2;
    let chunk = (CHUNK_S * rate as u64) as usize;
    let mut out: Vec<f32> = Vec::new();
    let mut from = 0u64;
    loop {
        if !go(if duration_ms > 0 { (from * 1000 / rate as u64) as f32 / duration_ms as f32 } else { 0.0 }) {
            return Ok(out);
        }
        let audio = crate::sound::decode_range(file, track, rate, 2, from, chunk)?;
        out.extend(audio.chunks(step).map(|c| {
            let ms = c.iter().map(|v| v * v).sum::<f32>() / c.len().max(1) as f32;
            10.0 * ms.max(1e-12).log10()
        }));
        if audio.len() < chunk * 2 {
            break;
        }
        from += chunk as u64;
    }
    std::fs::create_dir_all(crate::sound::cache())?;
    let part = crate::sound::part_beside(&kept);
    std::fs::write(&part, out.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<u8>>())?;
    std::fs::rename(part, kept)?;
    Ok(out)
}

impl crate::sequence::SeqMut<'_> {
    /// Writes the ducking curve into a ducked clip as its volume keys (its volume times the
    /// curve, ramps in short steps so they follow the curve's dB) and stops ducking it, so it
    /// can be fixed by hand. False when the clip isn't ducked or nothing ducks it.
    pub fn duck_as_keys(&mut self, clip: lightair_model::Id) -> bool {
        let Some(curve) = curve(self.view()) else { return false };
        let Some(c) = self.clip_mut(clip).filter(|c| c.duck) else { return false };
        let (start, end) = (c.start_ms, c.end_ms());
        let base = c.volume;
        // the curve's corners within the clip, ramps split in quarters
        let mut times: Vec<u64> = vec![start, end];
        for w in curve.points.windows(2) {
            let (a, b) = (w[0].0, w[1].0);
            for k in 0..=4 {
                times.push(a + (b - a) * k / 4);
            }
        }
        times.retain(|t| *t >= start && *t <= end);
        times.sort();
        times.dedup();
        let keys: Vec<crate::sequence::VolumeKey> = times
            .into_iter()
            .map(|t| crate::sequence::VolumeKey {
                at_ms: t - start,
                volume: c.volume_at(t) * curve.gain_at(t as f64),
                bend: 0.0,
            })
            .collect();
        c.volume_keys = keys;
        c.volume = base;
        c.duck = false;
        true
    }
}
