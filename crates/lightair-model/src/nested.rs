//! A scene as a source inside another scene (OBS's nested scenes): a source of kind
//! [`KIND`] with the shown scene's id in `scene`. The object showing it is a box in the outer
//! scene; the inner scene's picture fills that box, as the canvas fills the screen.
//!
//! Nothing in the renderer knows about it: [`Workspace::expand_nested`] turns the workspace into
//! one where every such object is replaced by the inner scene's objects, moved and scaled into
//! the box, and the compositor and the host read that. A scene never shows itself, nor one that
//! shows it ([`Workspace::can_nest`]); a cycle that gets in anyway (an edited file) is cut where
//! it closes, and nesting stops four levels down.

use std::sync::Arc;

use serde_json::Value;
use uuid::Uuid;

use crate::hierarchy::Frame;
use crate::model::{Id, Object, Scene, Source, Workspace};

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
                c.id = Id(Uuid::from_u128(o.id.0.as_u128() ^ c.id.0.as_u128().rotate_left(17)));
                c.name = format!("{} › {}", o.name, c.name);
                c.locked = true;
                c.layouts.retain(|canvas, l| {
                    let (Some(outer), Some(size)) = (o.layouts.get(canvas), self.canvas(*canvas)) else { return false };
                    let (cw, ch) = (size.width as f32, size.height as f32);
                    let frame = Frame {
                        cx: outer.x + outer.width / 2.0,
                        cy: outer.y + outer.height / 2.0,
                        rotation: outer.rotation,
                        sx: outer.scale_x * outer.width / cw.max(1.0),
                        sy: outer.scale_y * outer.height / ch.max(1.0),
                    };
                    let mut local = *l;
                    local.x -= cw / 2.0;
                    local.y -= ch / 2.0;
                    let mut world = local.to_world(&frame);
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
}
