//! A raw recording's timeline (`timeline.json` in its folder): every object of the Hierarchy of
//! what was on air during the take (the program scene and the show's overlays, groups and scenes
//! shown inside others taken apart into the pictures they hold), each once, with when it showed
//! and where: so the Editor rebuilds the show as it went, each object a track of its own.
//!
//! What a raw take does with an object, by its source ([`handling`]):
//! - **Recorded**: anything whose picture changes on its own (screens, windows, games, cameras,
//!   phone cameras, browser sources and widgets, media and playlists, avatars, timers, NDI and
//!   other video feeds, guests, and any kind this version doesn't know) gets a picture-only file
//!   of its own (`take.json`'s `video`, from when it first showed).
//!   A widget whose page is held to Lightair's bridge is kept as **data** instead
//!   ([`TimelineRecorder::kept_as_data`]): no picture of it is recorded.
//! - **Carried**: pictures, text and colours are kept as their definitions (an image copied into
//!   the take's `layers` folder, text with its whole look), so the Editor draws them alike and
//!   they stay editable.
//! - **Sound**: sound-only sources are the mixer's (its raw REC files), not objects here.
//!
//! Times are on the take's files' clock (its pauses left out). A scene switch is kept with the
//! transition it played, and the stinger's or the scene's own files it played (copied into the take):
//! the objects going stay until it's over, the ones coming are there from its start. An object shown, hidden or moved during the take starts a stretch, ends one or adds a
//! place to it; text edited live starts a stretch with its new look.
//!
//! How each screen zooms, shows its pointer, clicks and keys, and which cameras shrink with it is
//! kept whole ([`TimedObject::screen`]); what that did, moment by moment, is in `views.bin`
//! ([`crate::views`]). The file is written as the take goes ([`TimelineRecorder::save`]), so one
//! that stops abruptly has it up to then.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use lightair_model::{
    Id, Scene, ScreenZoomPointer, ShapeKind, Source, TransitionKind, TransitionSettings, Workspace, kinds,
};
use serde::{Deserialize, Serialize};

use crate::studio_take_scene::What;

pub const FILE: &str = "timeline.json";

/// The version of a timeline that keeps its screens' looks and `views.bin` beside it: the Editor
/// plays its zooms, pointers and shrinking cameras as they were. 0: recorded before that.
pub const VERSION: u32 = 1;

/// Places closer together than this replace each other (a drag lands as its last place, not
/// every step of it).
const MERGE_MS: u64 = 40;

/// Looks set closer together than this replace each other (a slider's drag).
const LOOK_MERGE_MS: u64 = 1_000;

/// What a raw take does with a source's picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Handling {
    /// A picture-only file of its own.
    Recorded,
    /// Its definition, rebuilt by the Editor.
    Carried,
    /// Sound only: the mixer's files.
    Sound,
}

/// Sound-only kinds made by the desktop that `kinds::is_audio` doesn't list.
const SOUND_ONLY: [&str; 3] = ["lightair_soundboard", "lightair_voice", "lightair_piair_voice"];

/// What a raw take does with `source`'s picture.
pub fn handling(source: &Source) -> Handling {
    let kind = source.kind.as_str();
    if kinds::is_audio(kind) || SOUND_ONLY.contains(&kind) {
        return Handling::Sound;
    }
    match kind {
        // (a picture that moves is recorded as it played)
        "image_source" => {
            let file = source.settings["file"].as_str().unwrap_or("");
            let animated = Path::new(file)
                .extension()
                .is_some_and(|e| ["gif", "webp", "apng"].iter().any(|x| e.eq_ignore_ascii_case(x)));
            if animated { Handling::Recorded } else { Handling::Carried }
        }
        k if k.starts_with("text_") || k.starts_with("color_source") => Handling::Carried,
        _ => Handling::Recorded,
    }
}

/// Where an object was: its box's top-left and size as fractions of the canvas, its turn
/// (degrees clockwise) and opacity.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Place {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    #[serde(default)]
    pub rotation: f32,
    #[serde(default = "one")]
    pub opacity: f32,
}

fn one() -> f32 {
    1.0
}

/// How an object's picture was cut and turned: its crop (source pixels: left, top, right,
/// bottom), whether it filled its box (else fitted in it), mirrored, and its corners rounded (a
/// fraction of the cropped picture's short side, 0 to 0.5).
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct Look {
    #[serde(default)]
    pub crop: (u32, u32, u32, u32),
    #[serde(default)]
    pub fill: bool,
    #[serde(default)]
    pub flip_h: bool,
    #[serde(default)]
    pub flip_v: bool,
    #[serde(default)]
    pub radius: f32,
}

/// A stretch of the take an object showed for.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Stretch {
    pub from_ms: u64,
    pub to_ms: u64,
    /// Where it was from its start, then each time it moved (the take's clock).
    pub places: Vec<(u64, Place)>,
    /// Faded in over this long (a scene switch's transition brought it).
    #[serde(default)]
    pub fade_in_ms: u64,
    /// Faded out over its last this long (a transition took it off).
    #[serde(default)]
    pub fade_out_ms: u64,
    /// What it showed, when it differs from the object's (text edited live).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub what: Option<What>,
}

/// An object of the Hierarchy and when it showed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TimedObject {
    pub id: Id,
    pub name: String,
    /// The scene it's in.
    pub scene: Id,
    /// The objects a Move takes for the same one in two scenes carry this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<Id>,
    /// Its source and the source's kind.
    pub source: Id,
    pub kind: String,
    /// What it showed (a recorded file's source: `take.json`'s video entry for it).
    pub what: What,
    /// Its source's settings as they were when it first showed (a browser source's address, size
    /// and CSS; a widget's kind and style), kept whatever the Editor does with them.
    #[serde(default)]
    pub settings: serde_json::Value,
    /// Its picture effects as they were (`[{kind, on, settings}]`), when they aren't in its
    /// picture: a widget kept as data.
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub effects: serde_json::Value,
    pub look: Look,
    /// Where it was when the take first saw it (shown or not).
    pub place: Place,
    /// When it showed (none: it never did).
    pub shown: Vec<Stretch>,
    /// A screen: how it zoomed, showed the pointer, clicks and keys and shrank cameras (the last of
    /// `looks`; none: it did none of it), and each way it did and from when, when it was changed
    /// during the take.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screen: Option<Box<ScreenZoomPointer>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub looks: Vec<(u64, Option<ScreenZoomPointer>)>,
    /// A camera: what shrinks with it, and towards which picture's corner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shrinks: Option<Shrinks>,
}

/// How a camera shrinks while a screen that names it is zoomed in.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Shrinks {
    /// The picture whose nearest corner it goes towards: the canvas (all of it), or its own
    /// scene's picture where that's shown inside another.
    pub area: Place,
    /// The objects under it, which go along.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub with: Vec<Id>,
}

/// Where a take's zooms go in the Editor, when not on the screens they were of.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Zooms {
    /// The canvas's Zoom lane, over the whole picture, the cameras the screen's look names staying
    /// put (a quick recording's).
    Canvas,
}

/// What a stinger covers is kept this much longer than it needs.
const STINGER_MARGIN_MS: u64 = 100;

/// The scene a switch from `from` to `to` plays over it: the incoming scene's own, else the show's.
fn transition_scene(ws: &Workspace, from: Id, to: Id) -> Option<Id> {
    let own = ws.scene(to).and_then(|s| s.transition_scene);
    own.or(ws.show.transition_scene).filter(|o| *o != from && *o != to && ws.scene(*o).is_some())
}

/// A scene put on air during the take.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Switch {
    pub at_ms: u64,
    pub from: Option<Id>,
    pub to: Id,
    /// The scene's name.
    pub name: String,
    pub transition: TransitionSettings,
    /// The stinger it played, copied into the take.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stinger: Option<Played>,
    /// The scene it played over the switch: its objects are among the timeline's, shown meanwhile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub over: Option<Id>,
}

/// A stinger as a take keeps it: its file (in the take's folder) and when it hides the switch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Played {
    pub file: String,
    pub cut_ms: u32,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Timeline {
    /// [`VERSION`] (0: written before it was).
    #[serde(default)]
    pub version: u32,
    /// Where its zooms go in the Editor (`None`: on the screens they were of).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zooms: Option<Zooms>,
    /// The canvas's size (pixels).
    pub canvas: (u32, u32),
    pub duration_ms: u64,
    /// The scene on air when the take began, and its name.
    pub program: Option<Id>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    /// Bottom first, as first seen.
    pub objects: Vec<TimedObject>,
    pub switches: Vec<Switch>,
    /// The widgets whose picture was recorded instead of their data: their source, their
    /// object's name and why, in plain words.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pictures: Vec<(Id, String, String)>,
}

/// A source's settings as a take keeps them: nothing secret (`lightair_model::secrets`: a browser
/// source's address is only where it goes). The take needs none of it: what the source showed is in
/// its file. The whole of it stays with the source in the workspace, found by its id.
fn kept_settings(source: &Source) -> serde_json::Value {
    let mut s = source.settings.clone();
    // a widget's say which it is (what it was set to is in its own folder, when it's kept as data)
    if let Some(w) = s.get("widget").filter(|w| w.is_object()) {
        let mut kept = serde_json::json!({ "widget": { "id": w["id"], "kind": w["kind"] } });
        for k in ["width", "height", "fps", "zoom"] {
            if let Some(v) = s.get(k) {
                kept[k] = v.clone();
            }
        }
        return kept;
    }
    // (the words of a text are what it shows)
    let words = source.kind.starts_with("text_").then(|| s.get("text").cloned()).flatten();
    lightair_model::secrets::clean(&mut s);
    if let Some(w) = words {
        s["text"] = w;
    }
    s
}

/// The sources showing on air in `ws` now, each once, with its object's name.
pub fn showing(ws: &Workspace) -> Vec<(std::sync::Arc<Source>, String)> {
    let (now, sources) = on_air(ws);
    let mut out: Vec<(std::sync::Arc<Source>, String)> = Vec::new();
    for o in now.iter().filter(|o| o.shown) {
        if let Some(s) = sources.get(&o.source)
            && !out.iter().any(|(x, _)| x.id == s.id)
        {
            out.push((s.clone(), o.name.clone()));
        }
    }
    out
}

/// A stretch of a take one scene was on air for.
#[derive(Debug, Clone, PartialEq)]
pub struct Visit {
    pub scene: Id,
    pub name: String,
    /// From the moment it came on (its transition in with it) until it's gone (its transition out).
    pub from_ms: u64,
    pub to_ms: u64,
    /// The switch that brought it, and how long that took.
    pub switch: Option<(Switch, u64)>,
}

impl Timeline {
    /// Each time a scene was on air, in order. `lasts`: how long a switch's transition took, when that
    /// isn't what it was set to (a stinger's own length).
    pub fn visits(&self, lasts: impl Fn(&Switch) -> Option<u64>) -> Vec<Visit> {
        let named = |id: Id| self.switches.iter().find(|s| s.to == id).map(|s| s.name.clone()).unwrap_or_default();
        let mut starts: Vec<(Option<Id>, String, u64, Option<&Switch>)> = Vec::new();
        let first = if self.name.is_empty() { self.program.map(named).unwrap_or_default() } else { self.name.clone() };
        starts.push((self.program, first, 0, None));
        for s in self.switches.iter().filter(|s| s.at_ms < self.duration_ms) {
            // (one switched away from in the same moment never showed)
            if starts.last().is_some_and(|l| l.2 == s.at_ms) {
                starts.pop();
            }
            starts.push((Some(s.to), s.name.clone(), s.at_ms, Some(s).filter(|_| s.at_ms > 0)));
        }
        let next = |i: usize| starts.get(i + 1).map_or(self.duration_ms, |n| n.2);
        // (a transition the next switch cut short, or the end, lasts until then)
        let length = |i: usize| -> u64 {
            let Some((_, _, at, Some(s))) = starts.get(i) else { return 0 };
            let set = match s.transition.kind {
                TransitionKind::Cut => 0,
                _ => lasts(s).unwrap_or(u64::from(s.transition.duration_ms)),
            };
            set.min(next(i).saturating_sub(*at))
        };
        starts
            .iter()
            .enumerate()
            .filter_map(|(i, (scene, name, at, switch))| {
                Some(Visit {
                    scene: (*scene)?,
                    name: name.clone(),
                    from_ms: *at,
                    to_ms: next(i) + length(i + 1),
                    switch: switch.map(|s| (s.clone(), length(i))),
                })
            })
            .collect()
    }

    pub fn read(folder: &Path) -> Option<Timeline> {
        serde_json::from_slice(&std::fs::read(folder.join(FILE)).ok()?).ok()
    }

    pub fn write(&self, folder: &Path) -> std::io::Result<()> {
        self.write_as(folder, FILE)
    }

    fn write_as(&self, folder: &Path, file: &str) -> std::io::Result<()> {
        // (whole or not at all: it's written again and again while the take runs)
        let part = folder.join(format!("{file}.part"));
        std::fs::write(&part, serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?)?;
        std::fs::rename(part, folder.join(file))
    }
}

/// An object as it is now.
struct Now {
    id: Id,
    link: Option<Id>,
    name: String,
    scene: Id,
    source: Id,
    kind: String,
    shown: bool,
    place: Place,
    look: Look,
    /// A screen's look, and a camera's way of shrinking.
    screen: Option<ScreenZoomPointer>,
    shrinks: Option<Shrinks>,
}

/// Where `l` is, in a canvas that size.
fn place_of(l: &lightair_model::Layout, (cw, ch): (f32, f32)) -> Place {
    Place {
        x: l.x / cw,
        y: l.y / ch,
        w: l.width * l.scale_x / cw,
        h: l.height * l.scale_y / ch,
        rotation: l.rotation,
        opacity: l.opacity,
    }
}

/// Scene `id`'s name, nothing secret in it.
fn name_of(ws: &Workspace, id: Option<Id>) -> String {
    id.and_then(|s| ws.scene(s)).map(|s| lightair_model::secrets::name(&s.name)).unwrap_or_default()
}

/// The objects of the scenes on air in `ws` (the program, then the overlays), bottom first, in
/// the primary canvas; each scene's with its id. Sound-only sources left out.
fn on_air(ws: &Workspace) -> (Vec<Now>, HashMap<Id, std::sync::Arc<Source>>) {
    let overlays = ws.show.overlays.iter().copied().filter(|o| Some(*o) != ws.program);
    objects_of(ws, ws.program.into_iter().chain(overlays).collect())
}

/// [`on_air`] of the scenes `which`.
fn objects_of(ws: &Workspace, which: Vec<Id>) -> (Vec<Now>, HashMap<Id, std::sync::Arc<Source>>) {
    let expanded = ws.expand_nested();
    let (engine, ws) = (ws, expanded.as_ref().unwrap_or(ws));
    let canvas = ws.primary_canvas();
    let (cw, ch) = (canvas.width.max(1) as f32, canvas.height.max(1) as f32);
    let scenes: Vec<&Scene> = which.into_iter().filter_map(|id| ws.scene(id).map(|s| &**s)).collect();
    let mut out = Vec::new();
    let mut sources = HashMap::new();
    for scene in scenes {
        // where the pictures of scenes shown inside this one come from (asked when a camera needs it)
        let mut homes = None;
        for object in scene.flatten().objects {
            let Some(source) = object.source.and_then(|i| ws.sources.get(&i)) else { continue };
            if handling(source) == Handling::Sound {
                continue;
            }
            let layout = object.layouts.get(&canvas.id);
            let l = layout.copied().unwrap_or_else(|| lightair_model::Layout::boxed(0.0, 0.0, cw, ch));
            let radius = match l.shape {
                Some(s) => match s.kind {
                    ShapeKind::Circle | ShapeKind::Pill => 0.5,
                    ShapeKind::Rounded => (s.radius * 0.5).clamp(0.0, 0.5),
                },
                None => 0.0,
            };
            let shrinks = kinds::is_camera(&source.kind).then(|| {
                let homes = homes.get_or_insert_with(|| engine.nested_homes(scene.id, canvas.id));
                let under = |s: &std::sync::Arc<Scene>| -> Option<Vec<Id>> {
                    Some(s.objects[s.subtree(object.id)?].iter().map(|o| o.id).collect())
                };
                let (area, with) = match homes.get(&object.id) {
                    Some(home) => (home.scene, home.under.clone()),
                    None => (
                        lightair_model::Layout::boxed(0.0, 0.0, cw, ch),
                        engine.scenes.iter().find_map(under).unwrap_or_default(),
                    ),
                };
                Shrinks {
                    area: place_of(&area, (cw, ch)),
                    with: with.into_iter().filter(|o| *o != object.id).collect(),
                }
            });
            out.push(Now {
                id: object.id,
                link: object.link,
                // (named by its address, as some are)
                name: lightair_model::secrets::name(&object.name),
                scene: scene.id,
                source: source.id,
                kind: source.kind.clone(),
                shown: layout.is_some_and(|l| l.visible && l.opacity > 0.0),
                place: place_of(&l, (cw, ch)),
                screen: object.screen.clone().filter(|_| kinds::is_screen(&source.kind)),
                shrinks,
                look: Look {
                    crop: (l.crop.left, l.crop.top, l.crop.right, l.crop.bottom),
                    fill: l.fit == lightair_model::Fit::Fill,
                    flip_h: l.flip_h,
                    flip_v: l.flip_v,
                    radius,
                },
            });
            sources.insert(source.id, source.clone());
        }
    }
    (out, sources)
}

/// Records a take's timeline as it goes: [`TimelineRecorder::note`] after every change to the
/// document, then [`TimelineRecorder::finish`].
pub struct TimelineRecorder {
    folder: PathBuf,
    /// Its file and the folder its pictures are copied into, in the take's folder.
    file: &'static str,
    layers: &'static str,
    timeline: Timeline,
    /// Each object's index in the timeline.
    index: HashMap<Id, usize>,
    /// The objects showing now: their index and the stretch they're in.
    open: HashMap<Id, usize>,
    /// The scene on air.
    program: Option<Id>,
    /// Pictures copied into the take, by where they were.
    copied: HashMap<PathBuf, String>,
    /// The widgets kept as data: their folder in the take and their picture effects.
    data: HashMap<Id, (String, serde_json::Value)>,
}

impl TimelineRecorder {
    /// Begins with what's on air in `ws`, at the take's start; pictures are copied into `folder`.
    pub fn start(ws: &Workspace, folder: &Path) -> TimelineRecorder {
        let mut r = TimelineRecorder::new(ws, folder);
        r.note(ws, 0);
        r
    }

    /// [`TimelineRecorder::start`] before anything is noted: say which widgets are kept as data,
    /// then note the document at 0.
    pub fn new(ws: &Workspace, folder: &Path) -> TimelineRecorder {
        TimelineRecorder::beside(ws, folder, FILE, "layers")
    }

    /// [`TimelineRecorder::new`] written to `file`, its pictures copied into `layers` (both in
    /// the take's folder): a timeline beside the show's.
    pub fn beside(ws: &Workspace, folder: &Path, file: &'static str, layers: &'static str) -> TimelineRecorder {
        let canvas = ws.primary_canvas();
        TimelineRecorder {
            folder: folder.to_path_buf(),
            file,
            layers,
            timeline: Timeline {
                version: VERSION,
                zooms: None,
                canvas: (canvas.width, canvas.height),
                duration_ms: 0,
                program: ws.program,
                name: name_of(ws, ws.program),
                objects: Vec::new(),
                switches: Vec::new(),
                pictures: Vec::new(),
            },
            index: HashMap::new(),
            open: HashMap::new(),
            program: ws.program,
            copied: HashMap::new(),
            data: HashMap::new(),
        }
    }

    /// Widget `source` is kept as data in `folder` (relative to the take's) from now, with these
    /// picture effects on it.
    pub fn kept_as_data(&mut self, source: Id, folder: String, effects: serde_json::Value) {
        self.data.insert(source, (folder, effects));
    }

    /// Widget `source` (its object's `name`) is recorded as a picture from now, and why.
    pub fn kept_as_picture(&mut self, source: Id, name: String, why: String) {
        self.data.remove(&source);
        self.timeline.pictures.retain(|(s, _, _)| *s != source);
        use lightair_model::secrets;
        self.timeline.pictures.push((source, secrets::name(&name), secrets::text(&why)));
    }

    /// The sources showing now whose pictures are recorded, each once: with its object's name
    /// and its box's size (canvas pixels).
    pub fn recorded_showing(&self) -> Vec<(Id, String, (u32, u32))> {
        let mut out: Vec<(Id, String, (u32, u32))> = Vec::new();
        let (cw, ch) = (self.timeline.canvas.0 as f32, self.timeline.canvas.1 as f32);
        let mut open: Vec<usize> = self.open.values().copied().collect();
        open.sort_unstable();
        for i in open {
            let o = &self.timeline.objects[i];
            let what = o.shown.last().and_then(|s| s.what.as_ref()).unwrap_or(&o.what);
            if matches!(what, What::Recorded { .. }) && !out.iter().any(|(s, _, _)| *s == o.source) {
                let p = o.shown.last().and_then(|s| s.places.last()).map_or(o.place, |(_, p)| *p);
                out.push((o.source, o.name.clone(), ((p.w * cw).round() as u32, (p.h * ch).round() as u32)));
            }
        }
        out
    }

    /// Whether anything at all is on air or in the Hierarchy of the scenes on air.
    pub fn is_empty(&self) -> bool {
        self.timeline.objects.is_empty()
    }

    /// The document as it is at `at_ms` (the take's clock): objects shown, hidden, moved or
    /// changed, and a switch of scene with the transition it plays.
    pub fn note(&mut self, ws: &Workspace, at_ms: u64) {
        let switched = ws.program != self.program;
        // the transition a switch plays: the pair's own, the incoming scene's, else the show's
        let transition = match (self.program, ws.program) {
            (Some(from), Some(to)) if switched => {
                let incoming = ws.scene(to);
                incoming
                    .and_then(|s| s.transitions_from.get(&from).copied())
                    .or_else(|| incoming.and_then(|s| s.transition))
                    .unwrap_or(ws.transition)
            }
            _ => TransitionSettings { kind: TransitionKind::Cut, ..ws.transition },
        };
        // (what a switch plays over it: a stinger's or a scene's own; without one it's a fade, as on air)
        let mut transition = transition;
        let (stinger, over) = match (self.program, ws.program) {
            (Some(from), Some(to)) if switched => match transition.kind {
                TransitionKind::Stinger => (self.stinger_to(ws, to), None),
                TransitionKind::Scene => (None, transition_scene(ws, from, to)),
                _ => (None, None),
            },
            _ => (None, None),
        };
        if matches!(transition.kind, TransitionKind::Stinger | TransitionKind::Scene)
            && stinger.is_none()
            && over.is_none()
        {
            transition.kind = TransitionKind::Fade;
        }
        let blend = match (&stinger, transition.kind) {
            // (what goes shows until the stinger hides it)
            (Some(s), _) => u64::from(s.cut_ms) + STINGER_MARGIN_MS,
            (_, TransitionKind::Cut) => 0,
            _ => u64::from(transition.duration_ms),
        };
        if let Some(over) = over {
            self.note_over(ws, over, at_ms, blend);
        }
        if switched && let Some(to) = ws.program {
            self.timeline.switches.push(Switch {
                at_ms,
                from: self.program,
                to,
                name: name_of(ws, Some(to)),
                transition,
                stinger,
                over,
            });
        }
        let (now, sources) = on_air(ws);
        let mut seen: Vec<Id> = Vec::new();
        for o in &now {
            seen.push(o.id);
            let Some(source) = sources.get(&o.source) else { continue };
            let what = self.what_of(source);
            let i = match self.index.get(&o.id) {
                Some(i) => *i,
                None => {
                    let Some(what) = what.clone() else { continue };
                    self.timeline.objects.push(TimedObject {
                        id: o.id,
                        name: o.name.clone(),
                        scene: o.scene,
                        link: o.link,
                        source: o.source,
                        kind: o.kind.clone(),
                        what,
                        settings: kept_settings(source),
                        effects: self.data.get(&o.source).map(|d| d.1.clone()).unwrap_or_default(),
                        look: o.look,
                        place: o.place,
                        shown: Vec::new(),
                        screen: o.screen.clone().map(Box::new),
                        looks: Vec::new(),
                        shrinks: o.shrinks.clone(),
                    });
                    self.index.insert(o.id, self.timeline.objects.len() - 1);
                    self.timeline.objects.len() - 1
                }
            };
            let object = &mut self.timeline.objects[i];
            if object.effects.is_null()
                && let Some((_, effects)) = self.data.get(&o.source)
            {
                object.effects = effects.clone();
            }
            object.name.clone_from(&o.name);
            if object.screen.as_deref() != o.screen.as_ref() {
                // (what it was until now, then each way it's set)
                if object.looks.is_empty() {
                    object.looks.push((0, object.screen.as_deref().cloned()));
                }
                match object.looks.last_mut() {
                    Some((t, look)) if at_ms.saturating_sub(*t) < LOOK_MERGE_MS && *t > 0 => look.clone_from(&o.screen),
                    _ => object.looks.push((at_ms, o.screen.clone())),
                }
                object.screen = o.screen.clone().map(Box::new);
            }
            if o.shrinks.is_some() {
                object.shrinks.clone_from(&o.shrinks);
            }
            // a definition changed (text edited live): a stretch of its own
            let changed = what.as_ref().filter(|w| {
                let current = object.shown.last().and_then(|s| s.what.as_ref()).unwrap_or(&object.what);
                *w != current
            });
            let open = self.open.contains_key(&o.id);
            if open && (!o.shown || changed.is_some()) {
                let s = object.shown.last_mut().expect("an open stretch");
                s.to_ms = at_ms.max(s.from_ms);
                self.open.remove(&o.id);
            }
            if o.shown && (!self.open.contains_key(&o.id)) {
                let own = changed.cloned().or_else(|| what.clone().filter(|w| *w != object.what));
                // (brought on by a switch: it fades in with its transition)
                let fade_in = if switched && o.scene == ws.program.unwrap_or_default() { blend } else { 0 };
                object.shown.push(Stretch {
                    from_ms: at_ms,
                    to_ms: at_ms,
                    places: vec![(at_ms, o.place)],
                    fade_in_ms: fade_in,
                    fade_out_ms: 0,
                    what: own,
                });
                self.open.insert(o.id, i);
            } else if o.shown
                && let Some(s) = object.shown.last_mut()
                && s.places.last().is_some_and(|(_, p)| *p != o.place)
            {
                // moved: a place of its own, unless the last was only just set
                let several = s.places.len() > 1;
                match s.places.last_mut() {
                    Some((t, p)) if at_ms.saturating_sub(*t) < MERGE_MS && several => *p = o.place,
                    _ => s.places.push((at_ms, o.place)),
                }
            }
        }
        // what went off air (its scene switched away: it stays through the transition)
        let gone: Vec<Id> = self.open.keys().filter(|id| !seen.contains(id)).copied().collect();
        for id in gone {
            if let Some(i) = self.open.remove(&id)
                && let Some(s) = self.timeline.objects[i].shown.last_mut()
            {
                let fade = if switched { blend } else { 0 };
                s.to_ms = (at_ms + fade).max(s.from_ms);
                s.fade_out_ms = fade;
            }
        }
        self.program = ws.program;
    }

    /// The stinger a switch to `to` plays, its video copied into the take.
    fn stinger_to(&mut self, ws: &Workspace, to: Id) -> Option<Played> {
        let own = ws.scene(to).filter(|s| s.transition.is_some()).and_then(|s| s.stinger.clone());
        let s = own.or_else(|| ws.stinger.clone()).filter(|s| !s.path.is_empty())?;
        Some(Played { file: self.keep_file(Path::new(&s.path))?, cut_ms: s.cut_ms })
    }

    /// The scene `over` plays over a switch at `at_ms` for `ms`: what of it can be kept shows then. Its
    /// videos are copied into the take and play from their start; what only a recording could keep (a
    /// page, a feed) isn't there.
    fn note_over(&mut self, ws: &Workspace, over: Id, at_ms: u64, ms: u64) {
        let (now, sources) = objects_of(ws, vec![over]);
        for o in now.into_iter().filter(|o| o.shown) {
            let Some(source) = sources.get(&o.source) else { continue };
            let mut video = || {
                let s = &source.settings;
                let local = source.kind == "ffmpeg_source" && s["is_local_file"].as_bool() != Some(false);
                let file = s["local_file"].as_str().filter(|f| local && !f.is_empty())?;
                Some(What::Video { path: PathBuf::from(self.keep_file(Path::new(file))?) })
            };
            let what = match handling(source) {
                Handling::Carried => self.what_of(source),
                Handling::Recorded => video(),
                Handling::Sound => None,
            };
            let Some(what) = what else { continue };
            let shown = Stretch {
                from_ms: at_ms,
                to_ms: at_ms + ms,
                places: vec![(at_ms, o.place)],
                fade_in_ms: 0,
                fade_out_ms: 0,
                what: None,
            };
            // (played again: another stretch of the same object)
            if let Some(had) = self.timeline.objects.iter_mut().find(|t| t.id == o.id && t.scene == over) {
                had.shown.push(shown);
                continue;
            }
            self.timeline.objects.push(TimedObject {
                id: o.id,
                name: o.name.clone(),
                scene: over,
                link: o.link,
                source: o.source,
                kind: o.kind.clone(),
                what,
                settings: kept_settings(source),
                effects: serde_json::Value::Null,
                look: o.look,
                place: o.place,
                shown: vec![shown],
                screen: None,
                looks: Vec::new(),
                shrinks: None,
            });
        }
    }

    /// `from` copied into the take's transitions folder, once; its name there (`None`: it isn't there to
    /// copy). A large one is copied while the take goes on.
    fn keep_file(&mut self, from: &Path) -> Option<String> {
        if !from.is_file() {
            return None;
        }
        if let Some(rel) = self.copied.get(from) {
            return Some(rel.clone());
        }
        let name = from.file_name().map(|f| lightair_model::secrets::file_name(&f.to_string_lossy()));
        let rel = format!("transitions/{}-{}", self.copied.len(), name.unwrap_or_else(|| "video".into()));
        let to = self.folder.join(&rel);
        std::fs::create_dir_all(to.parent()?).ok()?;
        let source = from.to_path_buf();
        std::thread::spawn(move || {
            // (whole or not there: the take may end meanwhile)
            let part = to.with_extension("part");
            let _ = std::fs::copy(&source, &part).and_then(|_| std::fs::rename(&part, &to));
        });
        self.copied.insert(from.to_path_buf(), rel.clone());
        Some(rel)
    }

    /// What `source` shows, for the timeline (`None`: nothing the Editor could rebuild, such
    /// as a picture whose file is gone).
    fn what_of(&mut self, source: &Source) -> Option<What> {
        let s = &source.settings;
        match handling(source) {
            Handling::Sound => None,
            Handling::Recorded => Some(match self.data.get(&source.id) {
                Some((folder, _)) => What::Widget { source: source.id, folder: folder.clone() },
                None => What::Recorded { source: source.id },
            }),
            Handling::Carried => match source.kind.as_str() {
                "image_source" => {
                    let from = s["file"].as_str().map(PathBuf::from).filter(|p| p.is_file())?;
                    if let Some(rel) = self.copied.get(&from) {
                        return Some(What::Image { file: rel.clone() });
                    }
                    let name = format!(
                        "{}-{}",
                        self.copied.len(),
                        from.file_name()
                            .map(|f| lightair_model::secrets::file_name(&f.to_string_lossy()))
                            .unwrap_or_else(|| "image".into())
                    );
                    let rel = format!("{}/{name}", self.layers);
                    std::fs::create_dir_all(self.folder.join(self.layers))
                        .and_then(|_| std::fs::copy(&from, self.folder.join(&rel)))
                        .ok()?;
                    self.copied.insert(from, rel.clone());
                    Some(What::Image { file: rel })
                }
                k if k.starts_with("color_source") => {
                    let c = lightair_model::Colour::get(s, "color", lightair_model::Colour::WHITE);
                    Some(What::Colour { color: c.rgb_u32(), alpha: c.a as f32 / 255.0 })
                }
                _ => Some(What::StyledText { settings: kept_settings(source) }),
            },
        }
    }

    /// Its zooms go there in the Editor, not on the screens they were of.
    pub fn zooms_on(&mut self, zooms: Zooms) {
        self.timeline.zooms = Some(zooms);
    }

    /// Writes it as it would be if the take ended at `at_ms`: a take that stops abruptly keeps that.
    pub fn save(&self, at_ms: u64) -> std::io::Result<()> {
        self.ended(at_ms).write_as(&self.folder, self.file)
    }

    /// The take ended at `end_ms`: what's still showing shows until then. Written into the
    /// take's folder.
    pub fn finish(self, end_ms: u64) -> Timeline {
        let timeline = self.ended(end_ms);
        let _ = timeline.write_as(&self.folder, self.file);
        timeline
    }

    fn ended(&self, end_ms: u64) -> Timeline {
        let mut timeline = self.timeline.clone();
        for i in self.open.values() {
            if let Some(s) = timeline.objects[*i].shown.last_mut() {
                s.to_ms = end_ms.max(s.from_ms);
            }
        }
        for o in &mut timeline.objects {
            for s in &mut o.shown {
                // (a transition running past the end is cut there)
                s.to_ms = s.to_ms.min(end_ms.max(s.from_ms));
                s.fade_out_ms = s.fade_out_ms.min(s.to_ms - s.from_ms);
            }
            o.shown.retain(|s| s.to_ms > s.from_ms);
        }
        timeline.duration_ms = end_ms;
        timeline
    }
}
