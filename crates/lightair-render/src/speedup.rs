//! Speeding up typing and idle stretches of a take (docs/plans/screen-studio.md, "Speed up"):
//! the stretches are found in the take's input log (and, for idle ones, the picture), and
//! become ordinary speed segments on the take's clips: cut at the stretch's edges, each piece
//! with its own speed and a short ease in and out, editable like any other clip.

use std::time::Duration;

use lightair_model::Id;
use lightair_store::input_log::{Entry, Log};

use crate::keys::Key;
use crate::sequence::Sequence;

/// What to speed up, and by how much.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Options {
    /// Speed of a typing stretch.
    pub typing: f32,
    /// Speed of an idle stretch.
    pub idle: f32,
    /// A typing stretch is at least this long (ms).
    pub min_typing_ms: u64,
    /// An idle stretch (no input) is at least this long (ms).
    pub min_idle_ms: u64,
    /// The ease into and out of a faster speed (timeline ms).
    pub ease_ms: u64,
}

impl Default for Options {
    fn default() -> Options {
        Options { typing: 3.0, idle: 6.0, min_typing_ms: 2_000, min_idle_ms: 3_000, ease_ms: 250 }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Typing,
    Idle,
}

/// A stretch of the take (its own time, ms) to play faster.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Stretch {
    pub start_ms: u64,
    pub end_ms: u64,
    pub speed: f32,
    pub kind: Kind,
}

/// How much the picture changes along the take: `change[i]` (0 to 1) is the mean difference
/// between sample `i` and the one before, samples `every_ms` apart.
#[derive(Debug, Clone, PartialEq)]
pub struct Picture {
    pub every_ms: u64,
    pub change: Vec<f32>,
}

impl Picture {
    /// The change between neighbouring thumbnails (BGRA, all one size).
    pub fn of_frames(frames: &[Vec<u8>], every_ms: u64) -> Picture {
        let mut change = vec![0.0];
        for w in frames.windows(2) {
            let n = w[0].len().min(w[1].len()).max(1);
            // every 4th pixel's colour channels: plenty for "is anything moving"
            let (mut sum, mut count) = (0u64, 0u64);
            for i in (0..n.saturating_sub(3)).step_by(16) {
                for k in 0..3 {
                    sum += w[0][i + k].abs_diff(w[1][i + k]) as u64;
                    count += 1;
                }
            }
            change.push(sum as f32 / (count.max(1) as f32 * 255.0));
        }
        Picture { every_ms, change }
    }
}

/// How far the pointer must travel (display points) to count as moving.
const TRAVEL: f32 = 12.0;
/// Keys further apart than this are not one burst of typing.
const BURST_GAP_MS: u64 = 800;
/// A burst has at least this many keys.
const BURST_KEYS: usize = 6;
/// What's left at the edges of a stretch, played at normal speed (ms).
const PAD_MS: u64 = 300;
/// A picture changing less than this between samples is still.
const STILL: f32 = 0.012;

fn ms(d: Duration) -> u64 {
    d.as_millis() as u64
}

/// The stretches of a take `duration_ms` long worth speeding up, in time order. `picture`
/// (when known) keeps an idle stretch from covering something happening on the screen.
pub fn detect(log: &Log, duration_ms: u64, picture: Option<&Picture>, o: &Options) -> Vec<Stretch> {
    // when something was done: (ms, is a key)
    let mut acts: Vec<(u64, bool)> = Vec::new();
    let mut anchor: Option<(f32, f32)> = None;
    for r in &log.records {
        let at = ms(r.at);
        match r.entry {
            Entry::Move { x, y } => match anchor {
                None => anchor = Some((x, y)),
                Some((ax, ay)) if ((x - ax).powi(2) + (y - ay).powi(2)).sqrt() > TRAVEL => {
                    anchor = Some((x, y));
                    acts.push((at, false));
                }
                _ => {}
            },
            Entry::Down { x, y, .. } | Entry::Up { x, y, .. } => {
                anchor = Some((x, y));
                acts.push((at, false));
            }
            Entry::Scroll { .. } => acts.push((at, false)),
            Entry::KeyDown { .. } => acts.push((at, true)),
            _ => {}
        }
    }
    acts.sort_by_key(|a| a.0);
    let mut out: Vec<Stretch> = Vec::new();

    // typing: a burst of keys at a steady rate with no pointer action inside it
    let mut burst: Vec<u64> = Vec::new();
    let flush = |burst: &mut Vec<u64>, out: &mut Vec<Stretch>| {
        if let (Some(&first), Some(&last)) = (burst.first(), burst.last())
            && burst.len() >= BURST_KEYS
            && last - first >= o.min_typing_ms
        {
            out.push(Stretch {
                start_ms: first,
                end_ms: (last + 250).min(duration_ms),
                speed: o.typing,
                kind: Kind::Typing,
            });
        }
        burst.clear();
    };
    for &(at, key) in &acts {
        if !key {
            flush(&mut burst, &mut out);
        } else {
            if burst.last().is_some_and(|l| at - l > BURST_GAP_MS) {
                flush(&mut burst, &mut out);
            }
            burst.push(at);
        }
    }
    flush(&mut burst, &mut out);

    // idle: nothing done for a while (the start and end of the take count as doing something)
    let mut times: Vec<u64> = vec![0];
    times.extend(acts.iter().map(|a| a.0));
    times.push(duration_ms);
    for w in times.windows(2) {
        let (a, b) = (w[0], w[1]);
        if b < a + o.min_idle_ms.max(2 * PAD_MS + 500) {
            continue;
        }
        let (s, e) = (a + PAD_MS, b - PAD_MS);
        for (s, e) in still_runs(picture, s, e, o.min_idle_ms.saturating_sub(2 * PAD_MS)) {
            out.push(Stretch { start_ms: s, end_ms: e, speed: o.idle, kind: Kind::Idle });
        }
    }
    out.sort_by_key(|s| s.start_ms);
    out
}

/// The parts of `s..e` where the picture is still (all of it when it isn't known), each at
/// least `min` long.
fn still_runs(picture: Option<&Picture>, s: u64, e: u64, min: u64) -> Vec<(u64, u64)> {
    let Some(p) = picture.filter(|p| p.every_ms > 0 && !p.change.is_empty()) else { return vec![(s, e)] };
    let mut runs = Vec::new();
    let mut from: Option<u64> = None;
    let mut t = s - s % p.every_ms;
    let close = |from: &mut Option<u64>, at: u64, runs: &mut Vec<(u64, u64)>| {
        if let Some(f) = from.take() {
            let (f, at) = (f.max(s), at.min(e));
            if at > f && at - f >= min {
                runs.push((f, at));
            }
        }
    };
    while t <= e {
        let i = (t / p.every_ms) as usize;
        // (past the samples: unknown, so still)
        let calm = p.change.get(i).is_none_or(|c| *c < STILL);
        match (calm, from) {
            (true, None) => from = Some(t),
            (false, Some(_)) => close(&mut from, t, &mut runs),
            _ => {}
        }
        t += p.every_ms;
    }
    close(&mut from, e, &mut runs);
    runs
}

/// Cuts `clips` (a take's clips, linked together) at the edges of `stretches` and gives each
/// stretch's pieces its speed, eased in and out over `ease_ms`. Only the parts of a clip that
/// play at normal speed are touched. The pieces of one stretch are linked together anew (as
/// the clips were). Returns how many stretches were made faster.
pub fn apply(s: &mut Sequence, clips: &[Id], stretches: &[Stretch], ease_ms: u64) -> usize {
    let mut made = 0;
    for st in stretches.iter().rev() {
        let (mut mids, mut afters) = (Vec::new(), Vec::new());
        for &id in clips {
            let Some(c) = s.clip(id) else { continue };
            if c.speed != 1.0 || c.speed_ramped() || c.content.is_some() {
                continue;
            }
            let (start, in_ms, out_ms) = (c.start_ms, c.in_ms, c.out_ms);
            let (a, b) = (st.start_ms.max(in_ms), st.end_ms.min(out_ms));
            if b <= a || b - a < 1_000 {
                continue;
            }
            let (ta, tb) = (start + (a - in_ms), start + (b - in_ms));
            if tb < start + (out_ms - in_ms)
                && let Some(r) = s.split(id, tb)
            {
                afters.push(r);
            }
            let piece = if ta > start {
                match s.split(id, ta) {
                    Some(r) => r,
                    None => continue,
                }
            } else {
                id
            };
            mids.push(piece);
            set_stretch_speed(s, piece, st.speed, b - a, ease_ms);
        }
        if clips.len() > 1 {
            for group in [&afters, &mids] {
                let link = Id::new();
                for id in group.iter().filter(|i| !clips.contains(i)) {
                    if let Some(c) = s.clip_mut(*id) {
                        c.link = Some(link);
                    }
                }
            }
        }
        if !mids.is_empty() {
            made += 1;
        }
    }
    made
}

/// One piece (`len` ms of its medium) at `speed`: steady, or eased in and out when there's room.
fn set_stretch_speed(s: &mut Sequence, piece: Id, speed: f32, len: u64, ease_ms: u64) {
    let speed = speed.clamp(crate::keys::SPEED_MIN, crate::keys::SPEED_MAX);
    s.set_speed(piece, speed);
    let (sp, e, d) = (speed as f64, ease_ms as f64, len as f64);
    if ease_ms == 0 || d < e * (1.0 + sp) * 1.5 {
        return;
    }
    // its length on the timeline follows from the curve: found by settling the last key
    let mut l = (d - e * (1.0 + sp)) / sp + 2.0 * e;
    for _ in 0..4 {
        let Some(c) = s.clip_mut(piece) else { return };
        let keys = vec![
            Key::new(0, 1.0),
            Key::new(ease_ms, speed),
            Key::new((l - e).max(e + 1.0).round() as u64, speed),
            Key::new(l.round() as u64, 1.0),
        ];
        c.anim.insert("speed".to_string(), keys);
        c.speed = 1.0;
        let now = c.len_ms() as f64;
        if (now - l).abs() < 2.0 {
            break;
        }
        l = now;
    }
}
