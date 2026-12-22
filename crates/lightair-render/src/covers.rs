//! A raw take's privacy cuts in the Editor. The take recorded the real picture all through them
//! (`lightair_store::privacy_cuts`); each opens as a clip over everything, on a track of its own
//! above the overlays and the guests, showing what viewers saw:
//!
//! - **Black**: a black picture across the frame.
//! - **A slate**: a compound clip holding the slate as it was, its objects rebuilt as the show's
//!   are ([`crate::raw_layout`]), over solid black.
//!
//! It's an ordinary clip: deleted, hidden, trimmed or moved, it shows what's under it. Until then
//! nothing under it may show, so:
//!
//! - Such a clip ([`Clip::cover`]) is drawn over solid black the size of the frame
//!   ([`floor`]): a slate that's see-through, missing or the wrong shape for the canvas shows
//!   black there.
//! - An edit that moves or adds the take's pictures without its covers doesn't uncover them
//!   ([`Project::keep_covered`]): the cover goes along, or another is put over them. Only what was
//!   seen without a cover before the edit, or lost it by the edit itself, stays without.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use lightair_model::Id;
use lightair_store::privacy_cuts::{self, Cuts};
use serde::{Deserialize, Serialize};

use crate::multicam::Multicam;
use crate::sequence::{
    Canvas, Clip, Content, Media, MediaKind, Part, Project, SeqMut, Sequence, ShapeKind, ShapeStyle, Span, Track,
    TrackKind,
};

/// The cover's track and clips.
pub const NAME: &str = "Privacy cut";

/// How much longer than the cut a cover is at each end: a file's pictures and the switch are a
/// frame or two apart.
const MARGIN_MS: u64 = 50;
/// Uncovered stretches shorter than this are the rounding of times, not pictures.
const LEAST_MS: u64 = 10;

/// What a cover clip covers: a cut of the raw take in folder `take` (its name), whose cover starts
/// at `from_ms` on the take's clock (the clip's own time 0).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cover {
    pub take: String,
    pub from_ms: u64,
}

/// A cut's cover on the take's clock, a little longer than the cut (`to`: `u64::MAX` for the
/// take's end).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    pub from: u64,
    pub to: u64,
    /// The cut's own end.
    cut_to: u64,
}

/// What a take says of its cuts, and when each of its videos started (by file name).
#[derive(Debug, Default)]
struct Take {
    windows: Vec<Window>,
    starts: HashMap<String, u64>,
    pauses: Vec<(u64, u64)>,
}

fn stamp(file: &Path) -> Option<(std::time::SystemTime, u64)> {
    let m = std::fs::metadata(file).ok()?;
    Some((m.modified().ok()?, m.len()))
}

type Stamps = (Option<(std::time::SystemTime, u64)>, Option<(std::time::SystemTime, u64)>);

/// A take as it was read, and what its files were then.
type Read = (Stamps, Arc<Take>);

/// The take in `folder`, read again when its files change.
fn take(folder: &Path) -> Arc<Take> {
    static READ: LazyLock<Mutex<HashMap<PathBuf, Read>>> = LazyLock::new(Default::default);
    let now = (stamp(&folder.join(privacy_cuts::FILE)), stamp(&folder.join("take.json")));
    if let Some((at, t)) = READ.lock().unwrap().get(folder)
        && *at == now
    {
        return t.clone();
    }
    let mut windows: Vec<Window> = Vec::new();
    for c in Cuts::read(folder).cuts {
        let cut_to = c.to_ms.unwrap_or(u64::MAX);
        if cut_to <= c.from_ms {
            continue;
        }
        let w = Window { from: c.from_ms.saturating_sub(MARGIN_MS), to: cut_to.saturating_add(MARGIN_MS), cut_to };
        // (two that meet are one)
        match windows.last_mut() {
            Some(last) if w.from <= last.to => (last.to, last.cut_to) = (last.to.max(w.to), last.cut_to.max(w.cut_to)),
            _ => windows.push(w),
        }
    }
    let doc: serde_json::Value =
        std::fs::read(folder.join("take.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    let starts = doc["video"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| Some((v["file"].as_str()?.to_string(), v["start_ms"].as_u64().unwrap_or(0))))
        .collect();
    let pauses = if windows.is_empty() { Vec::new() } else { lightair_store::raw_guests::pauses(folder) };
    let t = Arc::new(Take { windows, starts, pauses });
    READ.lock().unwrap().insert(folder.to_path_buf(), (now, t.clone()));
    t
}

/// The covers of the take in `folder`, on its clock.
pub fn windows(folder: &Path) -> Vec<Window> {
    take(folder).windows.clone()
}

/// The raw take a picture's file is from.
fn folder_of(m: &Media) -> Option<PathBuf> {
    m.take_folder().or_else(|| {
        m.path.ancestors().skip(1).take(4).find(|p| lightair_store::recordings::is_raw_folder(p)).map(Path::to_path_buf)
    })
}

/// Where the take's cuts are in `m`, in its own time: the stretches of it viewers didn't see.
/// Empty for what isn't a take's moving picture (a still has no time of its own).
pub fn covered(m: &Media) -> Vec<(u64, u64)> {
    if !matches!(m.kind, MediaKind::Video | MediaKind::Composition) {
        return Vec::new();
    }
    let Some(folder) = folder_of(m) else { return Vec::new() };
    let t = take(&folder);
    if t.windows.is_empty() {
        return Vec::new();
    }
    let len = m.duration_ms.max(1);
    // where the file plays on the take's clock: (there, from where in the file, how much)
    let played = match m.guest() {
        Some(g) => crate::guests::stretches(g.at_ms.unwrap_or(0), len, &t.pauses),
        None => {
            let name = m.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            vec![(t.starts.get(&name).copied().unwrap_or(0), 0, len)]
        }
    };
    let mut out = Vec::new();
    for w in &t.windows {
        for (at, from, len) in &played {
            let (a, b) = (w.from.max(*at), w.to.min(at + len));
            if b > a {
                out.push((a - at + from, b - at + from));
            }
        }
    }
    out.sort_unstable();
    out
}

/// Whether viewers didn't see `m`'s picture at `ms` (its own time).
pub fn is_covered(m: &Media, ms: u64) -> bool {
    covered(m).iter().any(|(a, b)| (*a..*b).contains(&ms))
}

fn black(size: (u32, u32)) -> Content {
    Content::Shape(ShapeStyle {
        shape: ShapeKind::Rectangle,
        width: size.0 as f32,
        height: size.1 as f32,
        fill: Some((0x000000, 1.0)),
        stroke: None,
        radius: 0.0,
    })
}

/// The solid black a cover clip is drawn over: the size of the frame, moved, sized, turned and
/// faded with it.
pub(crate) fn floor(clip: &Clip, size: (u32, u32)) -> Clip {
    Clip {
        content: Some(black(size)),
        compound: None,
        cover: None,
        crop: Default::default(),
        effects: Vec::new(),
        grade: None,
        blend: Default::default(),
        key: None,
        ..clip.clone()
    }
}

/// The part of a slate's object that shows in `w`, on the cover's time.
fn within(s: &Span, w: &Window, end: u64) -> Option<Span> {
    let (from, to) = (s.at_ms, s.at_ms + s.len_ms);
    // (what showed as the cut ended shows to its cover's end)
    let to = if to >= w.cut_to.min(end) { end.max(to) } else { to };
    let (a, b) = (from.max(w.from), to.min(end));
    if b <= a {
        return None;
    }
    let skip = a - from;
    let mut places: Vec<_> = Vec::new();
    for (t, p) in &s.places {
        match t.checked_sub(skip) {
            Some(t) if t > 0 => places.push((t, *p)),
            // (where it was by then)
            _ => places = vec![(0, *p)],
        }
    }
    Some(Span { at_ms: a - w.from, len_ms: b - a, from_ms: s.from_ms + skip, places, ..s.clone() })
}

/// The slate shown during `w`, over black, as a sequence as long as the cover (`None`: black all
/// through).
fn slate(media: &mut Vec<Media>, folder: &Path, w: &Window, end: u64, fps: f64) -> Option<Sequence> {
    let timeline = privacy_cuts::slates(folder)?;
    let parts: Vec<Part> = crate::raw_layout::slate_layout(folder, &timeline)
        .into_iter()
        .filter_map(|mut p| {
            p.spans = p.spans.iter().filter_map(|s| within(s, w, end)).collect();
            (!p.spans.is_empty()).then_some(p)
        })
        .collect();
    if parts.is_empty() {
        return None;
    }
    let size = (timeline.canvas.0.max(2), timeline.canvas.1.max(2));
    let mut seq = Sequence::new(size, 30);
    seq.fps = fps;
    let mut under = Track::empty(TrackKind::Video);
    under.name = Some("Black".into());
    let mut clip = Clip::new(Id::nil(), 0, end - w.from);
    clip.content = Some(black(size));
    under.clips.push(clip);
    seq.tracks = vec![under];
    let mut s = SeqMut::new(media, &mut seq);
    let mut placed = Vec::new();
    for mut p in parts {
        if let Some(m) = &mut p.media {
            m.set_raw_take(folder);
        }
        placed.extend(s.place_timed(p, 0));
    }
    s.mark_take_cameras(&placed);
    Some(seq)
}

/// The timeline time a clip shows its own time `s` at (at one speed).
fn at_of(c: &Clip, s: u64) -> u64 {
    c.start_ms + (s.saturating_sub(c.in_ms) as f64 / c.speed.max(0.05) as f64).round() as u64
}

/// `from` without what `cut` covers.
fn without(from: (u64, u64), cut: &[(u64, u64)]) -> Vec<(u64, u64)> {
    let mut left = vec![from];
    for (a, b) in cut {
        left = left.into_iter().flat_map(|(x, y)| [(x, y.min(*a)), (x.max(*b), y)]).filter(|(x, y)| y > x).collect();
    }
    left.retain(|(x, y)| y - x > LEAST_MS);
    left
}

/// A stretch of a clip viewers didn't see.
struct Piece {
    clip: Id,
    /// What it plays (a medium, a compound), and where in it.
    of: Id,
    source: (u64, u64),
    at: (u64, u64),
}

/// The covers of `seq` that show, and when.
pub fn covers(seq: &Sequence) -> Vec<(u64, u64)> {
    let shown = seq.tracks.iter().filter(|t| t.kind == TrackKind::Video && !t.hidden);
    shown
        .flat_map(|t| &t.clips)
        .filter(|c| c.cover.is_some() && c.transform.opacity >= 1.0)
        .map(|c| (c.start_ms, c.end_ms()))
        .collect()
}

/// The stretches of `seq`'s clips viewers didn't see (a compound clip's from what it holds).
fn pieces(seq: &Sequence, media: &[Media], compounds: &[Canvas], multicams: &[Multicam], deep: u32) -> Vec<Piece> {
    let mut out = Vec::new();
    for c in seq.tracks.iter().filter(|t| t.kind == TrackKind::Video && !t.hidden).flat_map(|t| &t.clips) {
        if c.cover.is_some() || c.content.is_some() || c.adjustment {
            continue;
        }
        let (of, windows) = match c.compound {
            Some(id) => {
                let Some(inner) = compounds.iter().find(|k| k.id == id).filter(|_| deep < 8) else { continue };
                let over = covers(&inner.sequence);
                let open = pieces(&inner.sequence, media, compounds, multicams, deep + 1);
                (id, open.iter().flat_map(|p| without(p.at, &over)).collect())
            }
            // (any angle can be switched to: all their cuts, on the multicam's time)
            None if c.angle.is_some() => {
                let cam = c.angle.as_ref().and_then(|r| multicams.iter().find(|m| m.id == r.multicam));
                let Some(cam) = cam else { continue };
                let of = |a: &crate::multicam::Angle| {
                    let m = media.iter().find(|m| m.id == a.media);
                    let start = a.offset_ms;
                    m.map(covered).unwrap_or_default().into_iter().map(move |(x, y)| (x + start, y + start))
                };
                (cam.id, cam.angles.iter().flat_map(of).collect())
            }
            None => (c.media, media.iter().find(|m| m.id == c.media).map(covered).unwrap_or_default()),
        };
        for (a, b) in windows {
            let (a, b) = (a.max(c.in_ms), b.min(c.out_ms));
            if b <= a {
                continue;
            }
            // (a clip whose speed changes: covered all through)
            let at = if c.speed_ramped() { (c.start_ms, c.end_ms()) } else { (at_of(c, a), at_of(c, b)) };
            out.push(Piece { clip: c.id, of, source: (a, b), at });
        }
    }
    out
}

/// The still pictures and made ones (text, colours) a take placed, each with its place in time.
fn stills<'a>(seq: &'a Sequence, media: &'a [Media]) -> impl Iterator<Item = &'a Clip> {
    let still = move |c: &&Clip| {
        c.cover.is_none()
            && (c.extra.get("raw_take").is_some()
                || (c.content.is_none()
                    && media.iter().any(|m| m.id == c.media && m.kind == MediaKind::Image && m.raw_take().is_some())))
    };
    seq.tracks.iter().filter(|t| t.kind == TrackKind::Video && !t.hidden).flat_map(|t| &t.clips).filter(still)
}

impl SeqMut<'_> {
    /// Covers the take in `folder`, whose clock's 0 is at `start` and which ends at `end` on its
    /// clock: a clip for each of its cuts, on a track of its own over everything. The clips.
    pub(crate) fn cover_take(&mut self, folder: &Path, start: u64, end: u64) -> Vec<Id> {
        let mut out = Vec::new();
        for w in windows(folder) {
            if w.from < end {
                out.push(self.put_cover(folder, &w, (w.from, w.to.min(end)), start + w.from, &[]));
            }
        }
        out
    }

    /// A cover for `part` of `w` (the take's clock) at `at`, on the cover track when it's free
    /// there, else on a new one at the top (`had`: covers there are elsewhere in the project).
    fn put_cover(&mut self, folder: &Path, w: &Window, part: (u64, u64), at: u64, had: &[Clip]) -> Id {
        let cover = Cover {
            take: folder.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
            from_ms: w.from,
        };
        let have =
            self.tracks.iter().flat_map(|t| &t.clips).chain(had).find(|c| c.cover.as_ref() == Some(&cover)).cloned();
        let mut clip = match have {
            // (another of a cut covered already: the same slate)
            Some(c) => Clip { content: c.content, compound: c.compound, ..Clip::new(Id::nil(), 0, 1) },
            None => {
                let mut clip = Clip::new(Id::nil(), 0, 1);
                // (as long as the cut, whatever part of it this one covers)
                let end = match w.to {
                    u64::MAX => part.1,
                    to => to,
                };
                let fps = self.fps;
                let compound = slate(self.media, folder, w, end, fps).map(|sequence| Canvas {
                    id: Id::new(),
                    name: NAME.into(),
                    sequence,
                    extra: Default::default(),
                });
                match compound {
                    Some(k) => {
                        let id = k.id;
                        // (in a compound being edited, which holds no others: black)
                        match self.compounds.push(k) {
                            true => clip.compound = Some(id),
                            false => clip.content = Some(black(self.size)),
                        }
                    }
                    None => clip.content = Some(black(self.size)),
                }
                clip
            }
        };
        clip.cover = Some(cover);
        clip.start_ms = at;
        (clip.in_ms, clip.out_ms) = (part.0 - w.from, part.1 - w.from);
        clip.speed = 1.0;
        let (id, from, to) = (clip.id, clip.start_ms, clip.end_ms());
        // over everything: the top track when it's the covers' own, else a new one
        let free = self.tracks.first().is_some_and(|t| {
            t.kind == TrackKind::Video
                && !t.hidden
                && !t.clips.is_empty()
                && t.clips.iter().all(|c| c.cover.is_some())
                && t.free(from, to, None)
        });
        if !free {
            let mut t = Track::empty(TrackKind::Video);
            t.name = Some(NAME.into());
            self.tracks.insert(0, t);
        }
        self.tracks[0].clips.push(clip);
        self.tracks[0].sort();
        id
    }
}

/// A project's canvases and compounds as an edit found them.
pub struct Before<'a> {
    pub canvases: &'a [Canvas],
    pub compounds: &'a [Canvas],
}

impl Project {
    /// After an edit: what of a raw take's cuts was covered `before` it (the project's canvases
    /// and compounds then), and what it newly shows, is covered still. Whether anything was done.
    pub fn keep_covered(&mut self, before: &Before) -> bool {
        // (most projects have no such take)
        if !self.media.iter().any(|m| !covered(m).is_empty()) {
            return false;
        }
        let mut did = false;
        // (a slate's own sequence shows what viewers saw: nothing in it is covered)
        let all = || self.canvases.iter().chain(&self.compounds);
        let clips = all().flat_map(|c| &c.sequence.tracks).flat_map(|t| &t.clips);
        let slates: Vec<Id> = clips.filter(|c| c.cover.is_some()).filter_map(|c| c.compound).collect();
        // (compounds first: what one's covered in itself needs no cover on the canvas)
        let ids: Vec<Id> = self.compounds.iter().chain(&self.canvases).map(|c| c.id).collect();
        let ids: Vec<Id> = ids.into_iter().filter(|id| !slates.contains(id)).collect();
        for id in ids {
            let was = before.canvases.iter().chain(before.compounds).find(|c| c.id == id).map(|c| &c.sequence);
            if self.seq(id).is_none_or(|s| was == Some(s.seq)) {
                continue;
            }
            did |= self.follow_covers(id, before, was);
            did |= self.cover_uncovered(id, before, was);
        }
        did
    }

    /// Covers the edit left where they were, though all they covered moved: they go along (and go
    /// when all of it's gone).
    fn follow_covers(&mut self, id: Id, before: &Before, was: Option<&Sequence>) -> bool {
        let Some(was) = was else { return false };
        let under: Vec<Piece> = pieces(was, &self.media, before.compounds, &self.multicams, 0);
        let mut moves: Vec<(Id, Option<i64>)> = Vec::new();
        let Some(now) = self.seq(id) else { return false };
        let left = pieces(now.seq, now.media, now.compounds, now.multicams, 0);
        for c in was.tracks.iter().flat_map(|t| &t.clips).filter(|c| c.cover.is_some()) {
            let same = |n: &Clip| (n.start_ms, n.in_ms, n.out_ms) == (c.start_ms, c.in_ms, c.out_ms);
            if !now.clip(c.id).is_some_and(same) {
                continue;
            }
            let hidden: Vec<&Piece> = under.iter().filter(|p| p.at.0 < c.end_ms() && p.at.1 > c.start_ms).collect();
            if hidden.is_empty() {
                continue;
            }
            let mut by: Vec<i64> = Vec::new();
            for p in &hidden {
                if let (Some(a), Some(b)) = (was.clip(p.clip), now.clip(p.clip)) {
                    by.push((b.start_ms as i64 - b.in_ms as i64) - (a.start_ms as i64 - a.in_ms as i64));
                }
            }
            let of: Vec<Id> = hidden.iter().map(|p| p.of).collect();
            // (played still, on its own or in a compound that doesn't cover it itself)
            let played = left.iter().any(|p| {
                of.contains(&p.of) || now.clip(p.clip).is_some_and(|k| k.compound.is_some() || k.angle.is_some())
            });
            match by.first() {
                None if !played => moves.push((c.id, None)),
                Some(d) if *d != 0 && by.iter().all(|x| x == d) => moves.push((c.id, Some(*d))),
                _ => {}
            }
        }
        if moves.is_empty() {
            return false;
        }
        let Some(mut s) = self.seq_mut(id) else { return false };
        for (clip, by) in moves {
            let Some((t, i)) = s.find(clip) else { continue };
            match by {
                None => {
                    s.tracks[t].clips.remove(i);
                }
                Some(d) => {
                    s.tracks[t].clips[i].start_ms = s.tracks[t].clips[i].start_ms.saturating_add_signed(d);
                    s.tracks[t].sort();
                }
            }
        }
        // (two brought onto each other: the later one on a track of its own)
        let mut t = 0;
        while t < s.tracks.len() {
            let clash =
                s.tracks[t].clips.windows(2).position(|c| c[0].cover.is_some() && c[0].end_ms() > c[1].start_ms);
            match clash {
                Some(i) => {
                    let c = s.tracks[t].clips.remove(i + 1);
                    let mut own = Track::empty(TrackKind::Video);
                    own.name = Some(NAME.into());
                    own.clips.push(c);
                    s.tracks.insert(0, own);
                    t = 0;
                }
                None => t += 1,
            }
        }
        true
    }

    /// Puts covers over what the edit shows uncovered that wasn't seen so before it.
    fn cover_uncovered(&mut self, id: Id, before: &Before, was: Option<&Sequence>) -> bool {
        // what was seen uncovered before, by what it plays
        let mut seen: HashMap<Id, Vec<(u64, u64)>> = HashMap::new();
        // and what lost its cover to the edit itself: a cover gone, hidden, trimmed or moved, and
        // nothing else (one a ripple took along wasn't taken off)
        let touched: Vec<(u64, u64)> = match (was, self.seq(id)) {
            (Some(was), Some(now)) if !others_moved(was, now.seq) => {
                let on = covers(now.seq);
                covers(was).into_iter().flat_map(|c| without(c, &on)).collect()
            }
            _ => Vec::new(),
        };
        // (in a compound: only in its own, it's not seen apart from the clips that play it)
        for c in before.canvases.iter().chain(before.compounds.iter().filter(|c| c.id == id)) {
            let over = covers(&c.sequence);
            for p in pieces(&c.sequence, &self.media, before.compounds, &self.multicams, 0) {
                let mut open = without(p.at, &over);
                if c.id == id {
                    // (still where it was: the edit took its cover away)
                    let there = self.seq(id).and_then(|s| Some((s.clip(p.clip)?.start_ms, s.clip(p.clip)?.in_ms)));
                    if there == c.sequence.clip(p.clip).map(|k| (k.start_ms, k.in_ms)) {
                        let (a, b) = p.at;
                        open.extend(touched.iter().map(|t| (t.0.max(a), t.1.min(b))).filter(|(x, y)| y > x));
                    }
                }
                let Some(k) = c.sequence.clip(p.clip) else { continue };
                let source = |t: u64| k.source_held(t);
                for (a, b) in open {
                    let s = if k.speed_ramped() { p.source } else { (source(a), source(b.saturating_sub(1)) + 1) };
                    seen.entry(p.of).or_default().push(s);
                }
            }
        }
        // the take's stills moved out from under one
        let mut out: Vec<(u64, u64, Option<Id>)> = Vec::new();
        if let (Some(was), Some(now)) = (was, self.seq(id)) {
            let (then, on) = (covers(was), covers(now.seq));
            for c in stills(was, &self.media) {
                let Some(n) = now.clip(c.id).filter(|n| n.start_ms != c.start_ms) else { continue };
                let by = n.start_ms as i64 - c.start_ms as i64;
                for (a, b) in &then {
                    let (a, b) = ((*a).max(c.start_ms), (*b).min(c.end_ms()));
                    if b > a {
                        let at =
                            (a.saturating_add_signed(by).max(n.start_ms), b.saturating_add_signed(by).min(n.end_ms()));
                        out.extend(without(at, &on).into_iter().map(|(a, b)| (a, b, None)));
                    }
                }
            }
        }
        let Some(now) = self.seq(id) else { return false };
        let over = covers(now.seq);
        for p in pieces(now.seq, now.media, now.compounds, now.multicams, 0) {
            let Some(k) = now.clip(p.clip) else { continue };
            let known = seen.get(&p.of).cloned().unwrap_or_default();
            for (a, b) in without(p.at, &over) {
                if k.speed_ramped() {
                    if known.is_empty() {
                        out.push((a, b, None));
                    }
                    continue;
                }
                for (x, y) in without((k.source_held(a), k.source_held(b.saturating_sub(1)) + 1), &known) {
                    out.push((
                        at_of(k, x),
                        at_of(k, y),
                        (k.compound.is_none() && k.angle.is_none()).then_some(k.media),
                    ));
                }
            }
        }
        let did = !out.is_empty();
        let had = before.canvases.iter().chain(before.compounds).flat_map(|c| &c.sequence.tracks);
        let had: Vec<Clip> = had.flat_map(|t| &t.clips).filter(|c| c.cover.is_some()).cloned().collect();
        for (a, b, of) in out {
            let Some(mut s) = self.seq_mut(id) else { return did };
            for (a, b) in without((a, b), &covers(s.seq)) {
                s.cover_stretch(a, b, of, &had);
            }
        }
        did
    }
}

/// Whether a clip that isn't a cover plays elsewhere, or another part of its medium, in `now`.
fn others_moved(was: &Sequence, now: &Sequence) -> bool {
    was.tracks
        .iter()
        .flat_map(|t| &t.clips)
        .filter(|c| c.cover.is_none())
        .any(|c| now.clip(c.id).is_some_and(|n| (n.start_ms, n.in_ms, n.out_ms) != (c.start_ms, c.in_ms, c.out_ms)))
}

impl SeqMut<'_> {
    /// Covers `a` to `b` on the timeline: with the cut's own cover where medium `of` is a take's
    /// there, else with black.
    fn cover_stretch(&mut self, a: u64, b: u64, of: Option<Id>, had: &[Clip]) {
        let own = of.and_then(|m| self.media(m).cloned()).filter(|m| m.guest().is_none()).and_then(|m| {
            let folder = folder_of(&m)?;
            let t = take(&folder);
            let k = self
                .tracks
                .iter()
                .flat_map(|t| &t.clips)
                .find(|c| c.media == m.id && c.content.is_none() && c.start_ms <= a && c.end_ms() > a)?;
            if k.speed != 1.0 || k.speed_ramped() {
                return None;
            }
            let name = m.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let from = k.source_held(a) + t.starts.get(&name).copied().unwrap_or(0);
            let w = t.windows.iter().find(|w| w.from <= from + LEAST_MS && from < w.to).copied()?;
            let from = from.max(w.from);
            Some((folder, w, (from, (from + (b - a)).min(w.to))))
        });
        match own {
            Some((folder, w, part)) => {
                self.put_cover(&folder, &w, part, a, had);
            }
            None => {
                let mut clip = Clip::new(Id::nil(), a, b - a);
                clip.content = Some(black(self.size));
                clip.cover = Some(Cover { take: String::new(), from_ms: 0 });
                let mut t = Track::empty(TrackKind::Video);
                t.name = Some(NAME.into());
                t.clips.push(clip);
                self.tracks.insert(0, t);
            }
        }
    }
}

/// The black over a medium's own cuts when it's looked at on its own (the source viewer): `seq`
/// plays `m` from its start.
pub fn cover_medium(seq: &mut Sequence, m: &Media) {
    let size = seq.size;
    let windows = covered(m);
    if windows.is_empty() {
        return;
    }
    let mut t = Track::empty(TrackKind::Video);
    t.name = Some(NAME.into());
    for (a, b) in windows {
        let mut clip = Clip::new(Id::nil(), a, b - a);
        clip.content = Some(black(size));
        clip.cover = Some(Cover { take: String::new(), from_ms: 0 });
        t.clips.push(clip);
    }
    seq.tracks.insert(0, t);
}
