//! The workspace document (docs/07-scenes-objects-canvas.md, docs/14-data-persistence-settings.md).
//!
//! Snapshots are immutable and share structure: scenes and sources sit behind `Arc`, so cloning
//! a `Workspace` to apply a command copies pointers, and unchanged parts compare by pointer.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::Colour;
use uuid::Uuid;

/// Stable identifier for every entity. UUIDv7: unique and roughly time-ordered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Id(pub Uuid);

impl Id {
    pub fn new() -> Self {
        Self(Uuid::now_v7())
    }

    /// The id of nothing (a placeholder where an id is needed but none applies).
    pub const fn nil() -> Self {
        Self(Uuid::nil())
    }
}

impl Default for Id {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for Id {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// A complete show setup.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Workspace {
    pub id: Id,
    pub name: String,
    /// Output canvas shapes. The first is the primary canvas.
    #[serde(alias = "formats")]
    pub canvases: Vec<Canvas>,
    #[serde(alias = "inputs")]
    pub sources: BTreeMap<Id, Arc<Source>>,
    /// Scenes in display order.
    pub scenes: Vec<Arc<Scene>>,
    /// The scene on air.
    pub program: Option<Id>,
    /// Global audio tracks in mixer order (docs/10-audio.md).
    #[serde(default)]
    pub tracks: Vec<Arc<Track>>,
    /// Buses, mixes and the master.
    #[serde(default)]
    pub audio: AudioSetup,
    /// Recording and streaming settings (docs/11-outputs-streaming-recording.md). Stream keys
    /// are not here: they live in the OS credential store, keyed by destination id.
    #[serde(default)]
    pub outputs: OutputSettings,
    /// How scene switches look (docs/07-scenes-objects-canvas.md, "Transitions").
    #[serde(default)]
    pub transition: TransitionSettings,
    /// The stinger video used by the Stinger transition.
    #[serde(default)]
    pub stinger: Option<Stinger>,
    /// Studio mode's four quick transitions: each puts the cued scene on air at once with its own
    /// kind and duration.
    #[serde(default = "default_quick_transitions")]
    pub quick_transitions: [TransitionSettings; 4],
    /// The show around the scenes: overlays on every scene, the soundboard, the rundown, the
    /// scene a Scene transition plays.
    #[serde(default, skip_serializing_if = "Show::is_empty")]
    pub show: Show,
}

/// What runs across scenes (docs/13-extensibility-and-compatibility.md, "Built-in replacements").
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Show {
    /// Scenes drawn over every scene in every canvas, bottom first (a downstream keyer): a
    /// logo, a ticker, a webcam frame that stays whatever is on air.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub overlays: Vec<Id>,
    /// The scene the Scene transition plays over a switch (when a scene has none of its own).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transition_scene: Option<Id>,
    /// The soundboard's pads, in order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub pads: Vec<Pad>,
    /// The rundown: the show's segments in running order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub rundown: Vec<Segment>,
    /// PTZ cameras the PTZ panel drives.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub ptz: Vec<PtzCamera>,
}

/// A pan-tilt-zoom camera on the network, driven by VISCA.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PtzCamera {
    pub id: Id,
    pub name: String,
    /// Its address (an IP address or a name).
    pub host: String,
    pub port: u16,
    /// "visca-ip" (Sony's VISCA over IP, UDP) or "visca-tcp" (VISCA over TCP).
    pub protocol: String,
    /// The preset (0–127) it goes to when a scene goes on air, by the scene's id.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub scene_presets: BTreeMap<Id, u8>,
}

impl PtzCamera {
    pub fn new(name: impl Into<String>, host: impl Into<String>) -> Self {
        Self {
            id: Id::new(),
            name: name.into(),
            host: host.into(),
            port: 52381,
            protocol: "visca-ip".into(),
            scene_presets: BTreeMap::new(),
        }
    }
}

impl Show {
    pub fn is_empty(&self) -> bool {
        self == &Show::default()
    }
}

/// A soundboard pad: a sound played on stream, from the panel, a hotkey or an automation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Pad {
    pub id: Id,
    pub name: String,
    /// The sound file.
    pub file: String,
    /// 0..=100.
    #[serde(default = "full")]
    pub volume: f32,
    /// A global shortcut that plays it ("cmd+shift+1"); empty: none.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub hotkey: String,
    /// A colour for its tile (0xRRGGBB).
    #[serde(default)]
    pub color: u32,
    /// Plays over and over until pressed again.
    #[serde(default)]
    pub looped: bool,
}

fn full() -> f32 {
    100.0
}

impl Pad {
    pub fn new(name: impl Into<String>, file: impl Into<String>) -> Self {
        Self {
            id: Id::new(),
            name: name.into(),
            file: file.into(),
            volume: 100.0,
            hotkey: String::new(),
            color: 0x5B8DEF,
            looped: false,
        }
    }
}

/// A segment of the rundown: what's on, for how long, and the scene it starts on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Segment {
    pub id: Id,
    pub title: String,
    /// Planned length in seconds (0: open-ended).
    #[serde(default)]
    pub seconds: u32,
    /// The scene put on air when the segment starts; `None`: whatever is on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scene: Option<Id>,
    /// Notes for whoever runs it (talking points, cues).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub notes: String,
}

impl Segment {
    pub fn new(title: impl Into<String>) -> Self {
        Self { id: Id::new(), title: title.into(), seconds: 300, scene: None, notes: String::new() }
    }
}

/// A stinger: a video (usually with alpha) that plays over the switch; the scene changes
/// underneath at `cut_ms`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Stinger {
    pub path: String,
    pub cut_ms: u32,
}

impl Workspace {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            id: Id::new(),
            name: name.into(),
            canvases: vec![Canvas::landscape()],
            sources: BTreeMap::new(),
            scenes: Vec::new(),
            program: None,
            tracks: Vec::new(),
            audio: AudioSetup::default(),
            outputs: OutputSettings::default(),
            transition: TransitionSettings::default(),
            stinger: None,
            quick_transitions: default_quick_transitions(),
            show: Show::default(),
        }
    }

    /// The same workspace (id, name, canvases) with no content: the baseline for a full rebuild,
    /// `diff(&p.empty_like(), &p)`.
    pub fn empty_like(&self) -> Self {
        Self {
            id: self.id,
            name: self.name.clone(),
            canvases: self.canvases.clone(),
            sources: BTreeMap::new(),
            scenes: Vec::new(),
            program: None,
            tracks: Vec::new(),
            audio: AudioSetup::default(),
            outputs: self.outputs.clone(),
            transition: self.transition,
            stinger: self.stinger.clone(),
            quick_transitions: self.quick_transitions,
            show: self.show.clone(),
        }
    }

    pub fn primary_canvas(&self) -> &Canvas {
        &self.canvases[0]
    }

    pub fn scene(&self, id: Id) -> Option<&Arc<Scene>> {
        self.scenes.iter().find(|s| s.id == id)
    }

    pub fn scene_index(&self, id: Id) -> Option<usize> {
        self.scenes.iter().position(|s| s.id == id)
    }

    pub fn canvas(&self, id: Id) -> Option<&Canvas> {
        self.canvases.iter().find(|f| f.id == id)
    }

    /// A canvas's colour settings (the defaults when none were set).
    pub fn canvas_colour(&self, id: Id) -> CanvasColour {
        self.outputs.canvas_colours.get(&id).copied().unwrap_or_default()
    }

    pub fn track(&self, id: Id) -> Option<&Arc<Track>> {
        self.tracks.iter().find(|t| t.id == id)
    }

    pub fn track_index(&self, id: Id) -> Option<usize> {
        self.tracks.iter().position(|t| t.id == id)
    }

    /// Objects anywhere in the workspace that use `source`.
    pub fn objects_using(&self, source: Id) -> impl Iterator<Item = (&Scene, &Object)> {
        self.scenes
            .iter()
            .flat_map(move |s| s.objects.iter().filter(move |l| l.source == Some(source)).map(move |l| (&**s, l)))
    }
}

/// An output canvas shape.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Canvas {
    pub id: Id,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
}

impl Canvas {
    /// Frames a second.
    pub fn fps(&self) -> f64 {
        self.fps_num as f64 / self.fps_den.max(1) as f64
    }

    pub fn landscape() -> Self {
        Self { id: Id::new(), name: "Landscape".into(), width: 1920, height: 1080, fps_num: 60, fps_den: 1 }
    }
    pub fn vertical() -> Self {
        Self { id: Id::new(), name: "Vertical".into(), width: 1080, height: 1920, fps_num: 60, fps_den: 1 }
    }
    pub fn square() -> Self {
        Self { id: Id::new(), name: "Square".into(), width: 1080, height: 1080, fps_num: 60, fps_den: 1 }
    }
    /// 4:5, the tallest feed post most platforms show uncropped.
    pub fn portrait() -> Self {
        Self { id: Id::new(), name: "Portrait".into(), width: 1080, height: 1350, fps_num: 60, fps_den: 1 }
    }
    /// Any size, rounded to even numbers (encoders need them) and kept within 16..=7680.
    pub fn custom(name: impl Into<String>, width: u32, height: u32) -> Self {
        let even = |v: u32| (v.clamp(16, 7680) / 2) * 2;
        Self { id: Id::new(), name: name.into(), width: even(width), height: even(height), fps_num: 60, fps_den: 1 }
    }
}

/// The colour a canvas is mixed in and its outputs carry (lightair/docs/plans/colour-settings.md,
/// and hdr.md for the dynamic range). The defaults are what every canvas was before there was a
/// choice: SDR, sRGB-encoded colour with BT.709's primaries and matrix, limited range.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CanvasColour {
    /// The space an SDR canvas is mixed in (an HDR canvas is Rec.2020 whatever this says).
    pub space: ColourSpace,
    pub range: ColourRange,
    /// How colour is packed into Y'CbCr; `None` follows the space ([`ColourSpace::matrix`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matrix: Option<ColourMatrix>,
    /// SDR, or HDR with the PQ (HDR10) or HLG curve.
    #[serde(skip_serializing_if = "DynamicRange::is_sdr")]
    pub dynamic_range: DynamicRange,
    /// HDR: how bright SDR white (an SDR source's white, the canvas's 1.0) is, in nits.
    #[serde(skip_serializing_if = "CanvasColour::is_default_white")]
    pub sdr_white_nits: u16,
    /// HDR: the brightest highlight the canvas is mastered for, in nits (written to outputs as
    /// mastering metadata; brighter sources are tone-mapped down to it).
    #[serde(skip_serializing_if = "CanvasColour::is_default_peak")]
    pub peak_nits: u16,
}

impl Default for CanvasColour {
    fn default() -> CanvasColour {
        CanvasColour {
            space: ColourSpace::default(),
            range: ColourRange::default(),
            matrix: None,
            dynamic_range: DynamicRange::Sdr,
            sdr_white_nits: CanvasColour::SDR_WHITE,
            peak_nits: CanvasColour::PEAK,
        }
    }
}

impl CanvasColour {
    /// The broadcast reference white (ITU-R BT.2408), nits.
    pub const SDR_WHITE: u16 = 203;
    pub const PEAK: u16 = 1000;
    /// The ranges the settings allow, nits.
    pub const SDR_WHITE_RANGE: (u16, u16) = (80, 400);
    pub const PEAK_RANGE: (u16, u16) = (400, 4000);

    fn is_default_white(v: &u16) -> bool {
        *v == Self::SDR_WHITE
    }

    fn is_default_peak(v: &u16) -> bool {
        *v == Self::PEAK
    }

    /// The canvas is HDR (mixed in floating point, its outputs HDR where they can be).
    pub fn is_hdr(&self) -> bool {
        self.dynamic_range != DynamicRange::Sdr
    }

    /// SDR white and the peak in nits, kept within their ranges and the peak above white.
    pub fn nits(&self) -> (f32, f32) {
        let (w0, w1) = Self::SDR_WHITE_RANGE;
        let (p0, p1) = Self::PEAK_RANGE;
        let white = self.sdr_white_nits.clamp(w0, w1) as f32;
        (white, (self.peak_nits.clamp(p0, p1) as f32).max(white))
    }

    /// The matrix used: the chosen one, else the space's (BT.2020 for an HDR canvas).
    pub fn matrix(&self) -> ColourMatrix {
        match self.matrix {
            Some(m) => m,
            None if self.is_hdr() => ColourMatrix::Bt2020,
            None => self.space.matrix(),
        }
    }

    /// The colour space's name as the settings show it: "Rec.709", or "Rec.2020 · PQ" for HDR.
    pub fn space_label(&self) -> &'static str {
        match self.dynamic_range {
            DynamicRange::Sdr => self.space.label(),
            DynamicRange::Hdr10 => "Rec.2020 · PQ",
            DynamicRange::Hlg => "Rec.2020 · HLG",
        }
    }

    /// "Rec.709 · Limited", as a canvas's summary shows it ("HDR10 · Limited" for HDR).
    pub fn label(&self) -> String {
        match self.dynamic_range {
            DynamicRange::Sdr => format!("{} · {}", self.space.label(), self.range.label()),
            hdr => format!("{} · {}", hdr.label(), self.range.label()),
        }
    }
}

/// A canvas's dynamic range: SDR, or HDR carried with the PQ curve (HDR10) or HLG.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DynamicRange {
    #[default]
    Sdr,
    Hdr10,
    Hlg,
}

impl DynamicRange {
    pub const ALL: [DynamicRange; 3] = [DynamicRange::Sdr, DynamicRange::Hdr10, DynamicRange::Hlg];

    pub fn is_sdr(&self) -> bool {
        *self == DynamicRange::Sdr
    }

    pub fn label(self) -> &'static str {
        match self {
            DynamicRange::Sdr => "SDR",
            DynamicRange::Hdr10 => "HDR10",
            DynamicRange::Hlg => "HLG",
        }
    }
}

/// A canvas's colour space. Rec.2020 and Rec.2100 (PQ, HLG) come with HDR.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColourSpace {
    /// BT.709's primaries with the sRGB curve: how Lightair draws, and what recordings were
    /// tagged before the choice (players show them as drawn).
    #[default]
    Srgb,
    /// BT.709's primaries, tagged with BT.709's transfer: what broadcast and editing apps expect.
    Rec709,
    /// Display P3's primaries with the sRGB curve: recordings tagged so; streams converted to
    /// Rec.709.
    DisplayP3,
}

impl ColourSpace {
    pub const ALL: [ColourSpace; 3] = [ColourSpace::Rec709, ColourSpace::Srgb, ColourSpace::DisplayP3];

    pub fn label(self) -> &'static str {
        match self {
            ColourSpace::Srgb => "sRGB",
            ColourSpace::Rec709 => "Rec.709",
            ColourSpace::DisplayP3 => "Display P3",
        }
    }

    /// The matrix "Auto" means for this space.
    pub fn matrix(self) -> ColourMatrix {
        ColourMatrix::Bt709
    }
}

/// Limited (16–235, video's) or full (0–255) range.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColourRange {
    #[default]
    Limited,
    Full,
}

impl ColourRange {
    pub fn label(self) -> &'static str {
        match self {
            ColourRange::Limited => "Limited",
            ColourRange::Full => "Full",
        }
    }
}

/// The Y'CbCr matrix.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColourMatrix {
    Bt709,
    Bt601,
    Bt2020,
}

impl ColourMatrix {
    pub const ALL: [ColourMatrix; 3] = [ColourMatrix::Bt709, ColourMatrix::Bt601, ColourMatrix::Bt2020];

    pub fn label(self) -> &'static str {
        match self {
            ColourMatrix::Bt709 => "BT.709",
            ColourMatrix::Bt601 => "BT.601",
            ColourMatrix::Bt2020 => "BT.2020",
        }
    }
}

/// A media source, opened once and used by any number of objects.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Source {
    pub id: Id,
    pub name: String,
    /// The source's kind: a portable kind (`kinds`), one of Lightair's own (`lightair_timer`…)
    /// or an OBS source id, its settings in OBS's format (`image_source`, `color_source_v3`,
    /// `text_ft2_source_v2`…).
    pub kind: String,
    /// Source settings as JSON, in the kind's own shape (OBS's for its kinds; opaque for plug-in
    /// sources).
    pub settings: serde_json::Value,
    /// Source effects: applied wherever the source appears (docs/08-video-effects.md).
    #[serde(default)]
    pub effects: Vec<Effect>,
}

/// An ordered stack of objects. Index 0 is the bottom.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Scene {
    pub id: Id,
    pub name: String,
    #[serde(alias = "layers")]
    pub objects: Vec<Object>,
    /// How switching to this scene looks on air; `None`: the workspace's transition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transition: Option<TransitionSettings>,
    /// Its own stinger video (with its own transition a Stinger); `None`: the workspace's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stinger: Option<Stinger>,
    /// How switching to this scene looks when coming from a particular scene (by that scene's
    /// id): ahead of `transition` and the workspace's.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub transitions_from: BTreeMap<Id, TransitionSettings>,
    /// The scene its own Scene transition plays; `None`: the workspace's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transition_scene: Option<Id>,
    /// Notes for this scene, shown in the Notes panel (and scrolled as a teleprompter).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub notes: String,
    /// The folder it's listed in, in the Scenes panel; empty: none.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub folder: String,
}

/// How a screen capture zooms and shows the pointer in its scene, live (docs/plans/screen-studio.md,
/// "Zoom" and "Cursor"): each screen object's own ([`Object::screen`]), so one capture can look
/// different in every scene.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ScreenZoomPointer {
    /// When it zooms: [`ScreenZoomPointer::ZOOM_OFF`], `ZOOM_CLICKS` (in to a click, out after
    /// `zoom_hold_s` without one), `ZOOM_ALWAYS` (always in, following the pointer) or
    /// `ZOOM_TOGGLE` (in, following the pointer, while a shortcut has turned it on).
    pub zoom: i64,
    /// How far (1.25–4×).
    pub zoom_scale: f32,
    /// How long it stays in after the last click (s).
    pub zoom_hold_s: f32,
    /// How it moves: 0 focused (quick) … 1 smooth (slow).
    pub zoom_motion: f32,
    /// On clicks: typing zooms in too, looking where the last click was (the text field).
    pub zoom_typing: bool,
    /// Shows a badge by the real pointer (on your screen, never in the picture) while the scene
    /// is live and zoomed in, so you know viewers see the zoomed screen.
    pub zoom_badge: bool,
    /// Lightair draws the pointer (bigger, smoothed, styled); else the capture's own.
    #[serde(alias = "cursor")]
    pub pointer_drawn: bool,
    /// No pointer at all (neither drawn nor the capture's own; no clicks drawn).
    #[serde(alias = "cursor_hidden")]
    pub pointer_hidden: bool,
    /// 0 pointer, 1 dot, 2 ring.
    #[serde(alias = "cursor_style")]
    pub pointer_style: i64,
    #[serde(alias = "cursor_size")]
    pub pointer_size: f32,
    /// 0 none … 1 a slow glide.
    #[serde(alias = "cursor_smoothing")]
    pub pointer_smoothing: f32,
    /// Hidden after this long still (s; 0 never).
    #[serde(alias = "cursor_idle_s")]
    pub pointer_idle_s: f32,
    #[serde(alias = "cursor_tilt")]
    pub pointer_tilt: bool,
    /// The dot, ring and click colour.
    #[serde(alias = "cursor_color")]
    pub pointer_color: Colour,
    /// 0 none, 1 circle, 2 ripple.
    pub clicks: i64,
    /// The keys pressed, drawn over the screen (off by default).
    pub keys: crate::keycaps::Keycaps,
    /// A sound at each click, kept with the take (off by default).
    pub click_sound: crate::click_sound::ClickSound,
    /// The scene's cameras (their objects) that get smaller while this screen is zoomed in,
    /// towards the corner of the canvas they're nearest; none by default. One that isn't in the
    /// scene any more counts for nothing.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub shrink: Vec<Id>,
    /// How small they get with the screen all the way in: a share of their size (0.3–0.95).
    pub shrink_to: f32,
}

impl ScreenZoomPointer {
    pub const ZOOM_OFF: i64 = 0;
    pub const ZOOM_CLICKS: i64 = 1;
    pub const ZOOM_ALWAYS: i64 = 2;
    pub const ZOOM_TOGGLE: i64 = 3;

    /// Whether Lightair draws (or hides) the pointer on the screen itself, so its capture leaves
    /// the system's out.
    pub fn own_pointer(&self) -> bool {
        self.pointer_drawn || self.pointer_hidden
    }

    /// The look with the objects it names (the cameras that shrink) renamed by `id`; one it has
    /// no new name for is dropped.
    pub fn renamed(mut self, id: impl Fn(Id) -> Option<Id>) -> Self {
        self.shrink = self.shrink.into_iter().filter_map(id).collect();
        self
    }
}

impl Default for ScreenZoomPointer {
    fn default() -> Self {
        ScreenZoomPointer {
            zoom: ScreenZoomPointer::ZOOM_CLICKS,
            zoom_scale: 2.0,
            zoom_hold_s: 2.0,
            zoom_motion: 0.5,
            zoom_typing: true,
            zoom_badge: true,
            pointer_drawn: true,
            pointer_hidden: false,
            pointer_style: 0,
            pointer_size: 1.5,
            pointer_smoothing: 0.5,
            pointer_idle_s: 3.0,
            pointer_tilt: true,
            pointer_color: Colour::from_obs(0xFFFF_9000),
            clicks: 2,
            keys: Default::default(),
            click_sound: Default::default(),
            shrink: Vec::new(),
            shrink_to: 0.65,
        }
    }
}

impl Scene {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            id: Id::new(),
            name: name.into(),
            objects: Vec::new(),
            transition: None,
            stinger: None,
            transitions_from: BTreeMap::new(),
            transition_scene: None,
            notes: String::new(),
            folder: String::new(),
        }
    }
    pub fn object(&self, id: Id) -> Option<&Object> {
        self.objects.iter().find(|l| l.id == id)
    }
    pub fn object_index(&self, id: Id) -> Option<usize> {
        self.objects.iter().position(|l| l.id == id)
    }
}

/// A source placed in a scene, arranged per canvas; or, without a source, an *empty* holding
/// other objects (see `hierarchy`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Object {
    pub id: Id,
    pub name: String,
    /// The picture; `None` for an empty.
    #[serde(alias = "input")]
    pub source: Option<Id>,
    /// The object this one sits in (its layout is in that object's space).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<Id>,
    /// The prefab this object (and what's under it) was placed from: the asset's file name in
    /// the workspace's `assets` folder, where it was last. Only an instance's root carries it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefab: Option<String>,
    /// That prefab's own id (kept in its file): the link holds when the file is renamed.
    /// Instances placed before prefabs had ids have none, and go by `prefab` alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefab_id: Option<Id>,
    /// Layout per canvas id. A canvas without an entry hides the object in that canvas.
    pub layouts: BTreeMap<Id, Layout>,
    pub locked: bool,
    /// The same thing as the objects with this link in other scenes, though it shows another
    /// source (each screen recording scene's own backdrop): the Move transition glides between
    /// them. Objects showing the same source glide anyway.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<Id>,
    /// A screen capture: how it zooms, and how the pointer, clicks and keys are drawn on it, in
    /// this scene (`None`: as captured).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screen: Option<ScreenZoomPointer>,
}

/// Where and how a object appears in one canvas.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Layout {
    /// Top-left of the object's box, in canvas pixels.
    pub x: f32,
    pub y: f32,
    /// Box size in canvas pixels; the source is fitted into it (`fit`).
    pub width: f32,
    pub height: f32,
    /// Degrees clockwise around the box centre.
    pub rotation: f32,
    pub crop: Crop,
    pub fit: Fit,
    pub visible: bool,
    pub opacity: f32,
    /// A cut-out of the (cropped) picture: rounded box, circle or pill.
    #[serde(default)]
    pub shape: Option<Shape>,
    /// Mirror the picture left↔right / top↔bottom.
    #[serde(default)]
    pub flip_h: bool,
    #[serde(default)]
    pub flip_v: bool,
    /// 3D tilt in degrees, with perspective: around the horizontal axis (positive: the bottom
    /// recedes) and around the vertical axis (positive: the left side recedes).
    #[serde(default)]
    pub tilt_x: f32,
    #[serde(default)]
    pub tilt_y: f32,
    /// Scale of this object's space: its children grow with it (an empty's size, in effect).
    #[serde(default = "one")]
    pub scale_x: f32,
    #[serde(default = "one")]
    pub scale_y: f32,
}

fn one() -> f32 {
    1.0
}

impl Layout {
    pub fn boxed(x: f32, y: f32, width: f32, height: f32) -> Self {
        Self {
            x,
            y,
            width,
            height,
            rotation: 0.0,
            crop: Crop::default(),
            fit: Fit::Fit,
            visible: true,
            opacity: 1.0,
            shape: None,
            flip_h: false,
            flip_v: false,
            tilt_x: 0.0,
            tilt_y: 0.0,
            scale_x: 1.0,
            scale_y: 1.0,
        }
    }
}

impl Layout {
    /// Where the whole, uncropped source would sit at this object's scale: what crop mode shows
    /// (dimmed outside the crop). `source` is the source's pixel size. The result is stretched
    /// to its box, uncropped and unshaped.
    pub fn uncropped(&self, source: (f32, f32)) -> Layout {
        let c = self.crop;
        let vis_w = (source.0 - (c.left + c.right) as f32).max(1.0);
        let vis_h = (source.1 - (c.top + c.bottom) as f32).max(1.0);
        // Canvas pixels per source pixel.
        let (sx, sy) = (self.width / vis_w, self.height / vis_h);
        let (l, r) = (c.left as f32 * sx, c.right as f32 * sx);
        let (t, b) = (c.top as f32 * sy, c.bottom as f32 * sy);
        let (w, h) = (self.width + l + r, self.height + t + b);
        // The centre moves by half the difference, in the object's own (rotated) frame.
        let (ox, oy) = ((r - l) / 2.0, (b - t) / 2.0);
        let (sin, cos) = self.rotation.to_radians().sin_cos();
        let (wx, wy) = (ox * cos - oy * sin, ox * sin + oy * cos);
        let (cx, cy) = (self.x + self.width / 2.0 + wx, self.y + self.height / 2.0 + wy);
        Layout {
            x: cx - w / 2.0,
            y: cy - h / 2.0,
            width: w,
            height: h,
            crop: Crop::default(),
            fit: Fit::Stretch,
            shape: None,
            ..*self
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ShapeKind {
    Rounded,
    /// The largest circle that fits, centred.
    Circle,
    /// Fully rounded short ends.
    Pill,
}

/// How a object is cut out (docs/07-scenes-objects-canvas.md, "Masks").
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Shape {
    pub kind: ShapeKind,
    /// Rounded: corner radius as a fraction of half the short side (0..1).
    pub radius: f32,
    /// Soft edge, in source pixels.
    pub feather: f32,
    /// Border width in source pixels (0 = none) and its colour.
    pub border: f32,
    pub border_color: Colour,
}

impl Shape {
    pub fn new(kind: ShapeKind) -> Self {
        Self { kind, radius: 0.25, feather: 1.0, border: 0.0, border_color: Colour::WHITE }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Crop {
    pub left: u32,
    pub top: u32,
    pub right: u32,
    pub bottom: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Fit {
    /// Scale to fit inside the box, keep aspect ratio.
    Fit,
    /// Scale to cover the box, keep aspect ratio, crop the overflow.
    Fill,
    /// Stretch to the box.
    Stretch,
    /// Native size, centred in the box.
    Original,
}

/// A channel strip in the mixer: one audio source, its effects, level and routing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Track {
    pub id: Id,
    pub name: String,
    #[serde(alias = "input")]
    pub source: Id,
    /// Fader level in dB (−∞ is represented by `f32::NEG_INFINITY`, serialized as null).
    #[serde(with = "db")]
    pub volume_db: f32,
    pub muted: bool,
    /// Sent to the cue (monitoring) mix.
    pub cue: bool,
    /// Insert effects, in order.
    pub effects: Vec<Effect>,
    /// Which of the source's channels (a multi-channel interface: one mic per channel).
    #[serde(default)]
    pub channels: TrackChannels,
    /// −1 (left) .. 1 (right).
    #[serde(default)]
    pub pan: f32,
    /// Source trim (dB), before the effects.
    #[serde(default)]
    pub trim_db: f32,
    /// Polarity.
    #[serde(default)]
    pub invert: bool,
    /// Sum to mono.
    #[serde(default)]
    pub mono: bool,
    /// The track's sound held back (ms, 0–1,000; a negative value counts as 0) to line up with
    /// a late picture.
    #[serde(default)]
    pub sync_ms: i32,
    /// Solo (listen): while any track is soloed the cue (monitor) mix carries only the soloed
    /// tracks. What goes on air is untouched.
    #[serde(default)]
    pub solo: bool,
    /// How the track's sound opens: always, only while its key is held (push to talk), or
    /// always but while its key is held (push to mute).
    #[serde(default)]
    pub talk: TalkMode,
    /// The key held for push to talk or push to mute, as global shortcuts store keys
    /// ("cmd-shift-t"); none: not set.
    #[serde(default)]
    pub talk_keys: Option<String>,
    /// A key that mutes or unmutes the track from any app.
    #[serde(default)]
    pub mute_keys: Option<String>,
    /// Where the fader's output goes.
    #[serde(default)]
    pub route: Route,
    /// Sends to mixes (headphones, VOD, mix-minus).
    #[serde(default)]
    pub sends: Vec<Send>,
    /// Recorded to its own audio file (REC lit) in recordings.
    #[serde(default)]
    pub record: bool,
    /// Recorded to its own audio file (REC lit) in raw recordings: on unless turned off.
    #[serde(default = "default_true")]
    pub record_raw: bool,
    /// What its own audio file holds: as heard (`true`: trim, polarity, mono, sync, effects,
    /// fader and pan baked in), or the clean input, its settings carried to the Editor beside
    /// the file (`false`).
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub bake: bool,
    /// The strip's colour in the mixer (0xRRGGBB).
    #[serde(default)]
    pub color: Option<u32>,
    /// The user renamed it. (A track's name is its own either way: it never follows its source.)
    #[serde(default)]
    pub named: bool,
}

impl Track {
    pub fn new(name: impl Into<String>, source: Id) -> Self {
        Self {
            id: Id::new(),
            name: name.into(),
            source,
            volume_db: 0.0,
            muted: false,
            cue: false,
            effects: Vec::new(),
            channels: TrackChannels::All,
            pan: 0.0,
            trim_db: 0.0,
            invert: false,
            mono: false,
            sync_ms: 0,
            solo: false,
            talk: TalkMode::Always,
            talk_keys: None,
            mute_keys: None,
            route: Route::Master,
            sends: Vec::new(),
            record: false,
            record_raw: true,
            bake: true,
            color: None,
            named: false,
        }
    }
}

/// How a track's sound opens (a microphone's push to talk).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TalkMode {
    /// Always on (muted only by its mute).
    #[default]
    Always,
    /// Silent except while its key is held.
    PushToTalk,
    /// On except while its key is held.
    PushToMute,
}

/// Which channels of its source a track takes (0-based).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrackChannels {
    /// The source as it comes (mono sources on both sides).
    #[default]
    All,
    Mono(u16),
    Stereo(u16, u16),
}

/// Where a strip's output goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Route {
    /// The master: what the stream and the recording's main track carry.
    #[default]
    #[serde(alias = "program")]
    Master,
    /// A bus (a group, or an FX return).
    Bus(Id),
    /// Only its sends (heard in a mix, never on air).
    None,
}

/// A send to a mix.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Send {
    pub mix: Id,
    pub level_db: f32,
    /// Before the fader (a monitor mix that doesn't follow the main faders) or after.
    #[serde(default)]
    pub pre_fader: bool,
}

/// A bus: a strip fed by tracks routed to it ("Guests", "Music") or by sends (an FX return).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Bus {
    pub id: Id,
    pub name: String,
    #[serde(with = "db")]
    pub volume_db: f32,
    pub muted: bool,
    #[serde(default)]
    pub pan: f32,
    #[serde(default)]
    pub effects: Vec<Effect>,
    #[serde(default)]
    pub route: Route,
    #[serde(default)]
    pub sends: Vec<Send>,
    /// Recorded to its own audio file (REC lit) in recordings.
    #[serde(default)]
    pub record: bool,
    /// Recorded to its own audio file (REC lit) in raw recordings (its tracks are already).
    #[serde(default)]
    pub record_raw: bool,
    /// What its own audio file holds: as heard (`true`: trim, polarity, mono, sync, effects,
    /// fader and pan baked in), or the clean input, its settings carried to the Editor beside
    /// the file (`false`).
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub bake: bool,
    /// Gain before its effects.
    #[serde(default)]
    pub trim_db: f32,
    /// Heard in headphones (the cue).
    #[serde(default)]
    pub cue: bool,
    /// The strip's colour in the mixer (0xRRGGBB).
    #[serde(default)]
    pub color: Option<u32>,
}

impl Bus {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            id: Id::new(),
            name: name.into(),
            volume_db: 0.0,
            muted: false,
            pan: 0.0,
            effects: Vec::new(),
            route: Route::Master,
            sends: Vec::new(),
            record: false,
            record_raw: false,
            bake: true,
            trim_db: 0.0,
            cue: false,
            color: None,
        }
    }
}

/// A mix: what the sends to it add up to, through its own effects and fader (headphones, a
/// Twitch VOD mix, a mix-minus for a remote guest, a music-free stream).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AudioMix {
    pub id: Id,
    pub name: String,
    #[serde(with = "db")]
    pub volume_db: f32,
    pub muted: bool,
    #[serde(default)]
    pub effects: Vec<Effect>,
    /// Also part of Program (an effects return), besides its own output.
    #[serde(default)]
    pub to_program: bool,
    /// Balance, −1 (left) .. 1 (right).
    #[serde(default)]
    pub pan: f32,
    /// Gain before its effects.
    #[serde(default)]
    pub trim_db: f32,
    /// Heard in headphones (to check what it sends out).
    #[serde(default)]
    pub cue: bool,
    /// Recorded to its own audio file (REC lit) in recordings.
    #[serde(default)]
    pub record: bool,
    /// Recorded to its own audio file (REC lit) in raw recordings.
    #[serde(default)]
    pub record_raw: bool,
    /// What its own audio file holds: as heard (`true`: trim, polarity, mono, sync, effects,
    /// fader and pan baked in), or the clean input, its settings carried to the Editor beside
    /// the file (`false`).
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub bake: bool,
    /// The strip's colour in the mixer (0xRRGGBB).
    #[serde(default)]
    pub color: Option<u32>,
    /// Also played on this output device (its id; "" the default), as it sounds after its
    /// fader: a second pair of headphones, a speaker in the room, an interface's outputs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
}

impl AudioMix {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            id: Id::new(),
            name: name.into(),
            volume_db: 0.0,
            muted: false,
            effects: Vec::new(),
            to_program: false,
            pan: 0.0,
            trim_db: 0.0,
            cue: false,
            record: false,
            record_raw: false,
            bake: true,
            color: None,
            device: None,
        }
    }
}

/// The master strip (Program).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Master {
    #[serde(with = "db")]
    pub volume_db: f32,
    pub muted: bool,
    #[serde(default)]
    pub effects: Vec<Effect>,
    /// Gain before its effects (drives the limiter).
    #[serde(default)]
    pub trim_db: f32,
    /// Heard in headphones: exactly what the stream carries.
    #[serde(default)]
    pub cue: bool,
    /// The strip's colour in the mixer (0xRRGGBB).
    #[serde(default)]
    pub color: Option<u32>,
}

impl Default for Master {
    fn default() -> Self {
        Self { volume_db: 0.0, muted: false, effects: Vec::new(), trim_db: 0.0, cue: false, color: None }
    }
}

/// The id that stands for the master strip (Program) where a strip id is expected.
pub const MASTER_ID: Id = Id(uuid::Uuid::nil());

/// A strip of the mixer, for commands that work on any of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MixerStrip {
    Track(Id),
    Bus(Id),
    Mix(Id),
    Master,
}

impl MixerStrip {
    /// The strip with this id in `workspace` (tracks, buses, mixes; [`MASTER_ID`]: the master).
    pub fn find(workspace: &Workspace, id: Id) -> Option<Self> {
        if id == MASTER_ID {
            Some(MixerStrip::Master)
        } else if workspace.track(id).is_some() {
            Some(MixerStrip::Track(id))
        } else if workspace.audio.bus(id).is_some() {
            Some(MixerStrip::Bus(id))
        } else if workspace.audio.mix(id).is_some() {
            Some(MixerStrip::Mix(id))
        } else {
            None
        }
    }

    pub fn id(self) -> Id {
        match self {
            MixerStrip::Track(i) | MixerStrip::Bus(i) | MixerStrip::Mix(i) => i,
            MixerStrip::Master => MASTER_ID,
        }
    }
}

/// The mixer beyond its tracks (docs/plans/audio-engine.md).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct AudioSetup {
    #[serde(default)]
    pub buses: Vec<Bus>,
    #[serde(default)]
    pub mixes: Vec<AudioMix>,
    #[serde(default)]
    pub master: Master,
}

impl AudioSetup {
    pub fn bus(&self, id: Id) -> Option<&Bus> {
        self.buses.iter().find(|b| b.id == id)
    }
    pub fn mix(&self, id: Id) -> Option<&AudioMix> {
        self.mixes.iter().find(|m| m.id == id)
    }
}

/// An audio or video processor in an effect chain. `kind` is the effect's id: Lightair's own
/// (`fx.*`, `studio.*`, `audio.*`, `lightair_*`) or an OBS filter id (`color_filter_v2`…).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Effect {
    pub id: Id,
    pub name: String,
    pub kind: String,
    pub enabled: bool,
    pub settings: serde_json::Value,
}

impl Effect {
    pub fn new(name: impl Into<String>, kind: impl Into<String>, settings: serde_json::Value) -> Self {
        Self { id: Id::new(), name: name.into(), kind: kind.into(), enabled: true, settings }
    }
}

mod db {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(v: &f32, s: S) -> Result<S::Ok, S::Error> {
        if v.is_finite() { s.serialize_f32(*v) } else { s.serialize_none() }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<f32, D::Error> {
        Ok(Option::<f32>::deserialize(d)?.unwrap_or(f32::NEG_INFINITY))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OutputSettings {
    pub recording: RecordingSettings,
    pub destinations: Vec<Destination>,
    /// Streaming video bitrate for destinations on Automatic (kbps).
    pub stream_bitrate_kbps: u32,
    #[serde(default)]
    pub clips: ClipSettings,
    /// When a stream drops: try again this many times, this many seconds apart (0: don't).
    #[serde(default)]
    pub reconnect: Reconnect,
    /// What the virtual camera shows.
    #[serde(default)]
    pub virtual_camera: VirtualCameraSettings,
    /// Each canvas's colour, by canvas, where it isn't the default ([`Workspace::canvas_colour`]).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub canvas_colours: BTreeMap<Id, CanvasColour>,
}

/// What the virtual camera shows: one scene or whatever is on air, from a canvas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct VirtualCameraSettings {
    /// The scene; `None` = the scene on air.
    pub scene: Option<Id>,
    /// The canvas; `None` = the primary canvas.
    pub canvas: Option<Id>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reconnect {
    pub retries: u32,
    pub delay_s: u32,
}

impl Default for Reconnect {
    fn default() -> Self {
        Self { retries: 20, delay_s: 2 }
    }
}

/// Which video encoder: the hardware ones are Apple's (VideoToolbox) on macOS, the graphics
/// card's on Windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VideoEncoder {
    /// H.264 on the Mac's media engine: works everywhere.
    #[default]
    H264,
    /// HEVC (H.265) on the media engine: smaller files; YouTube takes it live, most don't.
    Hevc,
    /// ProRes (422 unless the recording's flavour says otherwise): editing quality, large files,
    /// MOV only, no bitrate.
    ProRes,
    /// AV1: the graphics card's encoder where it has one (Windows: NVIDIA RTX 40, AMD RX 7000,
    /// Intel Arc and later), else SVT-AV1 in software. The smallest files; recordings only.
    Av1,
    /// H.264 in software, on the processor: Apple's encoder on macOS, Microsoft's on Windows.
    /// Saved as `"x264"` before 20 December 2026 (the choice was named for an encoder Lightair
    /// never ran); that still reads as this.
    #[serde(rename = "software", alias = "x264")]
    Software,
}

impl VideoEncoder {
    /// The software choice's old name.
    pub const X264: VideoEncoder = VideoEncoder::Software;

    pub fn label(self) -> &'static str {
        match self {
            VideoEncoder::H264 => "H.264",
            VideoEncoder::Hevc => "HEVC",
            VideoEncoder::ProRes => "ProRes",
            VideoEncoder::Av1 => "AV1",
            VideoEncoder::Software => "Software (H.264)",
        }
    }
}

/// How an encoder spends its bits (Advanced › Rate control).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RateControl {
    /// Constant bitrate: what live platforms expect.
    Cbr,
    /// Variable bitrate: the Bitrate is the average, rising for busy pictures up to `max_kbps`
    /// (`None`: one and a half times the average).
    Vbr {
        #[serde(default)]
        max_kbps: Option<u32>,
    },
    /// Constant quality: CQ 16 (best) to 36 (smallest); the bitrate follows the picture.
    Cqp { q: u8 },
}

impl RateControl {
    /// Constant quality's default CQ.
    pub const DEFAULT_CQ: u8 = 24;
    pub const CQ_RANGE: std::ops::RangeInclusive<u8> = 16..=36;

    pub fn label(self) -> &'static str {
        match self {
            RateControl::Cbr => "CBR",
            RateControl::Vbr { .. } => "VBR",
            RateControl::Cqp { .. } => "CQP",
        }
    }

    /// Constant quality as the encoders take it, 0.0 (smallest) to 1.0 (best): CQ 10 is 1.0
    /// and each step down a 45th (SVT-AV1's CRF scale, which the others follow).
    pub fn quality(self) -> Option<f32> {
        match self {
            RateControl::Cqp { q } => Some((1.0 - (f32::from(q) - 10.0) / 45.0).clamp(0.0, 1.0)),
            _ => None,
        }
    }
}

/// H.264's and HEVC's profile (Advanced › Profile).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoProfile {
    /// H.264.
    Baseline,
    /// H.264 and HEVC.
    Main,
    /// H.264.
    High,
    /// HEVC in 10 bits.
    Main10,
}

impl VideoProfile {
    pub fn label(self) -> &'static str {
        match self {
            VideoProfile::Baseline => "Baseline",
            VideoProfile::Main => "Main",
            VideoProfile::High => "High",
            VideoProfile::Main10 => "Main 10",
        }
    }
}

/// ProRes's flavour (a ProRes recording's Advanced › Flavour).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProResFlavour {
    Proxy,
    Lt,
    #[default]
    Standard,
    Hq,
    /// 4444: full colour, keeps alpha.
    P4444,
    P4444Xq,
}

impl ProResFlavour {
    pub const ALL: [ProResFlavour; 6] = [
        ProResFlavour::Proxy,
        ProResFlavour::Lt,
        ProResFlavour::Standard,
        ProResFlavour::Hq,
        ProResFlavour::P4444,
        ProResFlavour::P4444Xq,
    ];

    pub fn label(self) -> &'static str {
        match self {
            ProResFlavour::Proxy => "Proxy",
            ProResFlavour::Lt => "LT",
            ProResFlavour::Standard => "422",
            ProResFlavour::Hq => "422 HQ",
            ProResFlavour::P4444 => "4444",
            ProResFlavour::P4444Xq => "4444 XQ",
        }
    }

    /// Apple's target data rate at 1920×1080 and 29.97 fps, Mbps (the size scales with the
    /// pixels a second).
    pub fn mbps_1080p30(self) -> u32 {
        match self {
            ProResFlavour::Proxy => 45,
            ProResFlavour::Lt => 102,
            ProResFlavour::Standard => 147,
            ProResFlavour::Hq => 220,
            ProResFlavour::P4444 => 330,
            ProResFlavour::P4444Xq => 500,
        }
    }

    pub fn is_default(&self) -> bool {
        *self == ProResFlavour::Standard
    }
}

/// An encoder's Advanced settings (a destination's own quality, a recording); every one `None`:
/// the output's defaults (constant bitrate for a stream, variable for a recording; the
/// encoder's B-frames, profile and level).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct EncoderAdvanced {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate_control: Option<RateControl>,
    /// B-frames between references (0 turns them off).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bframes: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<VideoProfile>,
    /// Ten times the level (41 is 4.1).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub level: Option<u8>,
}

impl EncoderAdvanced {
    /// The levels offered, ten times each.
    pub const LEVELS: [u8; 10] = [31, 32, 40, 41, 42, 50, 51, 52, 60, 62];

    pub fn is_default(&self) -> bool {
        *self == EncoderAdvanced::default()
    }

    /// A level as people write it: 41 is "4.1".
    pub fn level_label(level: u8) -> String {
        format!("{}.{}", level / 10, level % 10)
    }
}

/// How a destination is encoded when not on Automatic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Encoding {
    pub encoder: VideoEncoder,
    pub bitrate_kbps: u32,
    /// Seconds between keyframes (platforms want 2).
    pub keyframe_s: u32,
    /// Output height; the width follows the canvas. `None`: the canvas's own size.
    pub height: Option<u32>,
    pub audio_kbps: u32,
    /// Encode every this many canvas frames: 1 sends all of them, 2 half (60 fps → 30 fps).
    #[serde(default = "one_divisor")]
    pub fps_divisor: u32,
    /// Rate control, B-frames, profile and level (all the defaults unless changed).
    #[serde(default, skip_serializing_if = "EncoderAdvanced::is_default")]
    pub advanced: EncoderAdvanced,
}

fn one_divisor() -> u32 {
    1
}

impl Default for Encoding {
    fn default() -> Self {
        Self {
            encoder: VideoEncoder::H264,
            bitrate_kbps: 6000,
            keyframe_s: 2,
            height: None,
            audio_kbps: 160,
            fps_divisor: 1,
            advanced: EncoderAdvanced::default(),
        }
    }
}

impl Encoding {
    /// The frame rates a canvas running at `fps` can send at, as divisors (1-4, none under 10
    /// frames a second), with the rate each gives.
    pub fn frame_rates(fps: f64) -> Vec<(u32, f64)> {
        (1..=4u32).map(|d| (d, fps / d as f64)).filter(|(d, rate)| *d == 1 || *rate >= 10.0).collect()
    }
}

impl Default for OutputSettings {
    fn default() -> Self {
        Self {
            recording: RecordingSettings::default(),
            destinations: Vec::new(),
            stream_bitrate_kbps: 6000,
            clips: ClipSettings::default(),
            reconnect: Reconnect::default(),
            virtual_camera: VirtualCameraSettings::default(),
            canvas_colours: BTreeMap::new(),
        }
    }
}

/// The replay buffer behind the Clip button: one buffer per canvas chosen.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClipSettings {
    pub enabled: bool,
    /// Seconds kept in the buffer (and saved per clip).
    pub seconds: u32,
    /// Canvas to clip; `None` = the primary canvas. Superseded by `canvases`, kept so older
    /// workspaces clip what they did.
    #[serde(alias = "format")]
    pub canvas: Option<Id>,
    /// The canvases kept in a buffer each, saved together by the Clip button. Empty: `canvas`, or
    /// else the primary canvas.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub canvases: Vec<Id>,
}

impl Default for ClipSettings {
    fn default() -> Self {
        Self { enabled: false, seconds: 60, canvas: None, canvases: Vec::new() }
    }
}

impl ClipSettings {
    /// The canvases with a replay buffer, in the workspace's order (at least one).
    pub fn targets(&self, workspace: &Workspace) -> Vec<Id> {
        let chosen: Vec<Id> = match (self.canvases.is_empty(), self.canvas) {
            (false, _) => self.canvases.clone(),
            (true, Some(f)) => vec![f],
            (true, None) => vec![workspace.primary_canvas().id],
        };
        let out: Vec<Id> = workspace.canvases.iter().map(|f| f.id).filter(|id| chosen.contains(id)).collect();
        if out.is_empty() { vec![workspace.primary_canvas().id] } else { out }
    }

    /// These settings with `canvas` kept in a buffer or not (never none at all).
    pub fn with_canvas(&self, workspace: &Workspace, canvas: Id, on: bool) -> ClipSettings {
        let mut canvases = self.targets(workspace);
        if on && !canvases.contains(&canvas) {
            canvases.push(canvas);
        } else if !on && canvases.len() > 1 {
            canvases.retain(|f| *f != canvas);
        }
        ClipSettings { canvases, canvas: None, ..self.clone() }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecordingSettings {
    /// Folder for recordings; `None` means the default (`~/Movies/Lightair` on macOS, the Videos
    /// folder's `Lightair` on Windows).
    pub folder: Option<std::path::PathBuf>,
    /// `mp4` (hybrid, crash-safe), `mkv` or `mov`.
    pub container: String,
    pub bitrate_kbps: u32,
    /// Canvas to record; `None` = the primary canvas. Superseded by `canvases`, kept so older
    /// workspaces record what they did.
    #[serde(default)]
    #[serde(alias = "format")]
    pub canvas: Option<Id>,
    /// The canvases recorded together, each to its own file. Empty: `canvas`, or else all.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[serde(alias = "formats")]
    pub canvases: Vec<Id>,
    #[serde(default)]
    pub encoder: VideoEncoder,
    /// Record HEVC and AV1 in 10 bits (HEVC Main 10): smoother gradients. Ignored by the others.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ten_bit: bool,
    /// Recorded height; the width follows the canvas. `None`: the canvas's own size.
    #[serde(default)]
    pub height: Option<u32>,
    #[serde(default = "default_record_audio")]
    pub audio_kbps: u32,
    /// Start a new file every this many minutes (`None`: one file).
    #[serde(default)]
    pub split_minutes: Option<u32>,
    /// Start a new file once the current one reaches this many gigabytes (`None`: no size limit).
    /// Alongside `split_minutes`: whichever comes first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub split_gb: Option<f32>,
    /// Record while live: a recording starts when the first stream goes live and stops when the
    /// last one ends (a recording started by hand is left running).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub record_while_live: bool,
    /// Warn when the recording's drive has less than this many minutes left at its bit rate.
    #[serde(default = "default_disk_warn_minutes")]
    pub disk_warn_minutes: u32,
    /// Stop a recording cleanly (file closed) while about 1 GB is still free.
    #[serde(default = "default_true")]
    pub stop_when_full: bool,
    /// From before the mixer's REC buttons decided it alone: kept so older workspaces read as
    /// they were written. Recordings don't read it (each strip whose REC is lit gets its file).
    #[serde(default)]
    pub multitrack: bool,
    /// What Record records: the show as it's on air (`false`), or a raw recording for the
    /// Editor (each screen and camera on its own, picture only; each strip whose raw REC is
    /// lit and the master as sound files; the pointer, clicks and keys).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub raw: bool,
    /// Record audio only (no video): the files of the strips whose REC is lit, and the master.
    #[serde(default)]
    pub audio_only: bool,
    #[serde(default)]
    #[serde(alias = "stem_format")]
    pub multitrack_format: MultitrackFormat,
    /// Mixes recorded as extra audio tracks in the video file (after the program; up to 5).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub file_mixes: Vec<Id>,
    /// Rate control, B-frames, profile and level (all the defaults unless changed).
    #[serde(default, skip_serializing_if = "EncoderAdvanced::is_default")]
    pub advanced: EncoderAdvanced,
    /// Milliseconds between keyframes (500 to 10,000); `None`: 2 s.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keyframe_ms: Option<u32>,
    /// ProRes's flavour (a ProRes recording only).
    #[serde(default, skip_serializing_if = "ProResFlavour::is_default")]
    pub prores: ProResFlavour,
    /// The recording's range; `None` follows its canvas's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range: Option<ColourRange>,
    /// An HDR canvas's recordings tone-mapped to an SDR Rec.709 copy instead of keeping HDR
    /// (Settings › Recording's Dynamic range, hdr.md).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub sdr_copy: bool,
}

/// The sample format of multitrack audio files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MultitrackFormat {
    /// 24-bit WAV: what editors and DAWs take everywhere.
    #[default]
    Pcm24,
    /// 32-bit float WAV: can't clip, for music.
    Float32,
}

fn default_disk_warn_minutes() -> u32 {
    15
}

fn default_true() -> bool {
    true
}

fn is_true(v: &bool) -> bool {
    *v
}

fn default_record_audio() -> u32 {
    192
}

impl Default for RecordingSettings {
    fn default() -> Self {
        Self {
            folder: None,
            container: "mp4".into(),
            bitrate_kbps: 12_000,
            canvas: None,
            canvases: Vec::new(),
            encoder: VideoEncoder::H264,
            ten_bit: false,
            height: None,
            audio_kbps: 192,
            split_minutes: None,
            split_gb: None,
            record_while_live: false,
            disk_warn_minutes: 15,
            stop_when_full: true,
            multitrack: false,
            raw: false,
            audio_only: false,
            multitrack_format: MultitrackFormat::Pcm24,
            file_mixes: Vec::new(),
            advanced: EncoderAdvanced::default(),
            keyframe_ms: None,
            prores: ProResFlavour::Standard,
            range: None,
            sdr_copy: false,
        }
    }
}

impl RecordingSettings {
    /// The canvases Record records, in the workspace's order (at least one). Until a choice is
    /// made, every canvas; an older workspace's single `canvas` stays its choice.
    pub fn targets(&self, workspace: &Workspace) -> Vec<Id> {
        let chosen: Vec<Id> = match (self.canvases.is_empty(), self.canvas) {
            (false, _) => self.canvases.clone(),
            (true, Some(f)) => vec![f],
            (true, None) => workspace.canvases.iter().map(|f| f.id).collect(),
        };
        let out: Vec<Id> = workspace.canvases.iter().map(|f| f.id).filter(|id| chosen.contains(id)).collect();
        if out.is_empty() { vec![workspace.primary_canvas().id] } else { out }
    }

    /// These settings with `canvas` recorded or not (never none at all).
    pub fn with_canvas(&self, workspace: &Workspace, canvas: Id, on: bool) -> RecordingSettings {
        let mut canvases = self.targets(workspace);
        if on && !canvases.contains(&canvas) {
            canvases.push(canvas);
        } else if !on && canvases.len() > 1 {
            canvases.retain(|f| *f != canvas);
        }
        RecordingSettings { canvases, canvas: None, ..self.clone() }
    }
}

/// A streaming destination. Custom RTMP(S) for now; platform sign-in arrives with M11.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Destination {
    pub id: Id,
    pub name: String,
    pub server: String,
    /// Included when going live.
    pub enabled: bool,
    /// Canvas to send (e.g. vertical for TikTok); `None` = the primary canvas.
    #[serde(default)]
    #[serde(alias = "format")]
    pub canvas: Option<Id>,
    /// Which platform it is ("youtube", "twitch", …, "custom"), for its badge and help.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    /// Its own encoding; `None`: Automatic (the shared bitrate, capped for the platform).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoding: Option<Encoding>,
    /// Its sound: a mix (a music-free one, say); `None`: the master.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_mix: Option<Id>,
    /// A second audio track for VODs and clips (Twitch's VOD track): a mix, such as the stream
    /// without copyrighted music; `None`: none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vod_mix: Option<Id>,
    /// The channel whose chat Lightair reads for it (a Twitch login, a YouTube handle or link, a
    /// CHZZK channel…); `None`: no chat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat: Option<String>,
    /// How the connection is run: adaptive bitrate, and the options after it.
    #[serde(default, skip_serializing_if = "StreamOptions::is_default")]
    pub options: StreamOptions,
}

/// How a destination's connection is run (as opposed to how it is encoded).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct StreamOptions {
    /// Lower the bitrate when the connection can't keep up and raise it again when it can
    /// (RTMP/RTMPS; the other protocols manage congestion themselves). Gives the destination
    /// an encoder of its own, since the encoder's bitrate is what changes.
    pub adaptive_bitrate: bool,
    /// When this connection drops: its own tries and delay; `None`: the workspace's
    /// (`OutputSettings::reconnect`).
    pub reconnect: Option<Reconnect>,
    /// Which network connection to send over, and which kind of address.
    pub network: NetworkOptions,
    /// Hold the stream back this long before it goes out; `None`: no delay.
    pub delay: Option<StreamDelay>,
    /// Where the stream key comes from: pasted (kept in the credential store), or fetched
    /// through the account signed in on the platform.
    pub account_key: AccountKey,
    /// Twitch's Enhanced Broadcasting: the stream sent as the several encodes Twitch plans for
    /// it, in one connection (and with Dual Format, the vertical canvas's too); `None`: one
    /// encode, as usual.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enhanced: Option<EnhancedBroadcasting>,
    /// A second server to switch to when this one stops (RTMP/RTMPS); `None`: no backup.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backup: Option<Backup>,
    /// An SRT destination that waits for a player to connect in, instead of connecting out
    /// (`srt://` servers); `None`: Lightair connects to the server (a caller).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub srt_listen: Option<SrtListen>,
}

/// A destination's backup stream (failover): a second connection kept ready beside the main
/// one. Its stream key is kept in the credential store like the main one's (none saved: the
/// main one's, which is what YouTube's backup address takes).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Backup {
    /// The backup's server address.
    pub server: String,
    /// How long the main stream may be down before the backup is used, seconds.
    pub after_s: u32,
    /// Go back to the main stream once it has been healthy for 30 seconds.
    pub go_back: bool,
}

impl Default for Backup {
    fn default() -> Self {
        Self { server: String::new(), after_s: 10, go_back: true }
    }
}

/// An SRT destination in listener mode: Lightair opens `port` and sends to the players that
/// connect in. The passphrase (optional) is kept in the credential store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SrtListen {
    pub port: u16,
    /// How long players hold frames before showing them, milliseconds.
    pub latency_ms: u32,
}

impl Default for SrtListen {
    fn default() -> Self {
        Self { port: 9000, latency_ms: 250 }
    }
}

/// Enhanced Broadcasting on a destination (Twitch): what to ask its configuration service for.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EnhancedBroadcasting {
    /// Dual Format: the vertical canvas sent too, for phones held upright; `None`: the
    /// destination's own canvas only.
    pub vertical_canvas: Option<Id>,
    /// The most upload to use, in kbps; `None`: the platform decides.
    pub max_bitrate_kbps: Option<u32>,
    /// The most video encodes to run; `None`: the platform decides.
    pub max_video_tracks: Option<u32>,
}

impl Default for StreamOptions {
    fn default() -> Self {
        Self {
            adaptive_bitrate: true,
            reconnect: None,
            network: NetworkOptions::default(),
            delay: None,
            account_key: AccountKey::default(),
            enhanced: None,
            backup: None,
            srt_listen: None,
        }
    }
}

/// Where a destination's stream key comes from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountKey {
    /// The key pasted for it (in the credential store).
    #[default]
    Pasted,
    /// The signed-in account's own key, fetched each time going live and never stored (Twitch's
    /// stream key; YouTube's reusable stream).
    Account,
    /// YouTube: a new broadcast each time going live, bound to the channel's stream, started and
    /// ended by YouTube as the video arrives and stops.
    NewBroadcast,
}

impl StreamOptions {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// Which way out a destination takes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NetworkOptions {
    /// The network interface to send over (its system name, "en0"), found again by name each time
    /// going live since addresses change; `None`: whichever the system picks.
    pub interface: Option<String>,
    pub ip_family: IpFamily,
    /// How its server's name is looked up; `Auto`: as the app is set.
    #[serde(skip_serializing_if = "Dns::is_auto")]
    pub dns: Dns,
}

/// Which kind of address a destination connects with.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IpFamily {
    /// Either, as the system prefers.
    #[default]
    Auto,
    V4,
    V6,
}

/// How a server's name is looked up: as the system does, or over encrypted DNS (DNS over
/// HTTPS) at a provider, which a network that blocks or rewrites a platform's name can't change.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Dns {
    /// As the app is set (for a destination); the system's (for the app).
    #[default]
    Auto,
    /// The system's lookup, as the computer is set up.
    System,
    Cloudflare,
    Google,
    Quad9,
    Mullvad,
    /// Another provider's DNS-over-HTTPS address (`https://…/dns-query`).
    Custom(String),
}

impl Dns {
    pub fn is_auto(&self) -> bool {
        *self == Dns::Auto
    }

    /// Its name, as a menu shows it.
    pub fn label(&self) -> &str {
        match self {
            Dns::Auto => "As in Settings",
            Dns::System => "System",
            Dns::Cloudflare => "Cloudflare",
            Dns::Google => "Google",
            Dns::Quad9 => "Quad9",
            Dns::Mullvad => "Mullvad",
            Dns::Custom(_) => "Custom",
        }
    }
}

/// A delay before a destination's stream goes out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamDelay {
    pub seconds: u32,
    /// After a dropped connection, carry on from where it stopped instead of skipping ahead.
    pub preserve_cutoff: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum TransitionKind {
    Cut,
    Fade,
    /// Matching objects glide from their old to their new layout; the rest fade.
    Move,
    /// The new scene pushes the old one out in `direction`.
    Slide,
    /// The new scene wipes across the old one in `direction`.
    Wipe,
    /// Fade through black.
    Dip,
    /// Plays the workspace's stinger video over the switch.
    Stinger,
    /// Plays a scene over the switch (an animated graphic, a branded wipe); the scenes swap
    /// underneath halfway.
    Scene,
    /// One of the shared catalogue's (the Editor's too: an iris, a page curl, a glitch…).
    Look(crate::TransitionLook),
}

impl TransitionKind {
    pub const ALL: [TransitionKind; 8] =
        [Self::Cut, Self::Fade, Self::Move, Self::Slide, Self::Wipe, Self::Dip, Self::Stinger, Self::Scene];

    pub fn label(self) -> &'static str {
        match self {
            Self::Cut => "Cut",
            Self::Fade => "Fade",
            Self::Move => "Move",
            Self::Slide => "Slide",
            Self::Wipe => "Wipe",
            Self::Dip => "Dip",
            Self::Stinger => "Stinger",
            Self::Scene => "Scene",
            Self::Look(l) => l.name(),
        }
    }

    /// The shared catalogue's transitions Live offers as well as its own eight.
    pub fn looks() -> impl Iterator<Item = TransitionKind> {
        crate::TransitionLook::ALL.into_iter().filter(|(_, l)| l.for_live()).map(|(_, l)| Self::Look(l))
    }

    /// Whether `direction` applies.
    pub fn directional(self) -> bool {
        matches!(self, Self::Slide | Self::Wipe)
    }
}

/// Read as written ("Fade", or `{"Look": "iris"}`); a kind this version doesn't know (a file
/// from a newer one) reads as a fade, so the file still opens.
impl<'de> Deserialize<'de> for TransitionKind {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let v = serde_json::Value::deserialize(d)?;
        Ok(match &v {
            serde_json::Value::String(_) => {
                Self::ALL.into_iter().find(|k| serde_json::to_value(k).ok().as_ref() == Some(&v)).unwrap_or(Self::Fade)
            }
            serde_json::Value::Object(m) => {
                m.get("Look").and_then(|l| serde_json::from_value(l.clone()).ok()).map(Self::Look).unwrap_or(Self::Fade)
            }
            _ => Self::Fade,
        })
    }
}

/// Which way a directional transition travels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    #[default]
    Left,
    Right,
    Up,
    Down,
}

impl Direction {
    pub fn next(self) -> Self {
        match self {
            Self::Left => Self::Up,
            Self::Up => Self::Right,
            Self::Right => Self::Down,
            Self::Down => Self::Left,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
            Self::Up => "up",
            Self::Down => "down",
        }
    }
}

/// The four quick transitions a new workspace has: Cut, Fade 0.3 s, Dip 0.7 s and Move 0.5 s.
pub fn default_quick_transitions() -> [TransitionSettings; 4] {
    let t = |kind, duration_ms| TransitionSettings { kind, duration_ms, direction: Direction::Left };
    [
        t(TransitionKind::Cut, 300),
        t(TransitionKind::Fade, 300),
        t(TransitionKind::Dip, 700),
        t(TransitionKind::Move, 500),
    ]
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct TransitionSettings {
    pub kind: TransitionKind,
    pub duration_ms: u32,
    #[serde(default)]
    pub direction: Direction,
}

impl Default for TransitionSettings {
    fn default() -> Self {
        Self { kind: TransitionKind::Move, duration_ms: 500, direction: Direction::Left }
    }
}
