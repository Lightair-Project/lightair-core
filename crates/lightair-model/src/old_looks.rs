//! Workspaces from before each screen had its own look (store format 3 and before): a scene had
//! one [`ScreenZoomPointer`] (`screen`) for all its screen captures, which also said how often a
//! raw take records them (`record_fps`) and whether it keeps its cameras' backgrounds
//! (`camera_background`). Loading gives each scene's look to every screen capture in it, the rate
//! to those screens, and the backgrounds to the scene's cameras.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::{Value, json};

use crate::kinds;
use crate::model::{Id, ScreenZoomPointer, Workspace};

/// The scenes' looks of an old workspace, gathered from its scene files and then its journal.
#[derive(Debug, Default)]
pub struct OldLooks(BTreeMap<Id, Value>);

impl OldLooks {
    /// A scene as an old file (or command) has it.
    pub fn scene(&mut self, scene: &Value) {
        if let Some(id) = id_of(&scene["id"])
            && let Some(look) = scene.get("screen")
        {
            self.0.insert(id, look.clone());
        }
    }

    /// A command from an old journal: what it says of a scene's look.
    pub fn command(&mut self, command: &Value) {
        for name in ["SetScreenZoomPointer", "SetSceneScreen"] {
            if let Some(c) = command.get(name)
                && let Some(id) = id_of(&c["scene"])
            {
                self.0.insert(id, c["screen"].clone());
            }
        }
        if let Some(c) = command.get("AddScene") {
            self.scene(&c["scene"]);
        }
        if let Some(all) = command.get("Batch").and_then(|b| b["commands"].as_array()) {
            for c in all {
                self.command(c);
            }
        }
    }

    /// Gives the looks to `workspace`'s screens (its kinds already portable).
    pub fn give(self, workspace: &mut Workspace) {
        for (id, old) in self.0 {
            let Some(at) = workspace.scene_index(id) else { continue };
            let look = serde_json::from_value::<Option<ScreenZoomPointer>>(old.clone()).ok().flatten();
            let scene = Arc::make_mut(&mut workspace.scenes[at]);
            for object in &mut scene.objects {
                let Some(source) = object.source.and_then(|s| workspace.sources.get_mut(&s)) else { continue };
                if kinds::is_screen(&source.kind) {
                    object.screen = look.clone();
                    // (a screen in several scenes: the fastest asked)
                    let fps = old["record_fps"].as_u64().unwrap_or(0).min(240) as u32;
                    if fps > kinds::take_fps(&source.settings).unwrap_or(0) {
                        set(Arc::make_mut(source), kinds::TAKE_FPS, json!(fps));
                    }
                } else if source.kind == kinds::CAMERA && old["camera_background"].as_bool() == Some(false) {
                    set(Arc::make_mut(source), kinds::TAKE_BACKGROUND, json!(false));
                }
            }
        }
    }
}

fn set(source: &mut crate::Source, key: &str, value: Value) {
    if let Some(settings) = source.settings.as_object_mut() {
        settings.insert(key.into(), value);
    }
}

fn id_of(v: &Value) -> Option<Id> {
    serde_json::from_value(v.clone()).ok()
}
