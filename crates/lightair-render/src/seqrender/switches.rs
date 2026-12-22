//! A switch between two of a raw recording's scenes, drawn as Live's compositor drew it
//! ([`crate::scene_clips`]): object by object, a fade's coming ones each fading in, a Move's going from
//! where the scene before had them, a stinger over both.

use std::collections::HashMap;

use lightair_model::{Direction, Id};

use super::{Pic, SequenceRenderer, Shift, derived_id};
use crate::sequence::{Clip, Content, Transform, Transition, TransitionKind, media_of};

/// A switch under way.
pub(super) struct Switch {
    /// The scenes it's between (which of the renderer's), and the topmost of their tracks.
    pub a: usize,
    pub b: usize,
    pub top: usize,
    /// Their objects are drawn on the canvas, moved as below; else each scene is a picture.
    pub objects: bool,
    /// How each scene's objects are drawn, and those that go their own way (a Move's), by clip.
    sides: (Shift, Shift),
    own: HashMap<Id, Shift>,
    over: Vec<crate::transitions::Over>,
    /// How far through, and what it is.
    k: f32,
    transition: Transition,
    clips: (Clip, Clip),
    /// What's over it was drawn.
    done: bool,
}

impl Switch {
    /// How `clip`, an object of scene `run`, is drawn.
    pub fn side(&self, clip: &Clip, run: usize) -> Shift {
        // (what covers a privacy cut never fades, moves or gives way)
        if clip.cover.is_some() {
            return Shift::default();
        }
        let side = if run == self.a { &self.sides.0 } else { &self.sides.1 };
        self.own.get(&clip.id).unwrap_or(side).clone()
    }
}

/// Live's easing of what moves (cubic in and out).
pub(super) fn eased(k: f32) -> f32 {
    if k < 0.5 { 4.0 * k * k * k } else { 1.0 - (-2.0 * k + 2.0).powi(3) / 2.0 }
}

/// An object as it's drawn at a moment: its middle, its box, its turn, its opacity, and how much a zoom
/// shrinks it.
struct Rest {
    clip: Clip,
    center: (f32, f32),
    size: (f32, f32),
    rotation: f32,
    tilt: (f32, f32),
    opacity: f32,
    shrunk: Option<crate::shrink::Shrunk>,
}

impl SequenceRenderer {
    /// The switch between two scenes under way at `t`.
    pub(super) fn switch_at(&mut self, t: u64) -> Option<Switch> {
        let on = |p: &&crate::scene_clips::Pair| {
            let (s, e) = p.transition.window(self.scenes.runs[p.b].clip.start_ms);
            s <= t && t < e
        };
        let p = self.scenes.pairs.iter().rev().find(on)?.clone();
        let (a, b) = (self.scenes.runs[p.a].clone(), self.scenes.runs[p.b].clone());
        let (s, e) = p.transition.window(b.clip.start_ms);
        let k = ((t - s) as f32 / (e - s).max(1) as f32).clamp(0.0, 1.0);
        let (raw, through) = (k, p.transition.ease.apply(k));
        let (k, e) = (through.unwrap_or(k), through.unwrap_or_else(|| eased(k)));
        let mut out = Switch {
            a: p.a,
            b: p.b,
            top: a.tracks.start.min(b.tracks.start),
            objects: p.objects,
            sides: Default::default(),
            own: HashMap::new(),
            over: Vec::new(),
            k: raw,
            transition: p.transition,
            clips: (a.clip, b.clip),
            done: false,
        };
        if !p.objects {
            return Some(out);
        }
        let (w, h) = (self.seq.size.0.max(1) as f32, self.seq.size.1.max(1) as f32);
        match p.transition.kind {
            TransitionKind::Move => {
                let (from, to) = (self.objects_of(&a.tracks, t), self.objects_of(&b.tracks, t));
                out.sides = (Shift { opacity: 1.0 - e, ..Shift::default() }, Shift { opacity: e, ..Shift::default() });
                out.own = moved(&from, &to, e, (w, h));
            }
            TransitionKind::Wipe => {
                // (Live's edge goes at an even pace)
                let keep = match p.transition.direction.unwrap_or(Direction::Right) {
                    Direction::Left => (1.0, 0.0, w * (1.0 - k)),
                    Direction::Right => (-1.0, 0.0, -w * k),
                    Direction::Up => (0.0, 1.0, h * (1.0 - k)),
                    Direction::Down => (0.0, -1.0, -h * k),
                };
                out.sides.1.keep = Some(keep);
            }
            TransitionKind::Stinger | TransitionKind::Scene | TransitionKind::Composition => {
                let cut = match (p.transition.source, p.transition.cut_ms) {
                    (Some(_), c) if c > 0 => c,
                    _ => out.transition.duration_ms / 2,
                };
                let hidden = Shift { opacity: 0.0, ..Shift::default() };
                if t >= s + cut { out.sides.0 = hidden } else { out.sides.1 = hidden }
            }
            kind => {
                let look = crate::transitions::look(kind, k, e, w / h, p.transition.colour);
                (out.sides, out.over) = ((look.a, look.b), look.over);
            }
        }
        Some(out)
    }

    /// What `s` has over the scenes' objects, once: a dip's colour, a stinger; or, for a transition that
    /// needs whole pictures, the two scenes themselves.
    pub(super) fn switch_over(&mut self, s: &mut Switch, t: u64, pics: &mut Vec<Pic>) {
        if std::mem::replace(&mut s.done, true) {
            return;
        }
        if !s.objects {
            let (a, b) = s.clips.clone();
            let from = pics.len();
            self.across(&a, &b, (s.k, true), &s.transition, t, pics);
            // (mixed as light, as on air)
            pics[from..].iter_mut().filter(|p| p.blend.is_normal()).for_each(|p| p.linear = true);
            return;
        }
        for o in &s.over {
            let mut colour = self.colour_over(o);
            colour.linear = colour.blend.is_normal();
            pics.push(colour);
        }
        let Some(source) = s.transition.source else { return };
        let covered = |r: usize, me: &Self| {
            let tracks = &me.seq.tracks[me.scenes.runs[r].tracks.clone()];
            tracks.iter().flat_map(|x| &x.clips).any(|c| c.cover.is_some() && c.start_ms <= t && t < c.end_ms())
        };
        // (viewers saw a privacy cut's slate, whatever switched under it)
        if covered(s.a, self) || covered(s.b, self) {
            return;
        }
        let from = s.transition.window(s.clips.1.start_ms).0;
        let mut over = match media_of(&self.media, source).cloned() {
            Some(m) => {
                let mut c = Clip::new(m.id, from, self.over_length(&s.transition, Some(&m)).max(1));
                // (across the whole canvas, cut to it, as a stinger is)
                let shape = (m.width.max(1) as f32 / m.height.max(1) as f32, self.seq.size);
                c.transform.scale = crate::reframe::cover(shape.0, (shape.1.0 as f32, shape.1.1 as f32));
                c
            }
            None => {
                let mut c = Clip::new(Id::nil(), from, s.transition.duration_ms.max(1));
                c.compound = Some(source);
                c
            }
        };
        over.id = derived_id(s.clips.1.id, 1);
        if t < over.end_ms() {
            self.layer_of(&over, t, &Shift::default(), pics);
        }
    }

    /// The objects on `tracks` at `t` as they're drawn, bottom first.
    fn objects_of(&mut self, tracks: &std::ops::Range<usize>, t: u64) -> Vec<Rest> {
        let clips: Vec<Clip> = self.seq.tracks[tracks.clone()]
            .iter()
            .rev()
            .filter_map(|tr| tr.clips.iter().find(|c| c.start_ms <= t && t < c.end_ms()))
            .filter(|c| c.cover.is_none())
            .cloned()
            .collect();
        let mut out = Vec::new();
        for clip in clips {
            let media = media_of(&self.media, clip.media).cloned();
            let made = clip.content.as_ref().map(|c| match c {
                Content::Text(_) => self.made.get(c).size,
                Content::Shape(s) => (s.width.round() as u32, s.height.round() as u32),
            });
            let (c, d) = self.placement(&clip, media.as_ref(), made, t);
            let (l, top, r, b) = clip.crop_at(t);
            let center = (c.0 + (l - r) / 2.0 * d.0, c.1 + (top - b) / 2.0 * d.1);
            let drawn = (d.0 * (1.0 - l - r), d.1 * (1.0 - top - b));
            let tr: Transform = clip.transform_at(t);
            let (w, h) = (self.seq.size.0 as f32, self.seq.size.1 as f32);
            // (its box on air, as large as the person made it since)
            let size = clip.was.as_ref().map_or(drawn, |o| {
                let by = if o.scale > 0.0 { tr.scale / o.scale } else { 1.0 };
                (o.size.0 * w * by, o.size.1 * h * by)
            });
            let shrunk = self.shrunk(&clip, center, t);
            let center = shrunk.map_or(center, |s| s.point(center));
            let opacity = tr.opacity;
            out.push(Rest { center, size, rotation: tr.rotation, tilt: clip.tilt_at(t), opacity, shrunk, clip });
        }
        out
    }
}

/// How a Move at `e` (eased) draws the objects of the scenes it's between: those in both (by link, then
/// source, then name) from where the scene before had them, as the coming scene's; those not here fade
/// with their scene.
fn moved(from: &[Rest], to: &[Rest], e: f32, (w, h): (f32, f32)) -> HashMap<Id, Shift> {
    type Same = dyn Fn(&crate::scene_clips::WasObject, &crate::scene_clips::WasObject) -> bool;
    let rules: [&Same; 3] = [&|a, b| a.link.is_some() && a.link == b.link, &|a, b| a.source == b.source, &|a, b| {
        !a.name.is_empty() && a.name == b.name
    }];
    let mut taken = vec![false; from.len()];
    let mut partner: Vec<Option<usize>> = vec![None; to.len()];
    for rule in rules {
        for (j, b) in to.iter().enumerate().filter(|(j, _)| partner.get(*j) == Some(&None)).collect::<Vec<_>>() {
            let same = |a: &Rest| a.clip.was.as_deref().zip(b.clip.was.as_deref()).is_some_and(|(a, b)| rule(a, b));
            if let Some(i) = (0..from.len()).find(|i| !taken[*i] && same(&from[*i])) {
                taken[i] = true;
                partner[j] = Some(i);
            }
        }
    }
    let lerp = |x: f32, y: f32| x + (y - x) * e;
    let mut out = HashMap::new();
    for (b, p) in to.iter().zip(&partner) {
        let Some(a) = p.map(|i| &from[i]) else { continue };
        // (the coming scene's picture goes in its place)
        out.insert(a.clip.id, Shift { opacity: 0.0, ..Shift::default() });
        let by = |r: &Rest| r.shrunk.map_or(1.0, |s| s.by).max(1e-3);
        let small = lerp(by(a), by(b)) / by(b);
        let at = (lerp(a.center.0, b.center.0), lerp(a.center.1, b.center.1));
        // (it's shrunk after it's put there)
        let back = |p: (f32, f32)| match &b.shrunk {
            Some(s) => (s.about.0 + (p.0 - s.about.0) / s.by.max(1e-3), s.about.1 + (p.1 - s.about.1) / s.by.max(1e-3)),
            None => p,
        };
        let (at, own) = (back(at), back(b.center));
        out.insert(
            b.clip.id,
            Shift {
                dx: (at.0 - own.0) / w,
                dy: (at.1 - own.1) / h,
                stretch: (
                    lerp(a.size.0, b.size.0) / b.size.0.max(1e-3) * small,
                    lerp(a.size.1, b.size.1) / b.size.1.max(1e-3) * small,
                ),
                spin: lerp(a.rotation, b.rotation) - b.rotation,
                tilt: (lerp(a.tilt.0, b.tilt.0) - b.tilt.0, lerp(a.tilt.1, b.tilt.1) - b.tilt.1),
                opacity: lerp(a.opacity, b.opacity) / b.opacity.max(1e-3),
                ..Shift::default()
            },
        );
    }
    out
}
