//! A scene as a source inside another scene (OBS's nested scenes): a source of kind
//! [`KIND`] with the shown scene's id in `scene`. The object showing it is a box in the outer
//! scene; the inner scene's picture fills that box, as the canvas fills the screen.
//!
//! Nothing in the renderer knows about it: [`Workspace::expand_nested`] turns the workspace into
//! one where every such object is replaced by the inner scene's objects, moved and scaled into
//! the box, and the compositor and the host read that. A scene never shows itself, nor one that
//! shows it ([`Workspace::can_nest`]); a cycle that gets in anyway (an edited file) is cut where
//! it closes, and nesting stops four levels down.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::Value;
use uuid::Uuid;

use crate::hierarchy::Frame;
use crate::model::{Id, Layout, Object, Scene, Source, Workspace};

/// The kind of a source that shows a scene (OBS's id for it too).
pub const KIND: &str = "scene";

/// The most levels of scenes inside scenes drawn.
const DEEPEST: usize = 4;

/// The scene a source shows, if it's a scene source.
pub fn scene_of(source: &Source) -> Option<Id> {
    if source.kind != KIND {
        return None;
    }
    source.settings["scene"].as_str().and_then(|s| s.parse::<Uuid>().ok()).map(Id)
}

/// The settings of a source that shows `scene`.
pub fn settings(scene: Id) -> Value {
    serde_json::json!({ "scene": scene.0.to_string() })
}

impl Workspace {
    fn nested_in(&self, scene: &Scene) -> Vec<Id> {
        scene
            .objects
            .iter()
            .filter_map(|o| o.source.and_then(|s| self.sources.get(&s)).and_then(|s| scene_of(s)))
            .collect()
    }

    /// Whether `outer` shows `inner`, directly or through scenes it shows.
    pub fn shows_scene(&self, outer: Id, inner: Id) -> bool {
        let mut seen = vec![outer];
        let mut todo = vec![outer];
        while let Some(s) = todo.pop() {
            let Some(scene) = self.scene(s) else { continue };
            for n in self.nested_in(scene) {
                if n == inner {
                    return true;
                }
                if !seen.contains(&n) {
                    seen.push(n);
                    todo.push(n);
                }
            }
        }
        false
    }

    /// The sources `scene` puts on screen, for tally (TSL, the multiview's borders, phone
    /// cameras' lights): every source shown on any canvas, through groups and the scenes it
    /// shows (their scene sources too), hidden ones left out. One answer, so every tally agrees.
    pub fn tally(&self, scene: Id) -> Vec<Id> {
        let mut out = vec![];
        let mut seen = vec![];
        let mut todo = vec![(scene, 0)];
        while let Some((s, depth)) = todo.pop() {
            if seen.contains(&s) {
                continue;
            }
            seen.push(s);
            let Some(scene) = self.scene(s) else { continue };
            for o in scene.flatten().objects {
                let Some(source) = o.source else { continue };
                if !o.layouts.values().any(|l| l.visible) {
                    continue;
                }
                if !out.contains(&source) {
                    out.push(source);
                }
                if depth < DEEPEST
                    && let Some(inner) = self.sources.get(&source).and_then(|s| scene_of(s))
                {
                    todo.push((inner, depth + 1));
                }
            }
        }
        out
    }

    /// Whether `outer` may show `inner` without a cycle.
    pub fn can_nest(&self, outer: Id, inner: Id) -> bool {
        outer != inner && self.scene(inner).is_some() && !self.shows_scene(inner, outer)
    }

    /// This workspace with every scene source replaced by what it shows (see the module's
    /// notes); `None` when no scene shows another.
    pub fn expand_nested(&self) -> Option<Workspace> {
        let has = |s: &Scene| {
            s.objects
                .iter()
                .any(|o| o.source.is_some_and(|i| self.sources.get(&i).is_some_and(|s| scene_of(s).is_some())))
        };
        if !self.scenes.iter().any(|s| has(s)) {
            return None;
        }
        let mut out = self.clone();
        for scene in out.scenes.iter_mut() {
            if has(scene) {
                let id = scene.id;
                let mut flat = self.expanded(scene, &mut vec![id]);
                let s = Arc::make_mut(scene);
                std::mem::swap(&mut s.objects, &mut flat);
            }
        }
        Some(out)
    }

    /// `scene`'s pictures with its scene sources replaced; `stack` is the scenes being drawn.
    fn expanded(&self, scene: &Scene, stack: &mut Vec<Id>) -> Vec<Object> {
        let mut out = Vec::new();
        for o in scene.flatten().objects {
            let inner = o.source.and_then(|i| self.sources.get(&i)).and_then(|s| scene_of(s));
            let Some(inner) = inner else {
                out.push(o);
                continue;
            };
            let Some(target) = self.scene(inner) else { continue };
            if stack.contains(&inner) || stack.len() > DEEPEST {
                continue;
            }
            stack.push(inner);
            let children = self.expanded(target, stack);
            stack.pop();
            for child in children {
                let mut c = child;
                c.id = id_in(&o, c.id);
                c.screen = c.screen.map(|s| s.renamed(|id| Some(id_in(&o, id))));
                c.name = format!("{} › {}", o.name, c.name);
                c.locked = true;
                c.layouts.retain(|canvas, l| {
                    let (Some(outer), Some(size)) = (o.layouts.get(canvas), self.canvas(*canvas)) else { return false };
                    let mut world = in_box(outer, (size.width as f32, size.height as f32), l);
                    world.visible = l.visible && outer.visible;
                    world.opacity = l.opacity * outer.opacity;
                    *l = world;
                    true
                });
                out.push(c);
            }
        }
        out
    }

    /// Where the pictures [`Workspace::expand_nested`] brings into `scene` come from, in `canvas`,
    /// by the ids they have there.
    pub fn nested_homes(&self, scene: Id, canvas: Id) -> BTreeMap<Id, Home> {
        match (self.scene(scene), self.canvas(canvas)) {
            (Some(s), Some(c)) => self.homes(s, canvas, (c.width as f32, c.height as f32), &mut vec![scene]),
            _ => BTreeMap::new(),
        }
    }

    fn homes(&self, scene: &Scene, canvas: Id, size: (f32, f32), stack: &mut Vec<Id>) -> BTreeMap<Id, Home> {
        let mut out = BTreeMap::new();
        for o in scene.flatten().objects {
            let inner = o.source.and_then(|i| self.sources.get(&i)).and_then(|s| scene_of(s));
            let (Some(inner), Some(outer)) = (inner, o.layouts.get(&canvas)) else { continue };
            let Some(target) = self.scene(inner) else { continue };
            if stack.contains(&inner) || stack.len() > DEEPEST {
                continue;
            }
            let whole = in_box(outer, size, &Layout::boxed(0.0, 0.0, size.0, size.1));
            for c in &target.objects {
                let under = target
                    .subtree(c.id)
                    .map_or(vec![], |r| target.objects[r].iter().map(|x| id_in(&o, x.id)).collect());
                out.insert(id_in(&o, c.id), Home { scene: whole, under });
            }
            stack.push(inner);
            for (id, home) in self.homes(target, canvas, size, stack) {
                let under = home.under.into_iter().map(|x| id_in(&o, x)).collect();
                out.insert(id_in(&o, id), Home { scene: in_box(outer, size, &home.scene), under });
            }
            stack.pop();
        }
        out
    }
}

/// Where a picture from a scene inside another comes from ([`Workspace::nested_homes`]).
#[derive(Debug, Clone, PartialEq)]
pub struct Home {
    /// Its own scene's whole picture, where it sits in the canvas.
    pub scene: Layout,
    /// It and the objects under it there, by the ids they have here.
    pub under: Vec<Id>,
}

/// The id a picture `inner` of the scene `shown` shows has where it's shown: always the same one.
fn id_in(shown: &Object, inner: Id) -> Id {
    Id(Uuid::from_u128(shown.id.0.as_u128() ^ inner.0.as_u128().rotate_left(17)))
}

/// `l`, in a scene as big as the canvas (`size`), where it sits with that scene shown in `outer`.
fn in_box(outer: &Layout, (cw, ch): (f32, f32), l: &Layout) -> Layout {
    let frame = Frame {
        cx: outer.x + outer.width / 2.0,
        cy: outer.y + outer.height / 2.0,
        rotation: outer.rotation,
        sx: outer.scale_x * outer.width / cw.max(1.0),
        sy: outer.scale_y * outer.height / ch.max(1.0),
    };
    Layout { x: l.x - cw / 2.0, y: l.y - ch / 2.0, ..*l }.to_world(&frame)
}
