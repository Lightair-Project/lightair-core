//! Multicam: several cameras (and microphones) of one moment, lined up on a time of their own,
//! cut between on the timeline. A [`Multicam`] holds its angles, each a medium and where it
//! starts on that time; a clip that plays one ([`Clip::angle`]) shows its active angle (its
//! `media`) at the multicam's time, and sounds as the multicam's chosen sound angle does (or as
//! its own angle, when none is chosen). Switching angle at the playhead cuts the clip there.
//! Angles line up by their sound: each one's loudness over time against the first's, matched
//! coarse to fine (a quarter second, then 10 ms, then 1 ms).

use lightair_model::Id;
use serde::{Deserialize, Serialize};

use crate::media::MediaError;
use crate::sequence::{Clip, Media, Project, SeqMut, SeqRef, TrackKind};

/// One camera (or microphone) of a multicam.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Angle {
    pub media: Id,
    pub name: String,
    /// Where its medium starts on the multicam's time (ms).
    #[serde(default)]
    pub offset_ms: u64,
}

/// Cameras of one moment, lined up.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Multicam {
    pub id: Id,
    pub name: String,
    pub angles: Vec<Angle>,
    /// The angle whose sound every cut plays; `None`: each cut its own angle's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sound: Option<usize>,
}

/// Which multicam a clip plays, and its active angle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AngleRef {
    pub multicam: Id,
    pub angle: usize,
}

impl Multicam {
    /// Its length: to where its last angle ends.
    pub fn duration_ms(&self, media: &[Media]) -> u64 {
        self.angles
            .iter()
            .filter_map(|a| crate::sequence::media_of(media, a.media).map(|m| a.offset_ms + m.duration_ms))
            .max()
            .unwrap_or(0)
    }
}

/// How far into its angle's medium a multicam clip is at `t` (`None` where that angle hasn't
/// started or has ended: nothing to show).
pub fn picture_source(seq: SeqRef<'_>, c: &Clip, t: u64) -> Option<u64> {
    let r = c.angle?;
    let mc = seq.multicams.iter().find(|m| m.id == r.multicam)?;
    let a = mc.angles.get(r.angle)?;
    let s = c.source_held(t).checked_sub(a.offset_ms)?;
    let dur = crate::sequence::media_of(seq.media, a.media)?.duration_ms;
    (s < dur).then_some(s)
}

/// A multicam clip as the mix plays it: its sound angle's medium, its stretch of the multicam's
/// time moved onto that medium's own (starting later where the angle starts after it). `None`
/// when that angle doesn't sound within it. Any other clip as it is.
pub fn sound_clip(seq: SeqRef<'_>, c: &Clip) -> Option<Clip> {
    let Some(r) = c.angle else { return Some(c.clone()) };
    let mc = seq.multicams.iter().find(|m| m.id == r.multicam)?;
    let a = mc.angles.get(mc.sound.unwrap_or(r.angle))?;
    let dur = crate::sequence::media_of(seq.media, a.media)?.duration_ms;
    let mut s = c.clone();
    s.media = a.media;
    s.angle = None;
    // its stretch on the angle's medium; what's before the angle starts is silence
    if s.in_ms < a.offset_ms {
        let late = c.rel_of((a.offset_ms - s.in_ms) as f64).round() as u64;
        s.start_ms += late;
        s.shift_keys_by(-(late as i64));
        s.in_ms = 0;
    } else {
        s.in_ms -= a.offset_ms;
    }
    s.out_ms = s.out_ms.saturating_sub(a.offset_ms).min(dur);
    (s.out_ms > s.in_ms).then_some(s)
}

impl Clip {
    /// Its keys moved by `by` ms (crate use: a clip moved within itself).
    pub(crate) fn shift_keys_by(&mut self, by: i64) {
        for k in &mut self.volume_keys {
            k.at_ms = (k.at_ms as i64 + by).max(0) as u64;
        }
        self.shift_keys(by);
    }
}

impl SeqMut<'_> {
    /// Places a multicam at `start` (on `track` when it's free there), showing angle `angle`,
    /// all of its length; the clip's id.
    pub fn place_multicam(&mut self, multicam: Id, angle: usize, start: u64, track: Option<usize>) -> Option<Id> {
        let mc = self.multicams.iter().find(|m| m.id == multicam)?.clone();
        let a = mc.angles.get(angle)?;
        let len = mc.duration_ms(self.media).max(1);
        let mut clip = Clip::new(a.media, start, len);
        clip.angle = Some(AngleRef { multicam, angle });
        let t = self.free_track(TrackKind::Video, track, start, start + len);
        let id = clip.id;
        self.tracks[t].clips.push(clip);
        self.tracks[t].sort();
        Some(id)
    }

    /// Shows angle `angle` in a multicam clip from here on.
    pub fn set_angle(&mut self, clip: Id, angle: usize) -> bool {
        let Some(r) = self.clip(clip).and_then(|c| c.angle) else { return false };
        let Some(media) =
            self.multicams.iter().find(|m| m.id == r.multicam).and_then(|m| m.angles.get(angle)).map(|a| a.media)
        else {
            return false;
        };
        let Some(c) = self.clip_mut(clip) else { return false };
        c.angle = Some(AngleRef { angle, ..r });
        c.media = media;
        true
    }

    /// Switches the multicam clip under `at` to angle `angle` from `at` on: it's cut there and
    /// the part after shows the new angle (the whole clip, when `at` is its start). The part
    /// showing the new angle.
    pub fn switch_angle(&mut self, clip: Id, at: u64, angle: usize) -> Option<Id> {
        let c = self.clip(clip)?.clone();
        c.angle?;
        let part = if at > c.start_ms && at < c.end_ms() { self.split(clip, at)? } else { clip };
        self.set_angle(part, angle).then_some(part)
    }
}

impl Project {
    /// A multicam of `media` (cameras and microphones of one moment), named `name`, lined up by
    /// their sound against the first (those without sound start with it); the sound from the
    /// first. Its id.
    pub fn make_multicam(&mut self, name: &str, media: &[Id]) -> Result<Option<Id>, MediaError> {
        let picked: Vec<Media> = media.iter().filter_map(|id| self.media(*id).cloned()).collect();
        let starts = Self::sound_starts(&picked)?;
        if picked.is_empty() {
            return Ok(None);
        }
        // every offset from the earliest start
        let earliest = *starts.iter().min().unwrap_or(&0);
        let angles = picked
            .iter()
            .zip(&starts)
            .map(|(m, s)| Angle { media: m.id, name: m.name.clone(), offset_ms: (s - earliest) as u64 })
            .collect();
        let mc = Multicam { id: Id::new(), name: name.into(), angles, sound: Some(0) };
        let id = mc.id;
        self.multicams.push(mc);
        Ok(Some(id))
    }

    /// Where each of `picked` starts against the first by sound (ms, the first at 0; a medium
    /// without sound starts with it): what Line up by Sound uses, and what an angle without
    /// timecode falls back to.
    pub fn sound_starts(picked: &[Media]) -> Result<Vec<i64>, MediaError> {
        let Some(first) = picked.first() else { return Ok(Vec::new()) };
        let reference = envelope(first)?;
        let mut starts: Vec<i64> = vec![0];
        for m in &picked[1..] {
            let e = envelope(m)?;
            starts.push(match (&reference, &e) {
                (Some(r), Some(e)) => line_up(r, e),
                _ => 0,
            });
        }
        Ok(starts)
    }
}

/// A medium's loudness every millisecond (its sound at 1 kHz, mono, rectified and smoothed over
/// 10 ms); `None` without sound.
fn envelope(m: &Media) -> Result<Option<Vec<f32>>, MediaError> {
    let Some(file) =
        m.audio.first().cloned().or_else(|| (m.kind == crate::sequence::MediaKind::Audio).then(|| m.path.clone()))
    else {
        return Ok(None);
    };
    let raw = crate::sound::decode_track(&file, None, 1_000, 1)?;
    let mut out = Vec::with_capacity(raw.len());
    let mut acc = 0f32;
    for (i, v) in raw.iter().enumerate() {
        acc += v.abs();
        if i >= 10 {
            acc -= raw[i - 10].abs();
        }
        out.push(acc / 10.0);
    }
    Ok(Some(out))
}

/// Where `b` starts relative to `a` (ms: positive, it starts later) by their loudness over time:
/// matched every quarter second over all of it, then every 10 ms near the best, then every ms.
fn line_up(a: &[f32], b: &[f32]) -> i64 {
    let bin =
        |e: &[f32], n: usize| -> Vec<f32> { e.chunks(n).map(|c| c.iter().sum::<f32>() / c.len() as f32).collect() };
    // the correlation of a with b moved by `lag` bins (b's bin 0 at a's bin `lag`), over their overlap
    let score = |a: &[f32], b: &[f32], lag: i64| -> f32 {
        let (mut sab, mut saa, mut sbb, mut sa, mut sb, mut n) = (0f64, 0f64, 0f64, 0f64, 0f64, 0f64);
        for (j, &y) in b.iter().enumerate() {
            let i = j as i64 + lag;
            if i < 0 || i as usize >= a.len() {
                continue;
            }
            let x = a[i as usize] as f64;
            let y = y as f64;
            sab += x * y;
            saa += x * x;
            sbb += y * y;
            sa += x;
            sb += y;
            n += 1.0;
        }
        if n < 8.0 {
            return f32::MIN;
        }
        let cov = sab - sa * sb / n;
        let var = ((saa - sa * sa / n) * (sbb - sb * sb / n)).sqrt().max(1e-12);
        // a short overlap counts for less
        ((cov / var) * (n / (n + 20.0))) as f32
    };
    let best = |a: &[f32], b: &[f32], lags: std::ops::RangeInclusive<i64>| -> i64 {
        lags.max_by(|x, y| score(a, b, *x).total_cmp(&score(a, b, *y))).unwrap_or(0)
    };
    let (a250, b250) = (bin(a, 250), bin(b, 250));
    let coarse = best(&a250, &b250, -(b250.len() as i64)..=a250.len() as i64) * 250;
    let (a10, b10) = (bin(a, 10), bin(b, 10));
    let mid = best(&a10, &b10, (coarse / 10 - 50)..=(coarse / 10 + 50)) * 10;
    best(a, b, (mid - 20)..=(mid + 20))
}
