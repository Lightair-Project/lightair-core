//! A raw recording as its scenes: the timeline shows one clip each time a scene was on air, the
//! take's sound running whole under them, and the switches' own transitions between.
//!
//! - **A scene clip** ([`Clip::scene`]) is a compound clip: its compound holds the scene's objects as
//!   they were ([`crate::raw_layout`]), each visit to a scene with a compound of its own, so two visits
//!   are edited apart. The compound begins when the scene came on and ends when it was gone, its
//!   transitions in and out included; the clips meet halfway through a transition, which plays over
//!   their cut.
//! - **Drawing** takes the scenes apart again ([`unfold`]): their objects are drawn on the canvas as if
//!   they lay on its own tracks. So a switch moves and fades each object as Live's compositor did, a
//!   zoom of the canvas shows a screen's own pixels and leaves a camera where it is, and a pointer is
//!   followed inside a scene. A scene changed as one picture (scaled, turned, with effects of its own)
//!   is drawn as one, as any compound.
//! - **Its sound goes with it** ([`Project::settle`], after every edit): what was cut out, moved or sped
//!   up on the scenes is on the take's sound tracks too, and on the canvas's zooms.
//! - What wasn't a scene's stays on the canvas: the show's overlays, over them all; they go along too.

use std::collections::HashMap;
use std::ops::Range;
use std::path::Path;

use lightair_model::{Direction, Id, TransitionKind as LiveKind};
use lightair_store::raw_timeline::{Timeline, Visit};
use serde::{Deserialize, Serialize};

use crate::covers::Before;
use crate::sequence::{
    Canvas, Clip, Media, Project, SeqMut, Sequence, Track, TrackKind, Transform, Transition, TransitionKind,
    TransitionSound,
};

/// What a clip is of a raw recording's show: one of its scenes on air, or its sound under them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OfScene {
    /// The same for every scene and sound of one recording put on a canvas.
    pub take: Id,
    /// The scene it is (Live's id); none: the recording's sound, or an overlay over its scenes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scene: Option<Id>,
    /// The recording's time where the scene's own begins.
    #[serde(default)]
    pub from_ms: u64,
}

/// A recording's file's own name, without the recording's before it ("The show · 23 Dec, 10:00 · Mic").
pub fn own_name(m: &Media) -> &str {
    let last = m.name.rsplit(" · ").next().unwrap_or(&m.name);
    if m.take_folder().is_some() && !last.trim().is_empty() { last } else { &m.name }
}

/// What a scene's object was, for a Move to find it in the next scene.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WasObject {
    pub source: Id,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<Id>,
    /// Its box (shares of the canvas), and the clip's scale that fits it.
    pub size: (f32, f32),
    pub scale: f32,
}

impl Clip {
    /// It's a scene of a raw recording.
    pub fn is_scene(&self) -> bool {
        self.compound.is_some() && self.scene.as_ref().is_some_and(|s| s.scene.is_some())
    }

    /// The recording's scenes or sound it's of.
    fn take(&self) -> Option<Id> {
        self.scene.as_ref().map(|s| s.take)
    }

    /// The scene is as it was: nothing done to its picture as a whole, so its objects can be drawn on
    /// the canvas themselves.
    fn plain_scene(&self) -> bool {
        self.is_scene()
            && self.transform == Transform::default()
            && self.keyframes.is_empty()
            && self.anim.is_empty()
            && self.filter.is_none()
            && self.effects.is_empty()
            && self.crop == (0.0, 0.0, 0.0, 0.0)
            && !self.flip_h
            && !self.flip_v
            && self.radius == 0.0
            && self.border.is_none()
            && self.motion.is_none()
            && self.blend.is_normal()
            && self.key.is_none()
            && self.masks.is_empty()
            && self.hidden.is_empty()
            && self.tilt == (0.0, 0.0)
            && self.grade.is_none()
            && self.frame.is_none()
            && self.reframe.is_none()
            && self.stabilise.is_none()
            && (self.fade_in_ms, self.fade_out_ms) == (0, 0)
            && !self.speed_ramped()
            && self.speed > 0.0
    }
}

/// The part of `clip` from `a` to `b` (its timeline's ms), its id kept; `None`: there's none.
fn part_of(clip: &Clip, a: u64, b: u64) -> Option<Clip> {
    if clip.start_ms >= b || clip.end_ms() <= a {
        return None;
    }
    let mut s = Sequence::new((16, 16), 30);
    let mut t = Track::empty(TrackKind::Video);
    t.clips.push(clip.clone());
    s.tracks = vec![t];
    let mut id = clip.id;
    if clip.start_ms < a {
        id = s.split(id, a)?;
    }
    if s.clip(id)?.end_ms() > b {
        s.split(id, b)?;
    }
    let mut out = s.clip(id)?.clone();
    out.id = clip.id;
    Some(out)
}

/// `clip` at `by` times its speed, its start left where it is.
fn sped(clip: &mut Clip, by: f64) {
    if (by - 1.0).abs() < 1e-6 {
        return;
    }
    let on = |t: &mut u64| *t = (*t as f64 / by).round() as u64;
    clip.speed = (clip.speed as f64 * by) as f32;
    clip.keyframes.iter_mut().for_each(|k| on(&mut k.at_ms));
    clip.volume_keys.iter_mut().for_each(|k| on(&mut k.at_ms));
    clip.anim.values_mut().flatten().for_each(|k| on(&mut k.at_ms));
    on(&mut clip.fade_in_ms);
    on(&mut clip.fade_out_ms);
    if let Some(t) = &mut clip.transition {
        on(&mut t.duration_ms);
    }
}

// ---------------------------------------------------------------- drawn

/// A clip of a scenes track as it's drawn: the clip, and the unfolded sequence's tracks that hold it.
#[derive(Debug, Clone)]
pub(crate) struct Run {
    pub clip: Clip,
    pub tracks: Range<usize>,
}

/// Two of those that meet in a transition: which, and whether their objects are drawn on the canvas
/// (else each scene is put together first, as a picture).
#[derive(Debug, Clone)]
pub(crate) struct Pair {
    pub a: usize,
    pub b: usize,
    pub transition: Transition,
    pub objects: bool,
}

/// How a sequence's scenes were taken apart.
#[derive(Debug, Clone, Default)]
pub(crate) struct Unfolded {
    pub runs: Vec<Run>,
    pub pairs: Vec<Pair>,
}

/// The transitions Live draws object by object.
fn by_objects(t: &Transition) -> bool {
    use TransitionKind as K;
    matches!(
        t.kind,
        K::Crossfade
            | K::DipToBlack
            | K::DipToWhite
            | K::DipToColour
            | K::Slide
            | K::SlideRight
            | K::SlideUp
            | K::SlideDown
            | K::Wipe
            | K::Move
            | K::Stinger
            | K::Scene
            | K::Composition
    )
}

/// `seq` with its scenes' objects on tracks of its own (a later scene's over the one before it), and
/// where each scene went. A sequence without scenes comes back as it is.
pub(crate) fn unfold(seq: Sequence, compounds: &[Canvas]) -> (Sequence, Unfolded) {
    let of = |c: &Clip| c.compound.and_then(|id| compounds.iter().find(|k| k.id == id));
    let plain = |c: &Clip| c.plain_scene() && of(c).is_some_and(|k| k.sequence.size == seq.size);
    let whole = |t: &Track| {
        t.kind == TrackKind::Video
            && !t.hidden
            && t.opacity.is_none_or(|o| o >= 1.0)
            && t.blend.is_normal()
            && t.filter.is_none()
            && t.effects.is_empty()
            && t.clips.iter().any(&plain)
    };
    if !seq.tracks.iter().any(whole) {
        return (seq, Unfolded::default());
    }
    let mut out = Unfolded::default();
    let mut tracks: Vec<Track> = Vec::new();
    for t in &seq.tracks {
        if !whole(t) {
            tracks.push(t.clone());
            continue;
        }
        let meets = |i: usize| -> Option<Transition> {
            let (a, b) = (t.clips.get(i.checked_sub(1)?)?, t.clips.get(i)?);
            b.transition.filter(|_| a.end_ms() == b.start_ms)
        };
        let base = out.runs.len();
        let mut runs = Vec::new();
        // (tracks are listed the top one first: the last scene's come first)
        for (i, c) in t.clips.iter().enumerate().rev() {
            let first = tracks.len();
            let nested = of(c).filter(|_| plain(c));
            let Some(nested) = nested else {
                let mut one = Track { id: Id::new(), clips: Vec::new(), ..t.clone() };
                one.clips.push(Clip { transition: None, ..c.clone() });
                tracks.push(one);
                runs.push(Run { clip: c.clone(), tracks: first..tracks.len() });
                continue;
            };
            let from = meets(i).map_or(c.start_ms, |t| t.window(c.start_ms).0.min(c.start_ms));
            let to = meets(i + 1).map_or(c.end_ms(), |t| t.window(c.end_ms()).1.max(c.end_ms()));
            // the scene's own time at the canvas's `t`
            let speed = c.speed as f64;
            let own = |t: u64| c.in_ms as f64 + (t as f64 - c.start_ms as f64) * speed;
            let (a, b) = (own(from).max(0.0).round() as u64, own(to).max(0.0).round() as u64);
            for n in nested.sequence.tracks.iter().filter(|n| n.kind == TrackKind::Video && !n.hidden) {
                let clips: Vec<Clip> = n
                    .clips
                    .iter()
                    .filter_map(|k| part_of(k, a, b))
                    .map(|mut k| {
                        k.start_ms =
                            ((k.start_ms as f64 - c.in_ms as f64) / speed + c.start_ms as f64).max(0.0).round() as u64;
                        sped(&mut k, speed);
                        k
                    })
                    .collect();
                if !clips.is_empty() {
                    tracks.push(Track { clips, ..n.clone() });
                }
            }
            runs.push(Run { clip: c.clone(), tracks: first..tracks.len() });
        }
        runs.reverse();
        for i in 1..runs.len() {
            if let Some(transition) = meets(i) {
                let objects = by_objects(&transition) && plain(&runs[i - 1].clip) && plain(&runs[i].clip);
                out.pairs.push(Pair { a: base + i - 1, b: base + i, transition, objects });
            }
        }
        out.runs.extend(runs);
    }
    (Sequence { tracks, ..seq }, out)
}

impl Project {
    /// Canvas `id`'s sequence as it's drawn: the objects of its scenes on tracks of its own.
    pub fn unfolded(&self, id: Id) -> Option<Sequence> {
        let c = self.canvases.iter().chain(&self.compounds).find(|c| c.id == id)?;
        Some(unfold(c.sequence.clone(), &self.compounds).0)
    }

    /// The scene clip of canvas `canvas` that clip `inner` is in.
    pub fn scene_of(&self, canvas: Id, inner: Id) -> Option<&Clip> {
        let seq = &self.canvas(canvas)?.sequence;
        let holds = |c: &&Clip| {
            c.is_scene() && c.compound.and_then(|k| self.compound(k)).is_some_and(|k| k.sequence.clip(inner).is_some())
        };
        seq.tracks.iter().flat_map(|t| &t.clips).find(holds)
    }
}

// ---------------------------------------------------------------- a take put on a canvas

/// A switch's transition, as the timeline's own. `source`: the medium or the compound it plays.
fn transition_of(v: &Visit, source: Option<Id>) -> Option<Transition> {
    let (s, ms) = v.switch.as_ref().filter(|(s, ms)| *ms > 0 && s.transition.kind != LiveKind::Cut)?;
    let kind = match (s.transition.kind, s.transition.direction) {
        (LiveKind::Cut, _) => return None,
        (LiveKind::Fade, _) => TransitionKind::Crossfade,
        (LiveKind::Dip, _) => TransitionKind::DipToBlack,
        (LiveKind::Move, _) => TransitionKind::Move,
        (LiveKind::Wipe, _) => TransitionKind::Wipe,
        (LiveKind::Slide, Direction::Left) => TransitionKind::Slide,
        (LiveKind::Slide, Direction::Right) => TransitionKind::SlideRight,
        (LiveKind::Slide, Direction::Up) => TransitionKind::SlideUp,
        (LiveKind::Slide, Direction::Down) => TransitionKind::SlideDown,
        (LiveKind::Stinger, _) => TransitionKind::Stinger,
        (LiveKind::Scene, _) => TransitionKind::Scene,
        (LiveKind::Look(l), _) => l,
    };
    Some(Transition {
        direction: (kind == TransitionKind::Wipe).then_some(s.transition.direction),
        // (the sound ran on through it, whole)
        sound: TransitionSound::none(),
        source,
        cut_ms: s.stinger.as_ref().map_or(0, |p| u64::from(p.cut_ms)),
        ..Transition::new(kind, *ms)
    })
}

impl SeqMut<'_> {
    /// The raw recording in `folder`, just put on the canvas from `start` as clips `placed`, as its
    /// scenes: their objects go into a compound for each time a scene was on air. The clips there are
    /// then; `None` when it has no scenes to tell.
    pub(crate) fn fold_take(&mut self, folder: &Path, start: u64, placed: &[Id]) -> Option<Vec<Id>> {
        let timeline = Timeline::read(folder)?;
        let mut stingers: HashMap<String, Media> = HashMap::new();
        for p in timeline.switches.iter().filter_map(|s| s.stinger.as_ref()) {
            if !stingers.contains_key(&p.file)
                && let Ok(m) = Media::from_file(&folder.join(&p.file))
            {
                stingers.insert(p.file.clone(), m);
            }
        }
        let visits = timeline.visits(|s| Some(stingers.get(&s.stinger.as_ref()?.file)?.duration_ms));
        let object = |c: &Clip| c.object.and_then(|o| timeline.objects.iter().find(|t| t.id == o));
        let over: Vec<Id> = timeline.switches.iter().filter_map(|s| s.over).collect();
        let pictures: Vec<usize> = (0..self.tracks.len())
            .filter(|t| self.tracks[*t].kind == TrackKind::Video)
            .filter(|t| self.tracks[*t].clips.iter().any(|c| placed.contains(&c.id)))
            .collect();
        let take = Id::new();
        let mut scenes: Vec<Clip> = Vec::new();
        let mut last_end = None;
        for (i, v) in visits.iter().enumerate() {
            let brought = v.switch.as_ref().map_or(0, |s| s.1);
            let gone = visits.get(i + 1).and_then(|n| n.switch.as_ref()).map_or(0, |s| s.1);
            let (a, b) = (v.from_ms + start, v.to_ms + start);
            let nested = self.nested(&pictures, placed, (a, b), &|c: &Clip| match object(c) {
                Some(o) => o.scene == v.scene,
                // (a cover, a guest that was no object: whatever was on air)
                None => true,
            });
            let Some(nested) = nested else {
                last_end = None;
                continue;
            };
            // what the switch played over it
            let source = v.switch.as_ref().and_then(|(s, ms)| match (&s.stinger, s.over) {
                (Some(p), _) => stingers.get(&p.file).cloned().map(|m| self.add_media(m)),
                (_, Some(scene)) => {
                    let at = (s.at_ms + start, s.at_ms + ms + start);
                    let theirs = |c: &Clip| object(c).is_some_and(|o| o.scene == scene);
                    let played = self.nested(&pictures, placed, at, &theirs)?;
                    self.push_compound("Transition", played)
                }
                _ => None,
            });
            let name = if v.name.trim().is_empty() { "Scene" } else { v.name.trim() };
            let compound = self.push_compound(name, nested)?;
            // (from the middle of the transition in to the middle of the one out)
            let (s, e) = (a + brought / 2, b - (gone - gone / 2));
            let mut clip = Clip::new(Id::nil(), s, (e - s).max(1));
            (clip.in_ms, clip.out_ms) = (s - a, s - a + clip.out_ms);
            clip.compound = Some(compound);
            clip.scene = Some(Box::new(OfScene { take, scene: Some(v.scene), from_ms: v.from_ms }));
            clip.transition = transition_of(v, source).filter(|_| last_end == Some(s));
            last_end = Some(clip.end_ms());
            scenes.push(clip);
        }
        if scenes.is_empty() {
            return None;
        }
        // off the canvas: what's in the scenes now. An overlay of the show stays, but not under a cut
        let covers: Vec<(u64, u64)> = crate::covers::covers(self);
        let shown: Vec<(Id, u64, u64)> = visits.iter().map(|v| (v.scene, v.from_ms + start, v.to_ms + start)).collect();
        for t in &pictures {
            let clips = std::mem::take(&mut self.tracks[*t].clips);
            for c in clips {
                if !placed.contains(&c.id) {
                    self.tracks[*t].clips.push(c);
                    continue;
                }
                let Some(o) = object(&c).filter(|o| !over.contains(&o.scene)) else { continue };
                let mut left = vec![(c.start_ms, c.end_ms())];
                for (_, a, b) in shown.iter().filter(|s| s.0 == o.scene) {
                    left = left.into_iter().flat_map(|w| crate::covers::without(w, &[(*a, *b)])).collect();
                }
                for w in &covers {
                    left = left.into_iter().flat_map(|l| crate::covers::without(l, &[*w])).collect();
                }
                // (moments left over at a switch aren't an overlay's)
                for (a, b) in left.into_iter().filter(|(a, b)| b - a >= 500) {
                    let scene = Some(Box::new(OfScene { take, scene: None, from_ms: 0 }));
                    let part = part_of(&c, a, b).map(|p| Clip { id: Id::new(), link: None, scene, ..p });
                    self.tracks[*t].clips.extend(part);
                }
            }
        }
        let theirs: Vec<Id> = pictures.iter().map(|t| self.tracks[*t].id).collect();
        // (under the overlays that stay)
        let under = pictures.iter().copied().filter(|t| !self.tracks[*t].clips.is_empty()).max();
        let mut track = Track::empty(TrackKind::Video);
        track.name = Some("Scenes".into());
        let mut out: Vec<Id> = scenes.iter().map(|c| c.id).collect();
        track.clips = scenes;
        track.sort();
        self.tracks.insert(under.map_or(pictures.first().copied().unwrap_or(0), |t| t + 1), track);
        self.tracks.retain(|t| !t.clips.is_empty() || !theirs.contains(&t.id));
        // the sound under them: one thing, whole, each track with its strip's name
        let link = Id::new();
        for t in 0..self.tracks.len() {
            let first = self.tracks[t].clips.iter().find(|c| placed.contains(&c.id)).map(|c| c.media);
            let audio = self.tracks[t].kind == TrackKind::Audio && self.tracks[t].name.is_none();
            if let Some(m) = first.filter(|_| audio).and_then(|m| self.media(m)) {
                self.tracks[t].name = Some(own_name(m).to_string());
            }
        }
        for c in self.tracks.iter_mut().filter(|t| t.kind == TrackKind::Audio).flat_map(|t| &mut t.clips) {
            if placed.contains(&c.id) {
                c.scene = Some(Box::new(OfScene { take, scene: None, from_ms: 0 }));
                c.link = Some(link);
                out.push(c.id);
            }
        }
        Some(out)
    }

    /// The clips `placed` on `tracks` that `ours` takes, from `a` to `b`, as a sequence of their own
    /// that begins at `a`; `None`: there are none.
    fn nested(
        &self,
        tracks: &[usize],
        placed: &[Id],
        (a, b): (u64, u64),
        ours: &dyn Fn(&Clip) -> bool,
    ) -> Option<Sequence> {
        let mut s = Sequence::new(self.size, 30);
        (s.fps, s.non_drop, s.version) = (self.fps, self.non_drop, self.version);
        s.background = self.background.clone();
        let link = Id::new();
        s.tracks = tracks
            .iter()
            .map(|t| &self.tracks[*t])
            .filter_map(|from| {
                let clips = from.clips.iter().filter(|c| placed.contains(&c.id) && ours(c));
                let clips: Vec<Clip> = clips
                    .filter_map(|c| part_of(c, a, b))
                    .map(|c| Clip { id: Id::new(), start_ms: c.start_ms - a, link: Some(link), ..c })
                    .collect();
                (!clips.is_empty()).then(|| Track { id: Id::new(), clips, ..from.clone() })
            })
            .collect();
        (s.tracks.iter().any(|t| !t.clips.is_empty())).then(|| {
            // (an audio track, as every sequence has)
            s.tracks.push(Track::empty(TrackKind::Audio));
            s
        })
    }

    fn push_compound(&mut self, name: &str, sequence: Sequence) -> Option<Id> {
        let c = Canvas { id: Id::new(), name: name.into(), sequence, extra: Default::default() };
        let id = c.id;
        self.compounds.push(c).then_some(id)
    }
}

/// The recording's sound under scene clip `scene` of `seq`, on the scene's own time: tracks to hear it by
/// where the scene is open on its own (their ids `seq`'s).
pub fn sound_under(seq: &Sequence, scene: &Clip, length_ms: u64) -> Vec<Track> {
    let speed = scene.speed.max(0.05) as f64;
    // the scene's own time `0..length` on the canvas
    let from = scene.start_ms as f64 - scene.in_ms as f64 / speed;
    let (a, b) = (from.max(0.0).round() as u64, (from + length_ms as f64 / speed).max(0.0).round() as u64);
    let audio = seq.tracks.iter().filter(|t| t.kind == TrackKind::Audio);
    audio
        .map(|t| {
            let own = |mut c: Clip| {
                c.start_ms = ((c.start_ms as f64 - from) * speed).max(0.0).round() as u64;
                sped(&mut c, 1.0 / speed);
                c
            };
            Track { clips: t.clips.iter().filter_map(|c| part_of(c, a, b)).map(own).collect(), ..t.clone() }
        })
        .collect()
}

// ---------------------------------------------------------------- after an edit

/// A scene clip as an edit found or left it.
#[derive(Debug, Clone, PartialEq)]
struct Laid {
    id: Id,
    start: u64,
    end: u64,
    /// The stretch of the recording it shows.
    from: u64,
    to: u64,
    speed: f64,
}

impl Laid {
    /// Where the recording's `at` is on the timeline, by this clip.
    fn at(&self, at: u64) -> i64 {
        self.start as i64 + ((at as f64 - self.from as f64) / self.speed).round() as i64
    }
}

fn laid(seq: &Sequence, take: Id) -> Vec<Laid> {
    let clips = seq.tracks.iter().filter(|t| t.kind == TrackKind::Video).flat_map(|t| &t.clips);
    let mut out: Vec<Laid> = clips
        .filter(|c| c.is_scene() && c.take() == Some(take))
        .map(|c| {
            let from = c.scene.as_ref().map_or(0, |s| s.from_ms);
            let len = (c.end_ms() - c.start_ms).max(1);
            Laid {
                id: c.id,
                start: c.start_ms,
                end: c.end_ms(),
                from: from + c.in_ms,
                to: from + c.out_ms,
                speed: (c.out_ms.saturating_sub(c.in_ms)).max(1) as f64 / len as f64,
            }
        })
        .collect();
    out.sort_by_key(|l| l.start);
    out
}

/// A stretch of the timeline an edit moved: from `was` to `now` on, `rate` times as fast; how much
/// longer than it was at either end (the recording's ms).
#[derive(Debug, Clone, Copy, PartialEq)]
struct Moved {
    was: (u64, u64),
    now: u64,
    rate: f64,
    more: (u64, u64),
}

/// How the scenes went from `was` to `now`.
fn moves(was: &[Laid], now: &[Laid]) -> Vec<Moved> {
    let mut out: Vec<Moved> = Vec::new();
    for n in now {
        // (the right half of a split is new: it's where that part of the recording was)
        let from = was.iter().find(|w| w.id == n.id && w.from < n.to && n.from < w.to);
        let Some(w) = from.or_else(|| was.iter().find(|w| w.from < n.to && n.from < w.to)) else { continue };
        let (a, b) = (w.at(n.from.max(w.from)).max(0) as u64, w.at(n.to.min(w.to)).max(0) as u64);
        if b <= a {
            continue;
        }
        let m = Moved {
            was: (a, b),
            now: n.start,
            rate: n.speed / w.speed,
            more: (w.from.saturating_sub(n.from), n.to.saturating_sub(w.to)),
        };
        // (what ran on still does: one piece)
        if let Some(l) = out.last_mut()
            && l.was.1 == m.was.0
            && l.now + (l.was.1 - l.was.0) == m.now
            && (l.rate - 1.0).abs() < 1e-6
            && (m.rate - 1.0).abs() < 1e-6
            && (l.more.1, m.more.0) == (0, 0)
        {
            l.was.1 = m.was.1;
            l.more.1 = m.more.1;
            continue;
        }
        out.push(m);
    }
    out
}

/// The clips `had` (a sound track's) as the scenes over them went: cut, moved and sped up with them.
fn follow(had: &[Clip], moves: &[Moved], media: &[Media]) -> Vec<Clip> {
    let mut out: Vec<Clip> = Vec::new();
    for m in moves {
        for c in had {
            let Some(mut p) = part_of(c, m.was.0, m.was.1) else { continue };
            // (longer than it was: what the file has there, where nothing else begins)
            let ends = had.iter().map(|h| h.end_ms()).max() == Some(c.end_ms()) && m.was.1 >= c.end_ms();
            if p.start_ms == m.was.0 && m.more.0 > 0 {
                let by = m.more.0.min(p.in_ms);
                p.in_ms -= by;
                p.start_ms = p.start_ms.saturating_sub((by as f64 / p.speed as f64) as u64);
            }
            if (p.end_ms() == m.was.1 || ends) && m.more.1 > 0 {
                let last = media.iter().find(|x| x.id == p.media).map_or(u64::MAX, |x| x.duration_ms);
                p.out_ms = (p.out_ms + m.more.1).min(last.max(p.out_ms));
            }
            let begins = m.was.0 as i64 - m.more.0 as i64;
            p.start_ms = m.now + ((p.start_ms as i64 - begins).max(0) as f64 / m.rate).round() as u64;
            sped(&mut p, m.rate);
            if out.iter().any(|o| o.id == p.id) {
                p.id = Id::new();
            }
            out.push(p);
        }
    }
    out.sort_by_key(|c| c.start_ms);
    // (a moment's overlap from the rounding of times)
    for i in 1..out.len() {
        let end = out[i - 1].end_ms();
        if out[i].start_ms < end && end - out[i].start_ms <= 2 {
            let by = end - out[i].start_ms;
            out[i].start_ms = end;
            out[i].in_ms += by;
        }
    }
    out.retain(|c| c.out_ms > c.in_ms);
    out
}

/// `seq` with ids of its own for its tracks, clips and links.
pub(crate) fn with_new_ids(mut seq: Sequence) -> Sequence {
    let mut links: HashMap<Id, Id> = HashMap::new();
    for t in &mut seq.tracks {
        t.id = Id::new();
        for c in &mut t.clips {
            c.id = Id::new();
            c.link = c.link.map(|l| *links.entry(l).or_default());
        }
    }
    seq
}

impl Project {
    /// After an edit (`before`: the project then), everything that goes with the scenes and the cuts of
    /// raw recordings: a scene split or copied gets a compound of its own, the sound and the zooms
    /// follow the scenes, and what viewers didn't see stays covered ([`Project::keep_covered`]). Whether
    /// anything was done.
    pub fn settle(&mut self, before: &Before) -> bool {
        let apart = self.scenes_apart();
        let followed = self.follow_scenes(before);
        let behind = self.one_background(before);
        self.keep_covered(before) | apart | followed | behind
    }

    /// What's behind a canvas's pictures is behind its scenes' too, wherever it was changed.
    fn one_background(&mut self, before: &Before) -> bool {
        let mut did = false;
        for i in 0..self.canvases.len() {
            let clips = self.canvases[i].sequence.tracks.iter().flat_map(|t| &t.clips);
            let scenes: Vec<Id> = clips.filter(|c| c.is_scene()).filter_map(|c| c.compound).collect();
            let was = |id: Id| {
                before.compounds.iter().chain(before.canvases).find(|c| c.id == id).map(|c| &c.sequence.background)
            };
            let changed = scenes.iter().find_map(|id| {
                let now = &self.compound(*id)?.sequence.background;
                was(*id).is_some_and(|w| w != now).then(|| now.clone())
            });
            if let Some(b) = changed {
                self.canvases[i].sequence.background = b;
            }
            let own = self.canvases[i].sequence.background.clone();
            for c in self.compounds.iter_mut().filter(|c| scenes.contains(&c.id)) {
                if c.sequence.background != own {
                    c.sequence.background = own.clone();
                    did = true;
                }
            }
        }
        did
    }

    /// Every scene clip with a compound of its own: a split's right half, a copy.
    fn scenes_apart(&mut self) -> bool {
        let mut seen: Vec<Id> = Vec::new();
        let mut again: Vec<(Id, Id)> = Vec::new();
        for c in self.canvases.iter().flat_map(|c| &c.sequence.tracks).flat_map(|t| &t.clips).filter(|c| c.is_scene()) {
            let Some(id) = c.compound else { continue };
            if seen.contains(&id) { again.push((c.id, id)) } else { seen.push(id) }
        }
        for (clip, of) in &again {
            let Some(k) = self.compound(*of).cloned() else { continue };
            let own = Canvas { id: Id::new(), sequence: with_new_ids(k.sequence), ..k };
            let id = own.id;
            self.compounds.push(own);
            for c in self.canvases.iter_mut() {
                if let Some(c) = c.sequence.clip_mut(*clip) {
                    c.compound = Some(id);
                }
            }
        }
        !again.is_empty()
    }

    /// The sound of raw recordings, and the canvas's zooms, where the edit put the scenes they go with.
    fn follow_scenes(&mut self, before: &Before) -> bool {
        let mut did = false;
        for canvas in &mut self.canvases {
            let Some(was) = before.canvases.iter().find(|c| c.id == canvas.id).map(|c| &c.sequence) else { continue };
            let seq = &mut canvas.sequence;
            let mut takes: Vec<Id> = Vec::new();
            for c in was.tracks.iter().flat_map(|t| &t.clips).filter(|c| c.is_scene()) {
                takes.extend(c.take().filter(|t| !takes.contains(t)));
            }
            for take in takes {
                let (then, now) = (laid(was, take), laid(seq, take));
                if then == now {
                    continue;
                }
                let moves = moves(&then, &now);
                let theirs = |c: &Clip| c.take() == Some(take) && !c.is_scene();
                // (its sound, and an overlay of the show over its scenes)
                for t in was.tracks.iter().filter(|t| !t.locked) {
                    let had: Vec<Clip> = t.clips.iter().filter(|c| theirs(c)).cloned().collect();
                    let Some(to) = seq.tracks.iter_mut().find(|n| n.id == t.id).filter(|_| !had.is_empty()) else {
                        continue;
                    };
                    let new = follow(&had, &moves, &self.media);
                    // (what else is on the track stays; nothing of theirs is put over it)
                    to.clips.retain(|c| !theirs(c));
                    let free: Vec<Clip> = new.into_iter().filter(|c| to.free(c.start_ms, c.end_ms(), None)).collect();
                    to.clips.extend(free);
                    to.sort();
                    did = true;
                }
                // the canvas's zooms, unless the edit changed those itself
                if seq.zooms == was.zooms && !was.zooms.is_empty() {
                    let mut zooms = Vec::new();
                    for z in &was.zooms {
                        let mid = z.start_ms.midpoint(z.end_ms);
                        let Some(m) = moves.iter().find(|m| m.was.0 <= mid && mid < m.was.1) else { continue };
                        let on =
                            |t: u64| m.now + ((t.clamp(m.was.0, m.was.1) - m.was.0) as f64 / m.rate).round() as u64;
                        let (a, b) = (on(z.start_ms), on(z.end_ms));
                        if b > a + 100 {
                            zooms.push(crate::edit::Zoom { start_ms: a, end_ms: b, ..z.clone() });
                        }
                    }
                    zooms.sort_by_key(|z| z.start_ms);
                    did |= zooms != seq.zooms;
                    seq.zooms = zooms;
                }
            }
        }
        did
    }
}

impl Sequence {
    /// Takes `ranges` of the timeline out of the scenes of the recording `clip` (its sound) is of, what's
    /// after closing up: its words cut out. The sound follows ([`Project::settle`]). `None`: it isn't
    /// under any scenes.
    pub fn cut_scenes(&mut self, clip: Id, ranges: &[(u64, u64)]) -> Option<u64> {
        let take = self.clip(clip)?.take()?;
        let on = |t: &Track| t.clips.iter().any(|c| c.is_scene() && c.take() == Some(take));
        let track = self.tracks.iter().position(on)?;
        let mut ranges = ranges.to_vec();
        ranges.sort_unstable();
        let mut gone = 0;
        for (a, b) in ranges.into_iter().rev().filter(|(a, b)| b > a) {
            if self.extract(a, b, &[track]) {
                gone += b - a;
            }
        }
        Some(gone)
    }
}
