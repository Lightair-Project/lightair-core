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
//! - What's covered is decided for each clip, from the time of its file it shows and the take's own
//!   cuts ([`hidden`]), not from where covers are. Only the person deleting, hiding, trimming or
//!   moving a cover itself uncovers anything, and the action says so
//!   ([`Sequence::act_on_cover`]); it's never told from what an edit left. The clips under it then
//!   keep that as the person's choice ([`Clip::uncovered`]), which goes with them (a move, a
//!   split, a copy). After every edit whatever else isn't under a cover gets one
//!   ([`Project::keep_covered`]).
//! - The renderer asks the same ([`bare`]): a frame that would show some of a cut with no cover over
//!   it is black, whatever made it so.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use lightair_model::Id;
use lightair_store::privacy_cuts::{self, Cuts};
use serde::{Deserialize, Serialize};

use crate::multicam::Multicam;
use crate::sequence::{
    Canvas, Clip, Content, Media, MediaKind, Part, Project, SeqMut, SeqRef, Sequence, ShapeKind, ShapeStyle, Span,
    Track, TrackKind,
};

/// The cover's track and clips.
pub const NAME: &str = "Privacy cut";

/// How much longer than the cut a cover is at each end: a file's pictures and the switch are a
/// frame or two apart.
const MARGIN_MS: u64 = 50;
/// Uncovered stretches this short at the ends of a cut are the rounding of times, not pictures.
const LEAST_MS: u64 = 10;

/// A cover put over less than this is this long, where the cut is.
const SHORTEST_MS: u64 = 100;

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
    /// The cuts as they were, those on and off in one pause among them.
    cuts: Vec<(u64, u64)>,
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
    let mut cuts = Vec::new();
    for c in Cuts::read(folder).cuts {
        let cut_to = c.to_ms.unwrap_or(u64::MAX);
        cuts.push((c.from_ms, cut_to));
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
    let pauses = if cuts.is_empty() { Vec::new() } else { lightair_store::raw_guests::pauses(folder) };
    let t = Arc::new(Take { windows, cuts, starts, pauses });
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
    // a guest's own file runs through the take's pauses: what it has of one that a cut reached (on
    // the take's clock a pause is a moment, so whether the cut was on all through it isn't known)
    if m.guest().is_some() {
        for (pause, len) in t.pauses.iter().filter(|(at, _)| t.cuts.iter().any(|(a, b)| a <= at && at <= b)) {
            let before: u64 = t.pauses.iter().filter(|(at, _)| at < pause).map(|p| p.1).sum();
            let began = m.guest().and_then(|g| g.at_ms).unwrap_or(0);
            let from = (pause + before) as i64 - began;
            let (a, b) = (from.max(0) as u64, (from + *len as i64).clamp(0, m.duration_ms as i64) as u64);
            if b > a {
                out.push((a, b));
            }
        }
    }
    out.sort_unstable();
    // (stretches that meet are one)
    let mut joined: Vec<(u64, u64)> = Vec::new();
    for (a, b) in out {
        match joined.last_mut() {
            Some(last) if a <= last.1 => last.1 = last.1.max(b),
            _ => joined.push((a, b)),
        }
    }
    joined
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
        extra: Default::default(),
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

/// The timeline time a clip first shows its own time `s` at.
fn at_of(c: &Clip, s: u64) -> u64 {
    if !c.speed_ramped() {
        return c.start_ms + (s.saturating_sub(c.in_ms) as f64 / c.speed.max(0.05) as f64).round() as u64;
    }
    let (mut a, mut b) = (c.start_ms, c.end_ms());
    while a < b {
        let mid = a + (b - a) / 2;
        if c.source_held(mid) < s { a = mid + 1 } else { b = mid }
    }
    a
}

/// `from` without what `cut` covers. What's left of a moment at its ends is the rounding of times
/// (and within the covers' margin); anywhere else it's a picture.
pub(crate) fn without(from: (u64, u64), cut: &[(u64, u64)]) -> Vec<(u64, u64)> {
    let mut left = all_without(from, cut);
    left.retain(|(x, y)| y - x > LEAST_MS || (*x != from.0 && *y != from.1));
    left
}

/// [`without`], every moment of what's left.
fn all_without(from: (u64, u64), cut: &[(u64, u64)]) -> Vec<(u64, u64)> {
    let mut left = vec![from];
    for (a, b) in cut {
        left = left.into_iter().flat_map(|(x, y)| [(x, y.min(*a)), (x.max(*b), y)]).filter(|(x, y)| y > x).collect();
    }
    left
}

/// Where a take placed a made picture (text, a colour) or a still, which have no time of their own:
/// in what's kept on its clip ([`Clip::extra`]), the take's folder and how far the take's clock is
/// from the clip's own time.
const PLACED: &str = "raw_take";

/// Says clip `c`, just placed, shows the take in `folder` from its own time on the take's clock.
pub(crate) fn placed_by(c: &mut Clip, folder: &Path) {
    c.extra.insert(PLACED.into(), serde_json::json!([folder, 0]));
}

fn placed(c: &Clip) -> Option<(PathBuf, i64)> {
    serde_json::from_value(c.extra.get(PLACED)?.clone()).ok()
}

/// Clip `c`'s own time now starts over (0) `by` ms of it further on: the take's clock kept, and what
/// the person uncovered is still the same part of it.
pub(crate) fn restarted(c: &mut Clip, by: i64) {
    let on = |t: u64| (t as i64).saturating_sub(by).max(0) as u64;
    c.uncovered = c.uncovered.iter().map(|(a, b)| (on(*a), on(*b))).filter(|(a, b)| b > a).collect();
    if let Some((folder, at)) = placed(c) {
        c.extra.insert(PLACED.into(), serde_json::json!([folder, at + by]));
    }
}

/// What there is to look a clip up in.
#[derive(Clone, Copy)]
struct In<'a> {
    media: &'a [Media],
    compounds: &'a [Canvas],
    multicams: &'a [Multicam],
}

impl<'a> In<'a> {
    fn of(s: &SeqRef<'a>) -> In<'a> {
        In { media: s.media, compounds: s.compounds, multicams: s.multicams }
    }
}

/// The stretches of what `c` plays that viewers didn't see, in its own time.
fn cuts_in(c: &Clip, of: In, deep: u32) -> Vec<(u64, u64)> {
    if c.cover.is_some() || c.adjustment {
        return Vec::new();
    }
    if let Some((folder, at)) = placed(c) {
        let own = |t: u64| (t as i64).saturating_sub(at).max(0) as u64;
        return take(&folder).windows.iter().map(|w| (own(w.from), own(w.to.min(i64::MAX as u64)))).collect();
    }
    if c.content.is_some() {
        return Vec::new();
    }
    if let Some(id) = c.compound {
        // (what it shows bare: covered in itself, it needs none over it)
        let Some(inner) = of.compounds.iter().find(|k| k.id == id).filter(|_| deep < 8) else { return Vec::new() };
        return bare_in(&inner.sequence, of, deep + 1).into_iter().map(|b| b.at).collect();
    }
    if let Some(r) = c.angle {
        // (any angle can be switched to: all their cuts, on the multicam's time)
        let cam = of.multicams.iter().find(|m| m.id == r.multicam);
        let angle = |a: &crate::multicam::Angle| {
            let cuts = of.media.iter().find(|m| m.id == a.media).map(covered).unwrap_or_default();
            let start = a.offset_ms;
            cuts.into_iter().map(move |(x, y)| (x + start, y + start))
        };
        return cam.map(|m| m.angles.iter().flat_map(angle).collect()).unwrap_or_default();
    }
    of.media.iter().find(|m| m.id == c.media).map(covered).unwrap_or_default()
}

/// The stretches of what clip `c` of `seq` plays (its own time) that stay hidden: viewers didn't see
/// them, and the person hasn't uncovered them.
pub fn hidden(seq: SeqRef<'_>, c: &Clip) -> Vec<(u64, u64)> {
    cuts_in(c, In::of(&seq), 0).into_iter().flat_map(|w| without(w, &c.uncovered)).collect()
}

/// A stretch of a clip that stays hidden.
#[derive(Clone, Copy)]
struct Piece {
    clip: Id,
    track: usize,
    at: (u64, u64),
    /// Its start and its end are the cut's own, not where the clip begins or ends inside it.
    edges: (bool, bool),
}

/// The stretches of `seq`'s clips that stay hidden, where they'd show: a transition holds a clip's
/// picture past its ends.
fn pieces(seq: &Sequence, of: In, deep: u32) -> Vec<Piece> {
    let mut out = Vec::new();
    for (track, t) in seq.tracks.iter().enumerate().filter(|(_, t)| t.kind == TrackKind::Video && !t.hidden) {
        for (i, c) in t.clips.iter().enumerate() {
            let mut cuts: Vec<(u64, u64)> =
                cuts_in(c, of, deep).into_iter().flat_map(|w| without(w, &c.uncovered)).collect();
            cuts.sort_unstable();
            for (a, b) in cuts {
                let edges = (a > c.in_ms, b < c.out_ms);
                let (a, b) = (a.max(c.in_ms), b.min(c.out_ms));
                if b <= a {
                    continue;
                }
                let mut at = (at_of(c, a), at_of(c, b).min(c.end_ms()));
                let into = c.transition.map(|x| x.window(c.start_ms));
                let on = t.clips.get(i + 1).and_then(|n| n.transition.map(|x| x.window(n.start_ms)));
                for (from, to) in into.into_iter().chain(on) {
                    if from <= at.1 && at.0 <= to {
                        at = (at.0.min(from), at.1.max(to));
                    }
                }
                out.push(Piece { clip: c.id, track, at, edges });
            }
        }
    }
    out
}

/// Whether cover clip `c` on `t` is over the whole frame, solid, all along.
fn whole(t: &Track, c: &Clip) -> bool {
    let tr = &c.transform;
    c.cover.is_some()
        && t.kind == TrackKind::Video
        && !t.hidden
        && t.opacity.is_none_or(|o| o >= 1.0)
        && t.blend.is_normal()
        && tr.opacity >= 1.0
        && tr.scale >= 0.999
        && (tr.x, tr.y, tr.rotation) == (0.0, 0.0, 0.0)
        && c.keyframes.is_empty()
        && c.anim.is_empty()
        && c.motion.is_none()
        && (c.fade_in_ms, c.fade_out_ms) == (0, 0)
        && c.transition.is_none()
        && t.clips.iter().all(|n| n.transition.is_none() || n.start_ms != c.end_ms())
        && c.crop == (0.0, 0.0, 0.0, 0.0)
        && c.radius == 0.0
        && c.tilt == (0.0, 0.0)
        && c.masks.is_empty()
        && c.key.is_none()
        && c.blend.is_normal()
        && c.frame.is_none()
}

/// The covers of `seq` that hide the whole frame, on the tracks over `under`, and when.
fn over(seq: &Sequence, under: usize) -> Vec<(u64, u64)> {
    let tracks = seq.tracks.iter().take(under);
    tracks.flat_map(|t| t.clips.iter().filter(|c| whole(t, c))).map(|c| (c.start_ms, c.end_ms())).collect()
}

/// The covers of `seq` that hide the whole frame of what's under them, and when.
pub fn covers(seq: &Sequence) -> Vec<(u64, u64)> {
    over(seq, usize::MAX)
}

/// The pieces of `seq` that stay hidden and aren't under a cover.
fn bare_in(seq: &Sequence, of: In, deep: u32) -> Vec<Piece> {
    let all = pieces(seq, of, deep);
    all.into_iter()
        .flat_map(|p| {
            // (a moment left at the cut's own edge is within its cover's margin)
            let margin = move |(x, y): &(u64, u64)| {
                y - x <= LEAST_MS && ((*x == p.at.0 && p.edges.0) || (*y == p.at.1 && p.edges.1))
            };
            let bare = all_without(p.at, &over(seq, p.track));
            bare.into_iter().filter(move |w| !margin(w)).map(move |at| Piece { at, ..p })
        })
        .collect()
}

/// Where a frame of `seq` would show some of a cut with no cover over it (there should be none).
pub(crate) fn bare(seq: SeqRef<'_>) -> Vec<(u64, u64)> {
    bare_in(seq.seq, In::of(&seq), 0).into_iter().map(|p| p.at).collect()
}

/// `seq` without its covers, to tell an edit that changed something else too.
fn rest(seq: &Sequence) -> Sequence {
    let mut s = seq.clone();
    for t in &mut s.tracks {
        t.clips.retain(|c| c.cover.is_none());
    }
    s.tracks.retain(|t| !t.clips.is_empty());
    s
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

/// The covers the person acted on in an edit still under way (their clips' ids), for
/// [`Project::keep_covered`] at its end. Not a part of the sequence: never saved, and two that
/// differ only here are the same.
#[derive(Debug, Clone, Default)]
pub struct Acted(Vec<Id>);

impl PartialEq for Acted {
    fn eq(&self, _: &Acted) -> bool {
        true
    }
}

impl Sequence {
    /// The person deletes, hides, trims or moves clip `clip` itself: if it's a privacy cut's cover,
    /// this alone is what lets the edit uncover what it hid. For actions that name the clip; an edit
    /// that reaches a cover on its way (a range, everything under the playhead, a gap closing)
    /// doesn't say so, and what it bares is covered again.
    pub fn act_on_cover(&mut self, clip: Id) {
        if self.clip(clip).is_some_and(|c| c.cover.is_some()) && !self.acted.0.contains(&clip) {
            self.acted.0.push(clip);
        }
    }

    /// [`Sequence::act_on_cover`] for all of track `t`: hiding, showing or deleting the covers'
    /// own track is done to them.
    fn act_on_track(&mut self, t: usize) {
        let clips: Vec<Id> = self.tracks.get(t).into_iter().flat_map(|t| &t.clips).map(|c| c.id).collect();
        clips.into_iter().for_each(|c| self.act_on_cover(c));
    }

    /// Hides or shows video track `t`.
    pub fn set_hidden(&mut self, t: usize, hidden: bool) {
        self.act_on_track(t);
        if let Some(t) = self.tracks.get_mut(t) {
            t.hidden = hidden;
        }
    }

    /// Takes away track `t` with its clips (a kind's last track stays, emptied).
    pub fn delete_track(&mut self, t: usize) {
        self.act_on_track(t);
        let Some(kind) = self.tracks.get(t).map(|t| t.kind) else { return };
        if self.tracks.iter().filter(|t| t.kind == kind).count() > 1 {
            self.tracks.remove(t);
        } else {
            self.tracks[t].clips.clear();
        }
    }
}

/// A project's canvases and compounds as an edit found them.
pub struct Before<'a> {
    pub canvases: &'a [Canvas],
    pub compounds: &'a [Canvas],
}

impl Project {
    /// After an edit (`before`: the project's canvases and compounds then): what of a raw take's
    /// cuts it would show is covered. Only what the person did to a cover itself uncovers, as the
    /// action on it said ([`Sequence::act_on_cover`]), and only what that cover hid. Whether
    /// anything was done.
    pub fn keep_covered(&mut self, before: &Before) -> bool {
        // (taken off whatever comes of it: they stand for this edit alone)
        let acts = self.take_acts();
        let takes = |m: &Media| !covered(m).is_empty();
        let mut clips = self.canvases.iter().chain(&self.compounds).flat_map(|c| &c.sequence.tracks);
        // (most projects have no such take)
        if !self.media.iter().any(takes) && !clips.any(|t| t.clips.iter().any(|c| placed(c).is_some())) {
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
            let Some(now) = self.seq(id).map(|s| s.seq) else { continue };
            if was == Some(now) {
                continue;
            }
            let acted = acts.iter().find(|a| a.0 == id).map(|a| a.1.as_slice()).unwrap_or_default();
            if let Some(was) = was {
                // (with anything else changed too, the covers come back: this can only refuse)
                match rest(was) == rest(now) {
                    true => did |= self.uncover(id, was, acted, before),
                    false => did |= self.follow_covers(id, was, before),
                }
            }
            did |= self.cover_bare(id, before);
            if let Some(was) = was {
                did |= self.drop_idle_covers(id, was, before, acted);
            }
        }
        did
    }

    /// The covers the person acted on since the last time ([`Sequence::act_on_cover`]), by the
    /// sequence they're in; taken off it.
    fn take_acts(&mut self) -> Vec<(Id, Vec<Id>)> {
        let all = self.canvases.iter_mut().chain(&mut self.compounds);
        all.map(|c| (c.id, std::mem::take(&mut c.sequence.acted.0))).filter(|(_, a)| !a.is_empty()).collect()
    }

    /// Forgets what was done to covers: the edit came to nothing.
    pub fn forget_acts(&mut self) {
        self.take_acts();
    }

    /// The person acted on the covers `acted` of sequence `id`, and on nothing else: what they hid
    /// and nothing hides now is uncovered; what they're put over is no longer.
    fn uncover(&mut self, id: Id, was: &Sequence, acted: &[Id], before: &Before) -> bool {
        let one = |seq: &Sequence, c: &Id| {
            let (t, i) = seq.find(*c)?;
            let (t, c) = (t, &seq.tracks[t].clips[i]);
            whole(&seq.tracks[t], c).then_some((t, (c.start_ms, c.end_ms())))
        };
        let Some(s) = self.seq(id) else { return false };
        // where each was over something, and is
        let then: Vec<(usize, (u64, u64))> = acted.iter().filter_map(|c| one(was, c)).collect();
        let now: Vec<(usize, (u64, u64))> = acted.iter().filter_map(|c| one(s.seq, c)).collect();
        if then.is_empty() && now.is_empty() {
            return false;
        }
        let of = In { media: &self.media, compounds: before.compounds, multicams: &self.multicams };
        let hid = pieces(was, of, 0);
        let mut chosen: Vec<(Id, Vec<(u64, u64)>)> = Vec::new();
        for (track, c) in s.seq.tracks.iter().enumerate().flat_map(|(t, tr)| tr.clips.iter().map(move |c| (t, c))) {
            let at = |(a, b): (u64, u64)| (at_of(c, a), at_of(c, b).min(c.end_ms()));
            // `x` to `y` of the timeline, a part of where `cut` of the clip's own time shows
            let own = |(x, y): (u64, u64), cut: (u64, u64)| {
                let (from, to) = at(cut);
                let a = if x <= from { cut.0 } else { c.source_held(x) };
                (a, if y >= to { cut.1 } else { c.source_held(y) })
            };
            let inside = |(a, b): (u64, u64)| (a.max(c.in_ms), b.min(c.out_ms));
            let shows = |(a, b): &(u64, u64)| b > a;
            let mut open: Vec<(u64, u64)> = Vec::new();
            let back: Vec<(u64, u64)> = now.iter().filter(|n| n.0 < track).map(|n| n.1).collect();
            for u in &c.uncovered {
                // (where it doesn't show, as it was)
                open.extend(without(*u, &[(c.in_ms, c.out_ms)]));
                let u = inside(*u);
                if shows(&u) {
                    open.extend(without(at(u), &back).into_iter().map(|w| own(w, u)));
                }
            }
            // (what stayed hidden, under one of them then)
            if hid.iter().any(|p| p.clip == c.id) {
                let was_on = was.find(c.id).map_or(0, |f| f.0);
                let on = over(s.seq, track);
                for cut in hidden(s, c).into_iter().map(inside) {
                    if !shows(&cut) {
                        continue;
                    }
                    for (x, y) in without(at(cut), &on) {
                        for (_, (a, b)) in then.iter().filter(|t| t.0 < was_on) {
                            // (a moment more: the rounding of times)
                            let w = (x.max(a.saturating_sub(LEAST_MS)), y.min(b + LEAST_MS));
                            open.extend(Some(w).filter(shows).map(|w| own(w, cut)));
                        }
                    }
                }
            }
            open.sort_unstable();
            if open != c.uncovered {
                chosen.push((c.id, open));
            }
        }
        let did = !chosen.is_empty();
        let Some(mut s) = self.seq_mut(id) else { return false };
        for (clip, open) in chosen {
            if let Some(c) = s.clip_mut(clip) {
                c.uncovered = open;
            }
        }
        did
    }

    /// Covers the edit left where they were, though all they covered moved, go along.
    fn follow_covers(&mut self, id: Id, was: &Sequence, before: &Before) -> bool {
        let of = In { media: &self.media, compounds: before.compounds, multicams: &self.multicams };
        let under = pieces(was, of, 0);
        let mut moves: Vec<(Id, i64)> = Vec::new();
        let Some(now) = self.seq(id) else { return false };
        for (t, c) in was.tracks.iter().enumerate().flat_map(|(t, tr)| tr.clips.iter().map(move |c| (t, c))) {
            let same = |n: &Clip| (n.start_ms, n.in_ms, n.out_ms) == (c.start_ms, c.in_ms, c.out_ms);
            if c.cover.is_none() || !now.clip(c.id).is_some_and(same) {
                continue;
            }
            let hides = under.iter().filter(|p| p.track > t && p.at.0 < c.end_ms() && p.at.1 > c.start_ms);
            let mut by: Vec<i64> = hides
                .filter_map(|p| was.clip(p.clip).zip(now.clip(p.clip)))
                .map(|(a, b)| (b.start_ms as i64 - b.in_ms as i64) - (a.start_ms as i64 - a.in_ms as i64))
                .collect();
            by.dedup();
            if let [d] = by[..]
                && d != 0
            {
                moves.push((c.id, d));
            }
        }
        let did = !moves.is_empty();
        let Some(mut s) = self.seq_mut(id) else { return false };
        for (clip, d) in moves {
            let Some((t, i)) = s.find(clip) else { continue };
            let start = s.tracks[t].clips[i].start_ms.saturating_add_signed(d);
            let end = start + s.tracks[t].clips[i].len_ms();
            // (one something's in the way of stays: what it hid is covered anew)
            if s.tracks[t].free(start, end, Some(clip)) {
                s.tracks[t].clips[i].start_ms = start;
                s.tracks[t].sort();
            }
        }
        did
    }

    /// Puts covers over what sequence `id` shows of a cut under none.
    fn cover_bare(&mut self, id: Id, before: &Before) -> bool {
        let had = before.canvases.iter().chain(before.compounds).flat_map(|c| &c.sequence.tracks);
        let had: Vec<Clip> = had.flat_map(|t| &t.clips).filter(|c| c.cover.is_some()).cloned().collect();
        let Some(s) = self.seq(id) else { return false };
        let bare = bare_in(s.seq, In::of(&s), 0);
        for p in &bare {
            let Some(mut s) = self.seq_mut(id) else { return false };
            // (one put for another of them can be over it: it's on top)
            let track = s.seq.find(p.clip).map_or(usize::MAX, |f| f.0);
            for (a, b) in all_without(p.at, &over(s.seq, track)) {
                // (a moment between two covers: with some of what's around it, to be a clip)
                let more = SHORTEST_MS.saturating_sub(b - a) / 2;
                let (a, b) = (a.saturating_sub(more).max(p.at.0), (b + more).min(p.at.1));
                s.cover_stretch(a, b, p.clip, &had);
            }
        }
        !bare.is_empty()
    }

    /// Takes away the covers of sequence `id` that hid some of a cut before the edit and hide
    /// nothing now. (Never one the person `acted` on: hidden, it's there to be shown again.)
    fn drop_idle_covers(&mut self, id: Id, was: &Sequence, before: &Before, acted: &[Id]) -> bool {
        let hides = |seq: &Sequence, all: &[Piece], c: Id| {
            let Some((t, i)) = seq.find(c) else { return false };
            let c = &seq.tracks[t].clips[i];
            all.iter().any(|p| p.track > t && p.at.0 < c.end_ms() && p.at.1 > c.start_ms)
        };
        let of = In { media: &self.media, compounds: before.compounds, multicams: &self.multicams };
        let then = pieces(was, of, 0);
        let Some(s) = self.seq(id) else { return false };
        let now = pieces(s.seq, In::of(&s), 0);
        let covers = s.seq.tracks.iter().flat_map(|t| &t.clips).filter(|c| c.cover.is_some());
        let idle: Vec<Id> = covers
            .map(|c| c.id)
            .filter(|c| !acted.contains(c))
            .filter(|c| hides(was, &then, *c) && !hides(s.seq, &now, *c))
            .collect();
        let Some(mut s) = self.seq_mut(id) else { return false };
        for c in &idle {
            if let Some((t, i)) = s.find(*c) {
                s.tracks[t].clips.remove(i);
            }
        }
        !idle.is_empty()
    }
}

impl SeqMut<'_> {
    /// Covers `a` to `b` on the timeline over `clip`: with the cut's own cover where the clip's a
    /// take's file as it ran, else with black.
    fn cover_stretch(&mut self, a: u64, b: u64, clip: Id, had: &[Clip]) {
        let plain = |c: &&Clip| {
            c.content.is_none() && c.compound.is_none() && c.angle.is_none() && c.speed == 1.0 && !c.speed_ramped()
        };
        let own = self.clip(clip).filter(plain).cloned().and_then(|k| {
            let m = self.media(k.media).filter(|m| m.guest().is_none() && m.kind != MediaKind::Image)?;
            let folder = folder_of(m)?;
            let t = take(&folder);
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
