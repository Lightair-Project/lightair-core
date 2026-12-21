//! Follow the speaker (docs/plans/camera-layouts-track.md, multi-camera): who's talking over a
//! stretch of the timeline, from each camera's own sound track, as cuts a layout's first place
//! follows. A new voice takes over only when it lasts (a short reply doesn't switch), and a cut
//! holds a while before the next.

use crate::sequence::SeqRef;
use lightair_model::Id;

/// The step the levels are read at (ms).
pub const STEP_MS: u64 = 50;
/// A cut holds at least this long before the next.
pub const HOLD_MS: u64 = 1_500;
/// A voice must last this long to take over.
pub const LASTS_MS: u64 = 600;
/// Quieter than this (dBFS peak) isn't talking.
pub const QUIET_DB: f32 = -42.0;

/// Cuts (from ms, camera) from each camera's level at each step (`levels[step][camera]`, dBFS),
/// the first step at `from_ms`.
pub fn cuts_from_levels(levels: &[Vec<f32>], from_ms: u64) -> Vec<(u64, u8)> {
    let loudest = |row: &Vec<f32>| {
        row.iter().enumerate().filter(|(_, db)| **db > QUIET_DB).max_by(|a, b| a.1.total_cmp(b.1)).map(|(i, _)| i as u8)
    };
    let raw: Vec<Option<u8>> = levels.iter().map(loudest).collect();
    let first = raw.iter().flatten().next().copied().unwrap_or(0);
    let mut cuts = vec![(from_ms, first)];
    let (mut on, mut since) = (first, from_ms);
    let lasts = (LASTS_MS / STEP_MS) as usize;
    let mut i = 0;
    while i < raw.len() {
        let t = from_ms + i as u64 * STEP_MS;
        match raw[i] {
            Some(c) if c != on && t >= since + HOLD_MS => {
                // it takes over only if it keeps talking (silence doesn't break the run)
                let run = raw[i..].iter().take_while(|r| r.is_none_or(|x| x == c)).take(lasts + 1).count();
                let voiced = raw[i..i + run].iter().filter(|r| r.is_some()).count();
                if run > lasts && voiced * 2 >= run {
                    cuts.push((t, c));
                    (on, since) = (c, t);
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    cuts
}

/// Cuts for `mics` (each camera's sound track, A first) over `from_ms..to_ms` of `seq`, read
/// from its mix (each track's level after its fader, as it plays).
pub fn follow(seq: SeqRef<'_>, mics: &[Id], from_ms: u64, to_ms: u64) -> Vec<(u64, u8)> {
    let rate = 16_000;
    let Ok(Some(mix)) = crate::mix::Mix::new(seq, rate) else { return vec![(from_ms, 0)] };
    let frames = (rate as u64 * STEP_MS / 1000) as usize;
    let mut levels = Vec::new();
    let mut t = from_ms;
    while t < to_ms {
        let (_, tracks) = mix.render_levels(t, frames);
        let db = |p: f32| if p > 1e-6 { 20.0 * p.log10() } else { -120.0 };
        levels.push(
            mics.iter()
                .map(|m| tracks.iter().find(|l| l.track == *m).map_or(-120.0, |l| db(l.peak.0.max(l.peak.1))))
                .collect(),
        );
        t += STEP_MS;
    }
    cuts_from_levels(&levels, from_ms)
}
