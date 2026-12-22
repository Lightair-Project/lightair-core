//! The Editor's document (docs/plans/video-editor.md): a [`Project`] holds its media and its
//! canvases, each a named frame with a [`Sequence`] of its own (video and audio tracks, and
//! clips placed on them, drawing from the project's media). [`SeqRef`] and [`SeqMut`] are a
//! canvas's sequence with the project's media, what the renderer, the mix and the edits that
//! place media take. Times are milliseconds on the timeline unless a name says `in`/`out` (the
//! medium's own time).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use lightair_model::Id;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    Video,
    Audio,
    Image,
    /// A web composition: a folder with an HTML page whose time is set from outside
    /// ([`Media::composition`] holds its facts). Its picture comes from a [`crate::FrameSource`],
    /// else from its bake, else a placeholder card.
    Composition,
}

/// A web composition's facts, read by the desktop from its HTML and kept in the project, so a
/// reader without a browser (the phone) knows them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct CompositionInfo {
    /// The file to open, inside `Media::path` (a folder): usually "index.html".
    #[serde(default = "index_html")]
    pub index: String,
    /// Frames a second, exact: (numerator, denominator), (30000, 1001) for 29.97.
    #[serde(default = "thirty")]
    pub fps: (u32, u32),
    /// The variables it declares.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub variables: Vec<Variable>,
    /// Its own sound: `<audio>` and `<video>` elements with sound, mixed by Lightair (the page is
    /// muted).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub audio: Vec<InnerAudio>,
    /// A hash of the folder's files: which bake matches.
    #[serde(default)]
    pub hash: String,
    /// Its bakes: videos with alpha (for the phone, and when no browser is here), one for each
    /// set of values its clips draw it with, each with the key of what it was baked from.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bakes: Vec<Baked>,
}

fn index_html() -> String {
    "index.html".into()
}

fn thirty() -> (u32, u32) {
    (30, 1)
}

impl CompositionInfo {
    /// The key a bake made from these `values` carries: the composition's hash and a hash of the
    /// values (FNV-1a over their JSON, keys in order), so the same on every device.
    pub fn bake_key(&self, values: &BTreeMap<String, serde_json::Value>) -> String {
        let json = serde_json::to_string(values).unwrap_or_default();
        format!("{}-{:016x}", self.hash, fnv(json.as_bytes(), FNV))
    }

    /// Its bake's file when it was made from what it is now (its hash and `values`); a path
    /// that isn't absolute is inside `folder`. `None`: no bake, or a stale one.
    pub fn bake_for(&self, folder: &Path, values: &BTreeMap<String, serde_json::Value>) -> Option<PathBuf> {
        let key = self.bake_key(values);
        self.bakes.iter().find(|b| b.key == key).map(|b| folder.join(&b.path))
    }

    /// Keeps `bake`, in place of one with the same key; bakes of an older hash (the composition
    /// changed since) are dropped.
    pub fn keep_bake(&mut self, bake: Baked) {
        let prefix = format!("{}-", self.hash);
        self.bakes.retain(|b| b.key != bake.key && b.key.starts_with(&prefix));
        self.bakes.push(bake);
    }
}

/// A composition baked into a video with alpha.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Baked {
    /// The video (a path that isn't absolute is inside the composition's folder).
    pub path: PathBuf,
    /// [`CompositionInfo::bake_key`] of what it was baked from.
    pub key: String,
}

/// A sound inside a composition, placed in the composition's own time.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InnerAudio {
    /// The file (a path that isn't absolute is inside the composition's folder).
    pub path: PathBuf,
    /// Where it starts in the composition (seconds).
    #[serde(default)]
    pub start_s: f64,
    /// How long it plays in the composition (seconds); `None`: to its end (or the
    /// composition's, looped).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_s: Option<f64>,
    /// Where in the file it starts playing (seconds).
    #[serde(default)]
    pub media_start_s: f64,
    /// Its playback rate (its pitch kept).
    #[serde(default = "one_f64")]
    pub rate: f64,
    /// Its level (1: as recorded).
    #[serde(default = "one_f64")]
    pub volume: f64,
    /// Faded in from its start and out to its end (seconds).
    #[serde(default)]
    pub fade_in_s: f64,
    #[serde(default)]
    pub fade_out_s: f64,
    /// Played again from `media_start_s` each time it ends.
    #[serde(default)]
    pub looped: bool,
}

fn one_f64() -> f64 {
    1.0
}

/// A named value a project or a composition can be filled with.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Variable {
    pub name: String,
    /// What the panels call it (empty: its name).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
    pub kind: VariableKind,
    /// Its value where none is given.
    #[serde(default)]
    pub default: serde_json::Value,
    /// The values a choice offers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<String>,
}

/// What a [`Variable`] holds. A colour is "#RRGGBB" (or "#RRGGBBAA", or a number 0xRRGGBB); a
/// medium is a media id or a file's path; a toggle is true or false.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VariableKind {
    Text,
    Number,
    #[serde(alias = "color")]
    Colour,
    #[serde(alias = "image", alias = "video")]
    Media,
    #[serde(alias = "boolean", alias = "bool")]
    Toggle,
    #[serde(alias = "select")]
    Choice,
}

/// A file the sequence uses.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Media {
    pub id: Id,
    pub name: String,
    pub kind: MediaKind,
    /// The picture or sound (a take: its screen video).
    pub path: PathBuf,
    pub duration_ms: u64,
    pub width: u32,
    pub height: u32,
    /// Its own sound (videos), or the files that play with it (a studio_take's stems).
    #[serde(default)]
    pub audio: Vec<PathBuf>,
    /// A Studio studio_take's folder: drawn with its screen recording look.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[serde(alias = "take")]
    pub studio_take: Option<PathBuf>,
    /// The Library item it came from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<Id>,
    /// A studio_take's look (its `Edit`: zooms, pointer, backdrop), kept in the workspace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub look: Option<PathBuf>,
    /// Its words, when it's been transcribed (source time).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript: Option<crate::speech::Transcript>,
    /// The names of its audio tracks, when the file has several.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tracks: Vec<String>,
    /// A studio_take's own zooms (source time), drawn by its camera inside its look; `None`: its
    /// look's own. In a project they're moved onto the sequence's zoom track
    /// ([`Sequence::absorb_take_zooms`]), which zooms the whole canvas, and left empty here. (A take's
    /// screen with a `screen` has none here: they're on its clips.)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zooms: Option<Vec<crate::edit::Zoom>>,
    /// A take's screen as it was live and as it looks now: its picture is its own, placed as any
    /// other, its zooms on its clips. `None` with a `studio_take`: one from before those were kept,
    /// drawn across the frame with its look.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screen: Option<Box<crate::take_screen::TakeScreen>>,
    /// The bin (folder) it's in, in the media panel; `None`: the top.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bin: Option<String>,
    /// Its tags, for search.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// A web composition's facts (kind [`MediaKind::Composition`]; `path` is its folder).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub composition: Option<CompositionInfo>,
    /// Fields this version doesn't know (written by a newer one), kept as they are.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl Media {
    /// A file as a medium: what it holds, its size and length (from the media backend).
    pub fn from_file(path: &Path) -> Result<Media, crate::media::MediaError> {
        let c = crate::media::contents(path)?;
        let kind = if c.still {
            MediaKind::Image
        } else if c.video {
            MediaKind::Video
        } else {
            MediaKind::Audio
        };
        Ok(Media {
            id: Id::new(),
            name: path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default(),
            kind,
            path: path.to_path_buf(),
            duration_ms: c.duration_ms,
            width: c.width,
            height: c.height,
            audio: if c.audio && kind == MediaKind::Video { vec![path.to_path_buf()] } else { Vec::new() },
            studio_take: None,
            item: None,
            look: None,
            transcript: None,
            tracks: if c.audio {
                Some(crate::media::audio_tracks(path)).filter(|t| t.len() > 1).unwrap_or_default()
            } else {
                Vec::new()
            },
            zooms: None,
            screen: None,
            bin: None,
            tags: Vec::new(),
            composition: None,
            extra: Default::default(),
        })
    }

    /// A Studio studio_take as layers, as its scene was (its `scene.json`): each layer in drawing
    /// order where it was (cameras, pictures, video files, text, colours, the screen with its look);
    /// then each recorded mixer track's sound. A studio_take without a scene:
    /// its parts ([`Media::studio_take_parts`]), unplaced.
    pub fn studio_take_layout(folder: &Path) -> Vec<Part> {
        let mut out = Media::studio_take_layout_of(folder);
        for p in &mut out {
            p.take = Some(folder.to_path_buf());
            if let Some(m) = &mut p.media {
                m.set_raw_take(folder);
            }
        }
        out
    }

    fn studio_take_layout_of(folder: &Path) -> Vec<Part> {
        // a raw recording with its timeline: every object as it showed
        if let Some(timeline) = lightair_store::raw_timeline::Timeline::read(folder) {
            return crate::raw_layout::layout(folder, &timeline);
        }
        let parts = Media::studio_take_parts(folder);
        let Some(scene) = lightair_store::studio_take_scene::StudioTakeScene::read(folder) else {
            return parts.into_iter().map(|m| crate::raw_layout::old_screen(folder, m)).collect();
        };
        let studio_take: serde_json::Value = std::fs::read(folder.join("take.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let videos: Vec<&serde_json::Value> =
            studio_take["video"].as_array().map(|a| a.iter().collect()).unwrap_or_default();
        let screen = crate::export::studio_take_screen(&videos);
        let (canvas_w, canvas_h) = (scene.canvas.0.max(1) as f32, scene.canvas.1.max(1) as f32);
        let mut out = Vec::new();
        // the screen's layer in the scene: what was drawn before it stays behind it
        let screen_layer = screen.and_then(|screen| {
            scene.objects.iter().position(|l| {
                matches!(&l.what, lightair_store::studio_take_scene::What::Recorded { source: input } if screen["input"].as_str() == Some(&input.to_string()))
            })
        });
        let mut screen_part = None;
        if screen.is_some()
            && let Some(main) = parts.first()
        {
            // named as its layer was in the scene, and where that was
            let layer = screen_layer.map(|i| &scene.objects[i]);
            screen_part = Some(Part {
                name: layer.map_or_else(|| "Screen".into(), |l| l.name.clone()),
                place: layer.map(|l| Placement {
                    x: l.x,
                    y: l.y,
                    w: l.w,
                    h: l.h,
                    rotation: l.rotation,
                    opacity: l.opacity,
                    canvas: scene.canvas,
                }),
                ..crate::raw_layout::old_screen(folder, main.clone())
            });
        }
        // a screen with no layer of its own goes at the back
        if screen_layer.is_none() {
            out.extend(screen_part.take());
        }
        for (i, layer) in scene.objects.iter().enumerate() {
            // the screen, with its look, where its layer was
            if Some(i) == screen_layer {
                out.extend(screen_part.take());
            }
            use lightair_store::studio_take_scene::What;
            let place = Some(Placement {
                x: layer.x,
                y: layer.y,
                w: layer.w,
                h: layer.h,
                rotation: layer.rotation,
                opacity: layer.opacity,
                canvas: scene.canvas,
            });
            let part = match &layer.what {
                What::Recorded { source: input } => {
                    let Some(v) = videos.iter().find(|v| v["input"].as_str() == Some(&input.to_string())) else {
                        continue;
                    };
                    if screen.is_some_and(|s| std::ptr::eq(s, *v)) {
                        continue;
                    }
                    let Some(file) = v["file"].as_str() else { continue };
                    let Ok(mut m) = Media::from_file(&folder.join(file)) else { continue };
                    m.name = layer.name.clone();
                    Part { name: layer.name.clone(), media: Some(m), place, ..Part::default() }
                }
                What::Image { file } => {
                    let Ok(mut m) = Media::from_file(&folder.join(file)) else { continue };
                    m.name = layer.name.clone();
                    Part { name: layer.name.clone(), media: Some(m), place, ..Part::default() }
                }
                What::Video { path } => {
                    let Ok(mut m) = Media::from_file(path) else { continue };
                    m.name = layer.name.clone();
                    Part { name: layer.name.clone(), media: Some(m), place, ..Part::default() }
                }
                What::Text { text, size, color, bold } => Part {
                    name: layer.name.clone(),
                    media: None,
                    content: Some(Content::Text(TextStyle {
                        text: text.clone(),
                        size: *size,
                        color: *color,
                        bold: *bold,
                        align: 0,
                        background: None,
                        outline: None,
                        width: (layer.w * canvas_w).max(*size),
                        font: None,
                    })),
                    place,
                    ..Part::default()
                },
                What::Colour { color, alpha } => Part {
                    name: layer.name.clone(),
                    media: None,
                    content: Some(Content::Shape(ShapeStyle {
                        shape: ShapeKind::Rectangle,
                        width: layer.w * canvas_w,
                        height: layer.h * canvas_h,
                        fill: Some((*color, *alpha)),
                        stroke: None,
                        radius: 0.0,
                    })),
                    place,
                    ..Part::default()
                },
                What::StyledText { settings } => Part {
                    name: layer.name.clone(),
                    content: Some(Content::Text(TextStyle::of_live_text(settings))),
                    place,
                    ..Part::default()
                },
                What::Other { .. } | What::Widget { .. } => continue,
            };
            out.push(part);
        }
        // the sounds
        out.extend(parts.into_iter().filter(|m| m.kind == MediaKind::Audio).map(Part::of));
        out
    }

    /// A Studio studio_take as the media it's made of: its main picture (the screen, else the first
    /// video) drawn with its look and silent, its other pictures (the camera beside a screen)
    /// as plain videos, and each recorded mixer track's sound as a medium of its own. The main
    /// picture first.
    pub fn studio_take_parts(folder: &Path) -> Vec<Media> {
        let studio_take: serde_json::Value = std::fs::read(folder.join("take.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        // (a raw recording with no screen or camera has no main picture: its sounds still play)
        let (main, stems) = match Media::from_studio_take(folder) {
            Some(mut main) => {
                let stems = std::mem::take(&mut main.audio);
                (Some(main), stems)
            }
            None if studio_take.is_object() => (
                None,
                studio_take["audio"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|f| Some(folder.join(f.as_str()?)))
                    .collect(),
            ),
            None => return Vec::new(),
        };
        let mut out: Vec<Media> = main.iter().cloned().collect();
        for v in studio_take["video"].as_array().into_iter().flatten() {
            let Some(file) = v["file"].as_str().map(|f| folder.join(f)) else { continue };
            if main.as_ref().is_some_and(|m| file == m.path) {
                continue;
            }
            if let Ok(mut m) = Media::from_file(&file) {
                m.name = v["name"].as_str().unwrap_or("Camera").to_string();
                out.push(m);
            }
        }
        // a guest's sound as heard on the call, when their own voice is in the take: kept aside
        let aside = crate::guests::call_sounds_aside(folder, &studio_take);
        for stem in stems.into_iter().filter(|s| !aside.contains(s)) {
            if let Ok(mut m) = Media::from_file(&stem) {
                m.name = crate::export::studio_take_track_name(&studio_take, &stem);
                out.push(m);
            }
        }
        out
    }

    /// A raw recording's bus, mix and master sound files, as media to keep in a project without
    /// placing them (its tracks' files already make that sound): to use one, drag it in.
    pub fn raw_extras(folder: &Path) -> Vec<Media> {
        let take: serde_json::Value = std::fs::read(folder.join("take.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        // (and a guest's sound as heard on the call, when their own voice is in the take)
        let calls = crate::guests::call_sounds_aside(folder, &take)
            .into_iter()
            .map(|f| (f.clone(), format!("{} (on the call)", crate::export::studio_take_track_name(&take, &f))));
        // (and a guest's picture as it was on air, when their own recording is in the take)
        let live = crate::raw_layout::guest_pictures_aside(folder, &take);
        crate::export::raw_extra_sounds(&take, folder)
            .into_iter()
            .chain(calls)
            .chain(live)
            .filter_map(|(file, name)| {
                let mut m = Media::from_file(&file).ok()?;
                m.name = name;
                Some(m)
            })
            .collect()
    }

    /// A Studio studio_take folder as a medium: its screen, drawn with its look, and its stems.
    pub fn from_studio_take(folder: &Path) -> Option<Media> {
        let source = crate::export::Source::of_studio_take(folder)?;
        let c = crate::media::contents(&source.video).ok()?;
        Some(Media {
            id: Id::new(),
            name: folder.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default(),
            kind: MediaKind::Video,
            path: source.video,
            duration_ms: c.duration_ms,
            width: c.width,
            height: c.height,
            audio: source.audio,
            studio_take: Some(folder.to_path_buf()),
            item: None,
            look: None,
            transcript: None,
            tracks: Vec::new(),
            zooms: None,
            screen: None,
            bin: None,
            tags: Vec::new(),
            composition: None,
            extra: Default::default(),
        })
    }
}

/// Where a picture sits: its centre's offset from the frame's centre (result pixels), its scale
/// (1: as large as fits the frame), its turn (degrees) and opacity.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Transform {
    pub x: f32,
    pub y: f32,
    pub scale: f32,
    pub rotation: f32,
    pub opacity: f32,
}

impl Default for Transform {
    fn default() -> Self {
        Transform { x: 0.0, y: 0.0, scale: 1.0, rotation: 0.0, opacity: 1.0 }
    }
}

/// What a generated clip draws (no file behind it).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Content {
    Text(TextStyle),
    Shape(ShapeStyle),
}

/// A text clip's words and look. Sizes are result pixels (at the sequence's size).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TextStyle {
    pub text: String,
    pub size: f32,
    /// 0xRRGGBB.
    pub color: u32,
    pub bold: bool,
    /// 0 left, 1 centre, 2 right.
    pub align: u8,
    /// A box behind the words (0xRRGGBB, and its opacity).
    #[serde(default)]
    pub background: Option<(u32, f32)>,
    /// An outline around the letters.
    #[serde(default)]
    pub outline: Option<u32>,
    /// The widest a line goes before wrapping (result pixels).
    pub width: f32,
    /// The font, by name (docs/plans/fonts.md): none is the renderer's sans-serif (Inter where
    /// the caller gave it the bundled fonts). `bold` makes it at least semibold.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub font: Option<lightair_fonts::FontRef>,
}

impl TextStyle {
    pub fn title(text: &str) -> TextStyle {
        TextStyle {
            text: text.into(),
            size: 96.0,
            color: 0xFFFFFF,
            bold: true,
            align: 1,
            background: None,
            outline: None,
            width: 1600.0,
            font: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShapeKind {
    Rectangle,
    Ellipse,
    Arrow,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ShapeStyle {
    pub shape: ShapeKind,
    pub width: f32,
    pub height: f32,
    /// 0xRRGGBB, and an opacity; `None`: not filled.
    pub fill: Option<(u32, f32)>,
    /// Line colour and width.
    pub stroke: Option<(u32, f32)>,
    /// Corner radius (rectangles).
    pub radius: f32,
}

/// How a clip arrives from the clip before it on its track: the one set of transitions Live's
/// scene changes and the Editor's cuts share (`crate::transitions` draws them; the list is the
/// model's, so Live's scene changes can name one too).
pub use lightair_model::TransitionLook as TransitionKind;

#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct Transition {
    pub kind: TransitionKind,
    pub duration_ms: u64,
    /// Where it sits over the cut.
    #[serde(default, skip_serializing_if = "is_default")]
    pub align: TransitionAlign,
    /// How it moves through its length.
    #[serde(default, skip_serializing_if = "is_default")]
    pub ease: TransitionEase,
    /// The colour a dip goes through (0xRRGGBB; `None`: the kind's own).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub colour: Option<u32>,
    /// What the sound does across it. Saved unless it does nothing; a transition saved without
    /// it does nothing to the sound (one saved before cross-fading came in keeps its sound as it
    /// was), while a new one cross-fades ([`TransitionSound::default`]).
    #[serde(default = "TransitionSound::none", skip_serializing_if = "TransitionSound::is_none")]
    pub sound: TransitionSound,
    /// A medium it plays or reads (a stinger's video, a luma matte, a composition).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Id>,
    /// Where the medium it plays hides the cut (ms into it; 0: its middle): a stinger's, a
    /// scene's or a composition's.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cut_ms: u64,
    /// Which way a wipe goes (`None`: to the right).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<lightair_model::Direction>,
    /// A luma matte's edge, a fraction of the brightness range (`None`: 0.1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub soft: Option<f32>,
}

/// Where a transition sits over its cut.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransitionAlign {
    /// Half before the cut, half after.
    #[default]
    Centred,
    /// Ending at the cut.
    Before,
    /// Starting at the cut.
    After,
}

/// How a transition moves through its length.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransitionEase {
    /// Each kind's own.
    #[default]
    Auto,
    Linear,
    In,
    Out,
    InOut,
    /// A curve bent as a volume key's segment is (-1..1, [`bend_curve`]).
    Bend(f32),
}

impl TransitionEase {
    /// `p` (0..1) through the ease; `None` for [`TransitionEase::Auto`] (the kind's own).
    pub fn apply(self, p: f32) -> Option<f32> {
        let p = p.clamp(0.0, 1.0);
        Some(match self {
            TransitionEase::Auto => return None,
            TransitionEase::Linear => p,
            TransitionEase::In => p * p * p,
            TransitionEase::Out => 1.0 - (1.0 - p).powi(3),
            TransitionEase::InOut => p * p * (3.0 - 2.0 * p),
            TransitionEase::Bend(b) => bend_curve(p, b),
        })
    }
}

/// What the sound does across a transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransitionSound {
    /// The sounds either side cross-fade over the transition's length (off when it isn't
    /// saved, so a project from before keeps its sound).
    #[serde(default)]
    pub crossfade: bool,
    /// The next clip's sound leads the picture (a J cut, negative) or the clip before's sound
    /// runs on past it (an L cut, positive), in ms.
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub offset_ms: i64,
    /// A sound played over it, centred on it (a medium of the project).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub whoosh: Option<Id>,
}

/// A new transition's sound: the two sides cross-fade.
impl Default for TransitionSound {
    fn default() -> Self {
        TransitionSound { crossfade: true, offset_ms: 0, whoosh: None }
    }
}

impl TransitionSound {
    /// Nothing done to the sound: what a transition saved without its sound has.
    pub fn none() -> Self {
        TransitionSound { crossfade: false, offset_ms: 0, whoosh: None }
    }

    fn is_none(&self) -> bool {
        *self == TransitionSound::none()
    }
}

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}

fn is_default<T: Default + PartialEq>(v: &T) -> bool {
    *v == T::default()
}

impl Transition {
    pub fn new(kind: TransitionKind, duration_ms: u64) -> Transition {
        Transition { kind, duration_ms, ..Transition::default() }
    }

    /// The stretch it plays over around a cut at `cut` (timeline ms).
    pub fn window(&self, cut: u64) -> (u64, u64) {
        let d = self.duration_ms;
        match self.align {
            TransitionAlign::Centred => (cut.saturating_sub(d / 2), cut + d - d / 2),
            TransitionAlign::Before => (cut.saturating_sub(d), cut),
            TransitionAlign::After => (cut, cut + d),
        }
    }

    /// The longest it can be between clips `before` and `after` long (ms): never past either's
    /// end.
    pub fn longest(&self, before: u64, after: u64) -> u64 {
        match self.align {
            TransitionAlign::Centred => 2 * before.min(after),
            TransitionAlign::Before => before,
            TransitionAlign::After => after,
        }
        .max(100)
    }
}

/// Colour and look adjustments; zero (and 1 for contrast and saturation) is none.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Filter {
    /// -1..1
    pub brightness: f32,
    /// 0..2
    pub contrast: f32,
    /// 0..2 (0: grey)
    pub saturation: f32,
    /// -1 cool .. 1 warm
    pub temperature: f32,
    /// 0..1
    pub vignette: f32,
    /// 0..1
    pub blur: f32,
}

impl Default for Filter {
    fn default() -> Self {
        Filter { brightness: 0.0, contrast: 1.0, saturation: 1.0, temperature: 0.0, vignette: 0.0, blur: 0.0 }
    }
}

impl Filter {
    /// Lightair's looks, by name.
    pub const PRESETS: &[(&str, Filter)] = &[
        (
            "None",
            Filter { brightness: 0.0, contrast: 1.0, saturation: 1.0, temperature: 0.0, vignette: 0.0, blur: 0.0 },
        ),
        (
            "Vivid",
            Filter { brightness: 0.02, contrast: 1.12, saturation: 1.35, temperature: 0.0, vignette: 0.0, blur: 0.0 },
        ),
        (
            "Warm",
            Filter { brightness: 0.02, contrast: 1.05, saturation: 1.08, temperature: 0.45, vignette: 0.15, blur: 0.0 },
        ),
        (
            "Cool",
            Filter { brightness: 0.0, contrast: 1.05, saturation: 0.95, temperature: -0.45, vignette: 0.0, blur: 0.0 },
        ),
        (
            "Mono",
            Filter { brightness: 0.0, contrast: 1.15, saturation: 0.0, temperature: 0.0, vignette: 0.2, blur: 0.0 },
        ),
        (
            "Faded",
            Filter { brightness: 0.06, contrast: 0.82, saturation: 0.75, temperature: 0.1, vignette: 0.0, blur: 0.0 },
        ),
        (
            "Cinematic",
            Filter {
                brightness: -0.03,
                contrast: 1.2,
                saturation: 0.85,
                temperature: -0.15,
                vignette: 0.35,
                blur: 0.0,
            },
        ),
    ];

    pub fn is_none(&self) -> bool {
        *self == Filter::default()
    }

    /// This filter, then `next` (a track's after a clip's own): brightness, warmth, vignette and
    /// blur add up, contrast and saturation multiply.
    pub fn then(&self, next: &Filter) -> Filter {
        Filter {
            brightness: (self.brightness + next.brightness).clamp(-1.0, 1.0),
            contrast: self.contrast * next.contrast,
            saturation: self.saturation * next.saturation,
            temperature: (self.temperature + next.temperature).clamp(-1.0, 1.0),
            vignette: (self.vignette + next.vignette).min(1.0),
            blur: (self.blur + next.blur).min(1.0),
        }
    }
}

/// The transform at a moment of a clip (from its start, timeline time).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Keyframe {
    pub at_ms: u64,
    pub transform: Transform,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Clip {
    pub id: Id,
    pub media: Id,
    /// Where it starts on the timeline.
    pub start_ms: u64,
    /// The piece of the medium it plays.
    pub in_ms: u64,
    pub out_ms: u64,
    pub speed: f32,
    /// 1: as recorded.
    pub volume: f32,
    pub muted: bool,
    #[serde(default)]
    pub transform: Transform,
    /// Generated content (text, a shape); `media` is unused then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<Content>,
    /// How it arrives from the clip just before it on its track.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transition: Option<Transition>,
    #[serde(default, skip_serializing_if = "Filter::is_none")]
    pub filter: Filter,
    /// The transform over time, when it moves (in time order). The older kind: keys per
    /// property are in `anim`, which these become when one is set.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keyframes: Vec<Keyframe>,
    /// Keys per property (transform, filter, crop, effect settings).
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub anim: crate::keys::Anim,
    /// Its sound faded in from silence and out to it (timeline ms).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub fade_in_ms: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub fade_out_ms: u64,
    /// The volume over time, when it changes (in time order; `volume` otherwise).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volume_keys: Vec<VolumeKey>,
    /// A voice cleaned up (noise, harshness, level) before it's mixed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice: Option<VoiceClean>,
    /// Its sound turned down while the other (unducked) clips sound: music under voices.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub duck: bool,
    /// Areas of its picture hidden (pixelated): fractions of the picture (x, y, w, h).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hidden: Vec<(f32, f32, f32, f32)>,
    /// Effects from the effect catalog ("fx.vhs", …), run in order on its picture.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub effects: Vec<ClipEffect>,
    /// Its picture cut in from each side (fractions: left, top, right, bottom).
    #[serde(default, skip_serializing_if = "is_uncropped")]
    pub crop: (f32, f32, f32, f32),
    /// Its picture mirrored left↔right, top↔bottom.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub flip_h: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub flip_v: bool,
    /// Its picture's corners rounded (after the crop, before it's moved or turned): a fraction
    /// of the cropped picture's short side, 0 square to 0.5 (a circle on a square crop, a pill
    /// on a long one). A camera bubble.
    #[serde(default, skip_serializing_if = "is_zero_f32")]
    pub radius: f32,
    /// A ring around its picture's (rounded) edge: colour (0xRRGGBB) and width in the
    /// sequence's pixels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub border: Option<(u32, f32)>,
    /// Which of its file's audio tracks it plays (`None`: the first, or every one for a video
    /// clip whose sound isn't apart).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream: Option<u32>,
    /// Clips that go together (a studio_take's parts, a video and its detached sound): picked,
    /// moved and deleted as one while linkage is on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<Id>,
    /// Its animations: coming in, going out, or a combo across it.
    #[serde(default, skip_serializing_if = "crate::motion::Motions::is_none")]
    pub motion: crate::motion::Motions,
    /// Effects on its sound from the audio engine's catalog ("audio.eq", "audio.compressor",
    /// …; [`crate::sound::SOUND_EFFECTS`]), run in order after its voice clean-up, before its
    /// track's. Made offline, as voice clean-up is.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub audio_effects: Vec<ClipEffect>,
    /// How its picture mixes with what's under it.
    #[serde(default, skip_serializing_if = "BlendMode::is_normal")]
    pub blend: BlendMode,
    /// A key making part of its picture see-through (a green screen, black).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<Keyer>,
    /// Shapes showing only part of its picture, in order (each joining the ones before).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub masks: Vec<Mask>,
    /// A compound clip: it plays that compound's sequence (the project's `compounds`), picture
    /// and sound, as a medium (`media` unused; `in_ms`/`out_ms` its stretch of the compound).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compound: Option<Id>,
    /// It covers a raw take's privacy cut ([`crate::covers`]): drawn over solid black.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover: Option<crate::covers::Cover>,
    /// What of a raw take's privacy cuts the person took the cover off, in its own time
    /// ([`crate::covers`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub uncovered: Vec<(u64, u64)>,
    /// Its picture tilted in 3D, with perspective (degrees): around the horizontal axis
    /// (positive: the bottom recedes), then the vertical (positive: the left side recedes); with
    /// `rotation` the turn in the picture's plane. Keyable: `tilt.x`, `tilt.y`.
    #[serde(default, skip_serializing_if = "is_untilted")]
    pub tilt: (f32, f32),
    /// An adjustment layer: no picture of its own; its filter, effects, masks, blend mode and
    /// opacity apply to everything under it (the tracks below, as drawn so far).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub adjustment: bool,
    /// Its colour grade: wheels (lift, gamma, gain), then curves; after its filter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grade: Option<crate::grade::Grade>,
    /// A multicam cut: the multicam it plays and its active angle (`media` is that angle's
    /// medium; `in_ms`/`out_ms` are the multicam's time).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub angle: Option<crate::multicam::AngleRef>,
    /// Its picture shown in a drawn frame (a phone, a laptop, a browser window): the picture
    /// becomes the frame's screen and the framed whole moves, scales, turns and animates as the
    /// clip ([`crate::frames`]). Its `radius` and `border` are then not drawn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame: Option<Frame>,
    /// A composition clip's own values for its composition's variables (over the project's,
    /// over the composition's defaults). Strings may hold `{{ name }}`, filled from the project.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub values: BTreeMap<String, serde_json::Value>,
    /// Its properties bound to project variables: property path → variable name. Paths: `text`
    /// (words), `text.color`, `text.size`, `shape.fill`, `media` (a media id or a file's path),
    /// `x`, `y`, `scale`, `rotation`, `opacity`, `fx.<effect id>.<setting>`, `values.<name>` (a
    /// composition clip's variable). Filled by [`Project::resolved`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub bind: BTreeMap<String, String>,
    /// A caption's words (start, end) in ms from the clip's start, one for each word of its text:
    /// when the highlight reaches each (docs/plans/word-captions.md).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub words: Vec<(i32, i32)>,
    /// How the word being said is drawn (a caption with `words`).
    #[serde(default, skip_serializing_if = "crate::highlight::is_off")]
    pub highlight: crate::highlight::WordHighlight,
    /// Camera shake taken out (a video clip): its settings, and the stretch studied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stabilise: Option<crate::stabilise::Stabilise>,
    /// Its frame follows its subject (a canvas copied to another shape, docs/plans/auto-reframe.md):
    /// the picture, filling the frame, moves under it so the subject stays in view.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reframe: Option<crate::reframe::Reframe>,
    /// What it is in a take: its camera or its screen (the layouts track arranges them; the
    /// camera never zooms with the zoom track). A studio_take's screen is its screen unsaid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<TakeRole>,
    /// The camera's background blurred or removed (a take's camera: what the Studio's camera
    /// effect had when the take stopped; the file itself is as recorded).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background: Option<CamBackground>,
    /// Markers on this clip (at times of its medium: they go with it when it moves, trims,
    /// splits or is copied).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub markers: Vec<ClipMarker>,
    /// A take's screen: its zooms (its medium's time, in order), which move only the picture inside
    /// its box ([`crate::screen_zoom`]); and the stretches where the person deleted or moved one
    /// its look had made, so making them again leaves those alone.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub zooms: Vec<crate::edit::Zoom>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub zooms_gone: Vec<(u64, u64)>,
    /// The object it was in a raw take's show.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub object: Option<Id>,
    /// A take's camera: what shrinks with it and towards where, while a screen that names it is
    /// zoomed in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shrinks: Option<Box<lightair_store::raw_timeline::Shrinks>>,
    /// A raw recording's scene, or its sound under them ([`crate::scene_clips`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scene: Option<Box<crate::scene_clips::OfScene>>,
    /// What it was in its scene, for a Move to the next.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub was: Option<Box<crate::scene_clips::WasObject>>,
    /// Fields this version doesn't know (written by a newer one), kept as they are.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// A take camera's background effect ([`Clip::background`]): the Studio's own settings
/// ([`crate::cam_background::Look`], as the camera's effect had them when the take stopped), and
/// the stretch of its file studied for where the person is.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CamBackground {
    pub look: crate::cam_background::Look,
    /// The stretch of the camera's file studied (source ms, from and to), once it has been: its
    /// mattes are in the cache ([`crate::matte::file_for`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub analysed: Option<(u64, u64)>,
}

impl CamBackground {
    /// The effect a take's `take.json` camera entry kept (`"background"`: the Studio's
    /// [`crate::cam_background::Look`]), when it does something.
    pub fn of_take(entry: &serde_json::Value) -> Option<CamBackground> {
        serde_json::from_value::<crate::cam_background::Look>(entry.get("background")?.clone())
            .ok()
            .filter(|l| l.on())
            .map(|look| CamBackground { look, analysed: None })
    }
}

/// What a clip is in a take ([`Clip::role`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TakeRole {
    Screen,
    Camera,
}

/// A drawn frame around a clip's picture: a device or a window, for product demos. Drawn by
/// Lightair's renderer at any size ([`crate::frames`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Frame {
    pub kind: FrameKind,
    /// A device's body (0xRRGGBB): one of [`Frame::FINISHES`] or the person's own.
    #[serde(default = "Frame::default_colour")]
    pub colour: u32,
    #[serde(default)]
    pub shadow: FrameShadow,
    /// A window drawn dark rather than light.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dark: bool,
    /// The browser window's address bar (empty: a blank bar).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub address: String,
}

impl Frame {
    /// A device's finishes: name, colour.
    pub const FINISHES: &[(&str, u32)] =
        &[("Black", 0x1C1C1E), ("Silver", 0xC9CBCF), ("White", 0xF2F2F4), ("Blue", 0x2E4A62)];

    fn default_colour() -> u32 {
        0x1C1C1E
    }

    /// `kind` in black (light, for a window), with a soft shadow.
    pub fn new(kind: FrameKind) -> Frame {
        Frame { kind, colour: Self::default_colour(), shadow: FrameShadow::Soft, dark: false, address: String::new() }
    }
}

/// What a frame is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FrameKind {
    /// A phone with a pill cut-out at the top of its screen (portrait or landscape, as the
    /// picture is).
    Phone,
    /// The same phone, its screen plain.
    PhonePlain,
    /// A tablet (4:3), portrait or landscape.
    Tablet,
    /// A laptop (16:10), its base below.
    Laptop,
    /// A desktop monitor (16:9) on a stand.
    Monitor,
    /// A browser window: a title bar with three dots and an address bar, the picture's shape.
    Browser,
    /// An app window: a title bar with three dots, the picture's shape.
    Window,
    /// A watch (about 1:1.2), a crown at its side.
    Watch,
}

impl FrameKind {
    /// Every frame, in the picker's order, with its name.
    pub const ALL: &[(&str, FrameKind)] = &[
        ("Phone", FrameKind::Phone),
        ("Phone, no cut-out", FrameKind::PhonePlain),
        ("Tablet", FrameKind::Tablet),
        ("Laptop", FrameKind::Laptop),
        ("Desktop monitor", FrameKind::Monitor),
        ("Watch", FrameKind::Watch),
        ("Browser window", FrameKind::Browser),
        ("App window", FrameKind::Window),
    ];

    pub fn name(self) -> &'static str {
        Self::ALL.iter().find(|(_, k)| *k == self).map_or("Frame", |(n, _)| n)
    }

    /// A window (light or dark, the picture's shape) rather than a device (a finish, a fixed
    /// screen shape).
    pub fn is_window(self) -> bool {
        matches!(self, FrameKind::Browser | FrameKind::Window)
    }
}

/// A frame's shadow under it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FrameShadow {
    Off,
    #[default]
    Soft,
    Strong,
}

fn is_untilted(t: &(f32, f32)) -> bool {
    *t == (0.0, 0.0)
}

fn is_uncropped(c: &(f32, f32, f32, f32)) -> bool {
    *c == (0.0, 0.0, 0.0, 0.0)
}

/// An effect on a clip's picture: the catalog's kind and its settings (by uniform name).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClipEffect {
    /// Its keys are named for it (`fx.<id>.<setting>`), so they stay with it wherever it moves.
    #[serde(default = "Id::new")]
    pub id: Id,
    pub kind: String,
    #[serde(default)]
    pub settings: serde_json::Map<String, serde_json::Value>,
    #[serde(default = "yes")]
    pub on: bool,
}

impl ClipEffect {
    pub fn new(kind: impl Into<String>, settings: serde_json::Map<String, serde_json::Value>) -> ClipEffect {
        ClipEffect { id: Id::new(), kind: kind.into(), settings, on: true }
    }
}

/// How a picture mixes with what's under it (the usual separable modes; "normal" lays it over).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlendMode {
    #[default]
    Normal,
    Multiply,
    Screen,
    Overlay,
    Darken,
    Lighten,
    ColorDodge,
    ColorBurn,
    HardLight,
    SoftLight,
    Difference,
    Exclusion,
    /// Linear dodge: the two added.
    Add,
    /// Whichever of the two is brighter, pixel by pixel (as a whole colour: lighten picks the
    /// brighter of each channel apart).
    LighterColour,
}

impl BlendMode {
    pub const ALL: [(&'static str, BlendMode); 14] = [
        ("Normal", BlendMode::Normal),
        ("Multiply", BlendMode::Multiply),
        ("Screen", BlendMode::Screen),
        ("Overlay", BlendMode::Overlay),
        ("Darken", BlendMode::Darken),
        ("Lighten", BlendMode::Lighten),
        ("Color dodge", BlendMode::ColorDodge),
        ("Color burn", BlendMode::ColorBurn),
        ("Hard light", BlendMode::HardLight),
        ("Soft light", BlendMode::SoftLight),
        ("Difference", BlendMode::Difference),
        ("Exclusion", BlendMode::Exclusion),
        ("Add", BlendMode::Add),
        ("Lighter colour", BlendMode::LighterColour),
    ];

    pub fn name(self) -> &'static str {
        Self::ALL.iter().find(|(_, m)| *m == self).map_or("Normal", |(n, _)| n)
    }

    pub fn is_normal(&self) -> bool {
        *self == BlendMode::Normal
    }

    /// Its number in the compositor's shader.
    pub fn index(self) -> u32 {
        Self::ALL.iter().position(|(_, m)| *m == self).unwrap_or(0) as u32
    }
}

/// A key making part of a picture see-through: a colour (a green or blue screen) or a range of
/// brightness. Its numbers are keyable (`key.similarity`, `key.smoothness`, `key.spill`,
/// `key.low`, `key.high`, `key.softness`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Keyer {
    /// Clear where the colour is near `color` (0xRRGGBB) in chroma, brightness apart: fully
    /// within `similarity`, opaque past `similarity + smoothness` (distances 0..1); the key's
    /// colour taken out of the picture by `spill` (0..1: the key colour's own channel limited to
    /// the average of the other two; projects saved before it was an amount keep their number as
    /// the amount). `wrap` lets the background's light onto the
    /// subject's edges (0..1); the matte is clipped below `clip_black` and above `clip_white`
    /// (0..1; the defaults leave it as measured). `view` (never saved, and only drawn by a
    /// renderer asked to show views) shows the matte or the source picture on the stage.
    Chroma {
        color: u32,
        similarity: f32,
        smoothness: f32,
        spill: f32,
        #[serde(default)]
        wrap: f32,
        #[serde(default)]
        clip_black: f32,
        #[serde(default = "key_white")]
        clip_white: f32,
        #[serde(skip)]
        view: KeyView,
    },
    /// Kept between `low` and `high` brightness (0..1), soft over `softness`; a `low` of 0 or a
    /// `high` of 1 cuts nothing on that side (the default takes dark tones away, white stays).
    Luma { low: f32, high: f32, softness: f32 },
}

fn key_white() -> f32 {
    1.0
}

/// What the stage shows of a chroma key (a viewing aid: not saved, not exported).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum KeyView {
    /// The keyed picture.
    #[default]
    Result,
    /// The matte, white where the picture is kept.
    Matte,
    /// The picture as it was, without the key or the grade.
    Source,
}

impl Keyer {
    /// A green screen's usual settings.
    pub fn green() -> Keyer {
        Keyer::Chroma {
            color: 0x00FF00,
            similarity: 0.16,
            smoothness: 0.032,
            spill: 0.5,
            wrap: 0.0,
            clip_black: 0.0,
            clip_white: 1.0,
            view: KeyView::Result,
        }
    }

    /// Black taken away.
    pub fn luma() -> Keyer {
        Keyer::Luma { low: 0.1, high: 1.0, softness: 0.05 }
    }
}

/// A mask's shape, in its box (fractions of the box, its top left 0,0).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MaskShape {
    /// The box, its corners rounded by `radius` (a fraction of its short side, 0..0.5).
    Rectangle {
        #[serde(default)]
        radius: f32,
    },
    Ellipse,
    /// Drawn by hand: a closed path through `points`, smoothed between them.
    Path {
        points: Vec<(f32, f32)>,
    },
}

/// How a mask joins the masks before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MaskMode {
    /// What it covers is shown as well.
    #[default]
    Add,
    /// What it covers is hidden.
    Subtract,
    /// Only what it and the masks before cover is shown.
    Intersect,
}

/// A shape that shows only part of a picture (or, inverted, hides it): its box on the picture
/// (centre and size, fractions of the picture), turned, its edge feathered. Keyable:
/// `mask.<id>.x`, `.y`, `.w`, `.h`, `.rotation`, `.feather`, `.opacity`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Mask {
    #[serde(default = "Id::new")]
    pub id: Id,
    pub shape: MaskShape,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    /// Degrees, around its centre.
    #[serde(default, skip_serializing_if = "is_zero_f32")]
    pub rotation: f32,
    /// The soft edge's width: a fraction of the picture's short side.
    #[serde(default, skip_serializing_if = "is_zero_f32")]
    pub feather: f32,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub invert: bool,
    #[serde(default = "one", skip_serializing_if = "is_one")]
    pub opacity: f32,
    #[serde(default)]
    pub mode: MaskMode,
}

impl Mask {
    /// A mask of `shape` over the middle of the picture.
    pub fn new(shape: MaskShape) -> Mask {
        Mask {
            id: Id::new(),
            shape,
            x: 0.5,
            y: 0.5,
            w: 0.5,
            h: 0.5,
            rotation: 0.0,
            feather: 0.0,
            invert: false,
            opacity: 1.0,
            mode: MaskMode::Add,
        }
    }
}

fn one() -> f32 {
    1.0
}

fn is_one(v: &f32) -> bool {
    *v == 1.0
}

fn is_zero_i32(v: &i32) -> bool {
    *v == 0
}

fn is_zero_f32(v: &f32) -> bool {
    *v == 0.0
}

fn is_zero(v: &u64) -> bool {
    *v == 0
}

/// Where a layer goes: its box as fractions of the frame (top-left, size), turned and faded.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Placement {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub rotation: f32,
    pub opacity: f32,
    /// The canvas the box was on (made content's sizes are its pixels).
    pub canvas: (u32, u32),
}

/// A part of something added to the Editor: a medium or made content, and where it goes (its
/// place in a studio_take's scene; `None`: as media go).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Part {
    pub name: String,
    pub media: Option<Media>,
    pub content: Option<Content>,
    pub place: Option<Placement>,
    /// Its own sound, when it's taken apart, starts muted (other parts have it in parts).
    pub mute_own_sound: bool,
    /// When it showed in a raw recording (its timeline): a clip for each, on a track of its own.
    /// Empty: it lasts as the rest do.
    pub spans: Vec<Span>,
    /// It never showed during the recording: kept on a hidden track of its own, all along.
    pub hidden: bool,
    /// How its picture was cut and turned on air.
    pub look: Option<PartLook>,
    /// Its picture effects on air, when its picture hasn't them in it.
    pub effects: Vec<ClipEffect>,
    /// The raw recording it's from.
    pub take: Option<PathBuf>,
    /// The object it was in that show, and how it shrinks when it's a camera.
    pub object: Option<Id>,
    pub shrinks: Option<Box<lightair_store::raw_timeline::Shrinks>>,
    /// What a Move finds it by in another scene: its source, name and link.
    pub known_by: Option<(Id, String, Option<Id>)>,
    /// A screen's zooms, when they aren't its medium's own ([`Media::live_zooms`]); and whether they
    /// go on the canvas's zoom track instead of its clips.
    pub zooms: Option<Vec<crate::edit::Zoom>>,
    pub zooms_on_canvas: bool,
}

/// A stretch of a raw recording a part showed for: from `at_ms` (the recording's clock) for
/// `len_ms`, playing its medium from `from_ms`; where it was at its start and each time it moved
/// (ms from the stretch's start; `None`: across the frame, as a screen with its look); faded in
/// and out over so long (a scene switch's transition).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Span {
    pub at_ms: u64,
    pub len_ms: u64,
    pub from_ms: u64,
    pub places: Vec<(u64, Option<Placement>)>,
    pub fade_in_ms: u64,
    pub fade_out_ms: u64,
    /// What it showed in this stretch, when it differs from the part's (text edited live).
    pub content: Option<Content>,
    /// Its Face blur in this stretch, on or off, when its file has the picture without it.
    pub face_blur: Option<ClipEffect>,
}

/// How a raw recording's object's picture was cut and turned: its crop (fractions of the picture
/// from each side: left, top, right, bottom), filling its box (else fitted), mirrored, rounded.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct PartLook {
    pub crop: (f32, f32, f32, f32),
    pub fill: bool,
    pub flip_h: bool,
    pub flip_v: bool,
    pub radius: f32,
}

impl Part {
    pub fn of(m: Media) -> Part {
        Part { name: m.name.clone(), media: Some(m), ..Part::default() }
    }

    /// The file it is (a studio_take's screen: the screen recording itself); `None` for made layers.
    pub fn file(&self) -> Option<&Path> {
        self.media.as_ref().map(|m| m.path.as_path())
    }

    /// What it is.
    pub fn kind(&self) -> Option<PartKind> {
        Some(match (&self.media, &self.content) {
            (Some(m), _) if m.studio_take.is_some() => PartKind::Screen,
            (Some(m), _) => match m.kind {
                MediaKind::Video | MediaKind::Composition => PartKind::Video,
                MediaKind::Audio => PartKind::Sound,
                MediaKind::Image => PartKind::Picture,
            },
            (None, Some(Content::Text(_))) => PartKind::Text,
            (None, Some(Content::Shape(_))) => PartKind::Shape,
            _ => return None,
        })
    }

    /// What it is, in a word.
    pub fn what(&self) -> &'static str {
        self.kind().map_or("", PartKind::word)
    }
}

/// What a studio_take's part is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PartKind {
    /// The screen, drawn with its look.
    Screen,
    Video,
    Sound,
    Picture,
    Text,
    Shape,
}

impl PartKind {
    pub fn word(self) -> &'static str {
        match self {
            PartKind::Screen => "Screen",
            PartKind::Video => "Video",
            PartKind::Sound => "Sound",
            PartKind::Picture => "Picture",
            PartKind::Text => "Text",
            PartKind::Shape => "Shape",
        }
    }
}

impl Sequence {
    /// The transform that puts `clip`'s picture (a medium fitted to the frame, or made content
    /// `made` pixels big) in the box `p`.
    pub fn transform_for(&self, media: Option<&Media>, made: Option<(f32, f32)>, p: Placement) -> Transform {
        let (w, h) = (self.size.0 as f32, self.size.1 as f32);
        let (bx, by, bw, bh) = (p.x * w, p.y * h, p.w * w, p.h * h);
        let base = match (made, media) {
            (Some(s), _) => s,
            (None, Some(m)) if m.width > 0 && m.height > 0 => {
                let (_, _, fw, fh) = crate::compose::fit(m.width as f32 / m.height as f32, 0.0, 0.0, w, h);
                (fw, fh)
            }
            _ => (w, h),
        };
        // fitted in its box, as the scene fits a picture in its layer
        let scale = (bw / base.0.max(1.0)).min(bh / base.1.max(1.0));
        Transform {
            x: bx + bw / 2.0 - w / 2.0,
            y: by + bh / 2.0 - h / 2.0,
            scale,
            rotation: p.rotation,
            opacity: p.opacity,
        }
    }
}

/// The volume at a moment of a clip (from its start, timeline time), and how the volume line
/// bends on to the next key ([`bend_curve`]).
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct VolumeKey {
    pub at_ms: u64,
    pub volume: f32,
    /// −1..1: how the segment after this key bends (0 straight; up: it moves late, down: early).
    #[serde(default, skip_serializing_if = "is_zero_f32")]
    pub bend: f32,
}

/// How far along a bent segment's change it is at `x` (0..1 of its time): `x` raised to
/// 2^(bend × 2.5), so 0 is straight, positive bends hold back then rush, negative rush then
/// settle. The one curve the volume line is drawn with and the mix plays.
pub fn bend_curve(x: f32, bend: f32) -> f32 {
    let x = x.clamp(0.0, 1.0);
    let b = bend.clamp(-1.0, 1.0);
    if b == 0.0 { x } else { x.powf(2f32.powf(b * 2.5)) }
}

/// Voice clean-up: the audio engine's Voice Clarity chain, run on the file once.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct VoiceClean {
    /// 0 light .. 1 strong.
    pub amount: f32,
    /// Warmer and denser, for narration.
    #[serde(default)]
    pub podcast: bool,
    /// The neural voice isolator first (a downloaded model): only the voice is kept, in place of
    /// Voice Clarity's own noise suppression.
    #[serde(default)]
    pub isolate: bool,
}

impl Default for VoiceClean {
    fn default() -> Self {
        VoiceClean { amount: 0.5, podcast: false, isolate: false }
    }
}

/// Smooth in and out.
fn ease(k: f32) -> f32 {
    let k = k.clamp(0.0, 1.0);
    k * k * (3.0 - 2.0 * k)
}

fn mix_transform(a: &Transform, b: &Transform, k: f32) -> Transform {
    let l = |x: f32, y: f32| x + (y - x) * k;
    Transform {
        x: l(a.x, b.x),
        y: l(a.y, b.y),
        scale: l(a.scale, b.scale),
        rotation: l(a.rotation, b.rotation),
        opacity: l(a.opacity, b.opacity),
    }
}

impl Clip {
    pub fn new(media: Id, start_ms: u64, len_ms: u64) -> Clip {
        Clip {
            id: Id::new(),
            media,
            start_ms,
            in_ms: 0,
            out_ms: len_ms,
            speed: 1.0,
            volume: 1.0,
            muted: false,
            transform: Transform::default(),
            content: None,
            transition: None,
            filter: Filter::default(),
            keyframes: Vec::new(),
            anim: Default::default(),
            fade_in_ms: 0,
            fade_out_ms: 0,
            volume_keys: Vec::new(),
            voice: None,
            duck: false,
            hidden: Vec::new(),
            effects: Vec::new(),
            crop: (0.0, 0.0, 0.0, 0.0),
            flip_h: false,
            flip_v: false,
            radius: 0.0,
            border: None,
            stream: None,
            link: None,
            motion: Default::default(),
            audio_effects: Vec::new(),
            blend: BlendMode::Normal,
            key: None,
            masks: Vec::new(),
            compound: None,
            cover: None,
            uncovered: Vec::new(),
            tilt: (0.0, 0.0),
            adjustment: false,
            grade: None,
            angle: None,
            frame: None,
            values: BTreeMap::new(),
            bind: BTreeMap::new(),
            words: Vec::new(),
            highlight: Default::default(),
            stabilise: None,
            reframe: None,
            role: None,
            background: None,
            markers: Vec::new(),
            zooms: Vec::new(),
            zooms_gone: Vec::new(),
            object: None,
            shrinks: None,
            scene: None,
            was: None,
            extra: Default::default(),
        }
    }

    /// Where one of its markers is on the timeline (`None`: trimmed out of what it plays).
    pub fn marker_time(&self, m: &ClipMarker) -> Option<u64> {
        (m.at_ms >= self.in_ms && m.at_ms < self.out_ms)
            .then(|| self.start_ms + self.rel_of((m.at_ms - self.in_ms) as f64).round() as u64)
    }

    /// Its volume at timeline time `t` (its volume keys, straight between, or its volume).
    pub fn volume_at(&self, t: u64) -> f32 {
        let at = t.saturating_sub(self.start_ms);
        let k = &self.volume_keys;
        match (k.first(), k.last()) {
            (None, _) | (_, None) => self.volume,
            (Some(f), _) if at <= f.at_ms => f.volume,
            (_, Some(l)) if at >= l.at_ms => l.volume,
            _ => {
                let i = k.partition_point(|f| f.at_ms <= at);
                let (a, b) = (&k[i - 1], &k[i]);
                let x = (at - a.at_ms) as f32 / (b.at_ms - a.at_ms).max(1) as f32;
                a.volume + (b.volume - a.volume) * bend_curve(x, a.bend)
            }
        }
    }

    /// Sets its volume at `t`: a key there when it has keys, else the volume.
    pub fn set_volume_at(&mut self, t: u64, v: f32) {
        if self.volume_keys.is_empty() {
            self.volume = v;
            return;
        }
        let at = t.saturating_sub(self.start_ms).min(self.len_ms());
        match self.volume_keys.iter_mut().find(|k| k.at_ms.abs_diff(at) < 40) {
            Some(k) => k.volume = v,
            None => {
                self.volume_keys.push(VolumeKey { at_ms: at, volume: v, bend: 0.0 });
                self.volume_keys.sort_by_key(|k| k.at_ms);
            }
        }
    }

    /// How far faded in and out it is at `t` (0..1): its picture's opacity and its sound's
    /// level both follow it.
    pub fn fade_at(&self, t: u64) -> f32 {
        let at = t.saturating_sub(self.start_ms) as f32;
        let left = self.end_ms().saturating_sub(t) as f32;
        let fin = if self.fade_in_ms > 0 { (at / self.fade_in_ms as f32).min(1.0) } else { 1.0 };
        let fout = if self.fade_out_ms > 0 { (left / self.fade_out_ms as f32).min(1.0) } else { 1.0 };
        fin * fout
    }

    /// How loud it is at `t`: its volume, faded in and out (0 when muted).
    pub fn gain_at(&self, t: u64) -> f32 {
        if self.muted {
            return 0.0;
        }
        self.volume_at(t) * self.fade_at(t)
    }

    /// Its transform at timeline time `t` (its keyframes eased between, or its one transform).
    pub fn transform_at(&self, t: u64) -> Transform {
        let mut tr = self.transform_of_keyframes(t);
        // keys per property over that
        for (i, p) in crate::keys::TRANSFORM.iter().enumerate() {
            if let Some(v) = crate::keys::value(self.keys_of(p), t.saturating_sub(self.start_ms)) {
                crate::keys::set_transform_field(&mut tr, i, v);
            }
        }
        tr
    }

    fn transform_of_keyframes(&self, t: u64) -> Transform {
        let at = t.saturating_sub(self.start_ms);
        let k = &self.keyframes;
        match (k.first(), k.last()) {
            (None, _) | (_, None) => self.transform,
            (Some(f), _) if at <= f.at_ms => f.transform,
            (_, Some(l)) if at >= l.at_ms => l.transform,
            _ => {
                let i = k.partition_point(|f| f.at_ms <= at);
                let (a, b) = (&k[i - 1], &k[i]);
                let span = (b.at_ms - a.at_ms).max(1) as f32;
                mix_transform(&a.transform, &b.transform, ease((at - a.at_ms) as f32 / span))
            }
        }
    }

    /// The medium's time at `t`, held at the clip's first or last frame outside it (for
    /// transitions, which show a clip a little beyond its edge).
    pub fn source_held(&self, t: u64) -> u64 {
        let t = t.clamp(self.start_ms, self.end_ms().saturating_sub(1).max(self.start_ms));
        self.source_at(t).unwrap_or(self.in_ms)
    }

    /// Its length on the timeline.
    pub fn len_ms(&self) -> u64 {
        self.rel_of(self.out_ms.saturating_sub(self.in_ms) as f64).round() as u64
    }

    pub fn end_ms(&self) -> u64 {
        self.start_ms + self.len_ms()
    }

    /// The medium's time at timeline time `t` (`None` outside the clip).
    pub fn source_at(&self, t: u64) -> Option<u64> {
        (t >= self.start_ms && t < self.end_ms())
            .then(|| (self.in_ms + self.advance((t - self.start_ms) as f64) as u64).min(self.out_ms.saturating_sub(1)))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrackKind {
    Video,
    Audio,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Track {
    pub id: Id,
    pub kind: TrackKind,
    /// Clips in time order, never overlapping.
    pub clips: Vec<Clip>,
    #[serde(default)]
    pub muted: bool,
    #[serde(default)]
    pub hidden: bool,
    #[serde(default)]
    pub locked: bool,
    /// The track captions were made on (made again in place).
    #[serde(default)]
    pub captions: bool,
    /// Its height on the timeline (points), when it's been changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<f32>,
    /// The name it was given (none: named for what's on it, as the editors show it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Effects from the catalog on every clip of the track, after each clip's own.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub effects: Vec<ClipEffect>,
    /// A colour filter on every clip of the track, after each clip's own.
    #[serde(default, skip_serializing_if = "Filter::is_none")]
    pub filter: Filter,
    /// Its fader (dB; 0: as its clips are).
    #[serde(default, skip_serializing_if = "is_zero_f32")]
    pub gain_db: f32,
    /// −1 left .. 1 right (a balance: the other side turned down, as Live's mixer does).
    #[serde(default, skip_serializing_if = "is_zero_f32")]
    pub pan: f32,
    /// Its trim (dB), before its effects: what Live's mixer calls trim.
    #[serde(default, skip_serializing_if = "is_zero_f32")]
    pub trim_db: f32,
    /// Its polarity inverted (Ø).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub invert: bool,
    /// Both sides as their average.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub mono: bool,
    /// Its sound held back this many ms (0–1000), to line it up with the picture.
    #[serde(default, skip_serializing_if = "is_zero_i32")]
    pub sync_ms: i32,
    /// Soloed: while any sound track is, only soloed sound tracks sound; while any video track
    /// is, only soloed video tracks are drawn ([`Sequence::picture_shown`]).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub solo: bool,
    /// Effects on its sound, from the audio engine's catalog or plugins: run in the mix on the
    /// whole track after its trim and mono, before its fader and pan, as Live's strip runs them
    /// (`crate::mix`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub audio_effects: Vec<ClipEffect>,
    /// Its colour (0xRRGGBB, from Live's strip palette): its header's edge and its clips'
    /// header bars; a sound track's mixer strip shows it too. None: its kind's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub colour: Option<u32>,
    /// A video track's opacity over what's below it (0–1; None is 1), times each clip's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opacity: Option<f32>,
    /// A video track's blend mode, for its clips that lay themselves over (Normal).
    #[serde(default, skip_serializing_if = "BlendMode::is_normal")]
    pub blend: BlendMode,
    /// Fields this version doesn't know (written by a newer one), kept as they are.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl Track {
    /// An empty track of `kind`.
    pub fn empty(kind: TrackKind) -> Track {
        Track::new(kind)
    }

    fn new(kind: TrackKind) -> Track {
        Track {
            id: Id::new(),
            kind,
            clips: Vec::new(),
            muted: false,
            hidden: false,
            locked: false,
            captions: false,
            height: None,
            name: None,
            effects: Vec::new(),
            filter: Filter::default(),
            gain_db: 0.0,
            pan: 0.0,
            trim_db: 0.0,
            invert: false,
            mono: false,
            sync_ms: 0,
            solo: false,
            audio_effects: Vec::new(),
            colour: None,
            opacity: None,
            blend: BlendMode::Normal,
            extra: Default::default(),
        }
    }

    /// A remote guest's own track (`crate::guests`): their picture's is never the main track.
    pub fn is_guests(&self) -> bool {
        self.extra.contains_key("guest")
    }

    /// Whether `start..end` is free on this track (ignoring `except`).
    pub fn free(&self, start: u64, end: u64, except: Option<Id>) -> bool {
        self.clips.iter().filter(|c| Some(c.id) != except).all(|c| end <= c.start_ms || start >= c.end_ms())
    }

    pub fn sort(&mut self) {
        self.clips.sort_by_key(|c| c.start_ms);
    }

    /// Its fader as a factor.
    pub fn gain(&self) -> f32 {
        10f32.powf(self.gain_db.clamp(-96.0, 24.0) / 20.0)
    }

    /// Its pan as gains for the left and the right (Live's mixer's pan law).
    pub fn balance(&self) -> (f32, f32) {
        lightair_audio::strip::pan_gains(self.pan)
    }

    /// Its trim as a factor, negative with its polarity inverted (as Live's mixer's).
    pub fn trim(&self) -> f32 {
        lightair_audio::strip::trim_gain(self.trim_db.clamp(-24.0, 24.0), self.invert)
    }

    /// How long its sound is held back (ms).
    pub fn sync(&self) -> u64 {
        self.sync_ms.clamp(0, lightair_audio::MAX_SYNC_MS as i32) as u64
    }
}

/// The version of a new timeline: a zoom on its zoom track moves everything on the canvas, cameras too,
/// but those ticked to stay put ([`crate::edit::Zoom::stay`]).
pub const SEQUENCE_VERSION: u32 = 1;

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

/// The sequence. Tracks are in display order: video tracks first, the top one in front; then
/// audio tracks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Sequence {
    /// How its zooms work ([`SEQUENCE_VERSION`]); 0: made before that, when a zoom of the canvas left
    /// a take's cameras where they were.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub version: u32,
    pub size: (u32, u32),
    /// Frames a second (23.976, 29.97… too; projects from before wrote a whole number). Read
    /// as an exact fraction by [`Sequence::rate`] (29.97 is 30000/1001, however it was written):
    /// frames sit on the timeline by that ([`crate::timecode`]).
    pub fps: f64,
    /// Timecode counts every frame number even where the rate drops some (29.97, 59.94; drop
    /// frame is the default there).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub non_drop: bool,
    /// The privacy cuts' covers the person acted on in the edit under way ([`crate::covers`]).
    #[serde(skip)]
    pub(crate) acted: crate::covers::Acted,
    pub tracks: Vec<Track>,
    /// Markers on the timeline, in time order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub markers: Vec<Marker>,
    /// Its in and out marks (timeline ms): what "export between in and out" exports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range: Option<(u64, u64)>,
    /// What dragging snaps to.
    #[serde(default, skip_serializing_if = "SnapSet::is_default")]
    pub snap_to: SnapSet,
    /// The zoom track (timeline time, in order, not overlapping): each zoom magnifies the whole
    /// canvas (every layer, as the frame is composed) around where it looks: a region (a point and
    /// its scale, fractions of the frame) or the pointer of the take under it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub zooms: Vec<crate::edit::Zoom>,
    /// The zoom track switched off: its zooms kept but not drawn (in the preview or the export).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub zooms_hidden: bool,
    /// The layouts track (timeline time, in order, not overlapping): each stretch arranges the
    /// take's camera and screen (clips with a [`TakeRole`]) as a layout; elsewhere they're where
    /// their clips put them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub layouts: Vec<crate::edit::CamLayout>,
    /// Layouts of your own (made in the Layout maker), by id: a stretch of
    /// [`crate::edit::LayoutKind::Yours`] names one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub custom_layouts: Vec<crate::edit::CustomLayout>,
    /// How it was last exported (the export panel opens with it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub export: Option<crate::exporter::ExportSettings>,
    /// Where its export goes once made: YouTube, and what the video says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub youtube: Option<crate::publish::YouTube>,
    /// The language the canvas plays and exports (a dub's code, `crate::dub`); none: the
    /// original speech.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    /// What fills the frame behind the pictures where they don't cover it (a picture fitted
    /// into another shape; Lightair Editor's ED-18). `None`: black.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background: Option<Background>,
    /// The guides drawn over the canvas while editing (never in the export); `None`: none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub safe_area: Option<SafeArea>,
    /// The master fader (dB), after every track.
    #[serde(default, skip_serializing_if = "is_zero_f32")]
    pub master_db: f32,
    /// How the ducked clips (music) go down under the others (voices).
    #[serde(default, skip_serializing_if = "Ducking::is_default")]
    pub ducking: Ducking,
    /// Fields this version doesn't know (written by a newer one), kept as they are.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// Ducking: while someone speaks (the unducked clips), the ducked clips (music) go down by
/// `amount_db`, worked out ahead of time ([`crate::duck`]): speech above `threshold_db` (or a
/// transcript's words), held over gaps of up to `hold_ms`, the bed down `attack_ms` before the
/// first word and back up over `release_ms` after. `on` switches it off for the whole canvas
/// (clips stay marked).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Ducking {
    #[serde(default = "yes")]
    pub on: bool,
    pub amount_db: f32,
    pub threshold_db: f32,
    pub attack_ms: f32,
    pub hold_ms: f32,
    pub release_ms: f32,
}

impl Default for Ducking {
    fn default() -> Self {
        Ducking { on: true, amount_db: 12.0, threshold_db: -40.0, attack_ms: 150.0, hold_ms: 300.0, release_ms: 600.0 }
    }
}

impl Ducking {
    pub fn is_default(&self) -> bool {
        *self == Ducking::default()
    }
}

/// A marker on a timeline: a moment (or, with a length, a stretch), named and coloured.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Marker {
    pub at_ms: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    /// 0xRRGGBB; `None`: the default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub colour: Option<u32>,
    /// 0: a point.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub len_ms: u64,
    /// What it's for (free text, as many lines as wanted).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
}

impl Marker {
    /// A point marker at `at_ms`, unnamed.
    pub fn at(at_ms: u64) -> Marker {
        Marker { at_ms, name: String::new(), colour: None, len_ms: 0, note: String::new() }
    }

    pub fn end_ms(&self) -> u64 {
        self.at_ms + self.len_ms
    }
}

/// A marker that belongs to a clip: at a time of its medium (so it moves, trims, splits and
/// copies with the clip), named and coloured like a timeline [`Marker`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClipMarker {
    /// Where, on the clip's medium (ms).
    pub at_ms: u64,
    /// 0: a point (source ms).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub len_ms: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    /// 0xRRGGBB; `None`: the default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub colour: Option<u32>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
}

impl ClipMarker {
    pub fn at(at_ms: u64) -> ClipMarker {
        ClipMarker { at_ms, len_ms: 0, name: String::new(), colour: None, note: String::new() }
    }
}

/// What dragging snaps to (the timeline's Snap menu); all on by default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapSet {
    #[serde(default = "yes")]
    pub clip_edges: bool,
    #[serde(default = "yes")]
    pub markers: bool,
    #[serde(default = "yes")]
    pub in_out: bool,
    #[serde(default = "yes")]
    pub playhead: bool,
}

impl Default for SnapSet {
    fn default() -> Self {
        SnapSet { clip_edges: true, markers: true, in_out: true, playhead: true }
    }
}

impl SnapSet {
    pub fn is_default(&self) -> bool {
        *self == SnapSet::default()
    }
}

/// What a snap point is (named in the chip shown while dragging).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SnapKind {
    ClipEdge,
    /// A marker (its name, empty if none) or a marker's end.
    Marker(String),
    In,
    Out,
    Playhead,
}

/// A time something snaps to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapPoint {
    pub at: u64,
    pub kind: SnapKind,
}

/// A sequence's fill behind its pictures, drawn under every track.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Background {
    /// One colour (0xRRGGBB).
    Color { color: u32 },
    /// The main track's picture under the playhead, scaled to cover the frame, blurred
    /// (`amount` 0..1) and darkened (`dim` 0..1).
    Blur {
        #[serde(default = "Background::default_amount")]
        amount: f32,
        #[serde(default = "Background::default_dim")]
        dim: f32,
    },
    /// One of the built-in gradients by name (older projects): drawn as its preset
    /// ([`Background::preset`]).
    Backdrop { name: String },
    /// A gradient, its values kept in the project (a preset picked, or one of the person's own).
    Gradient { gradient: Gradient },
    /// A picture (an image file: a wallpaper, or the person's own), covering the frame, cut to
    /// fit.
    Picture { path: String },
}

/// A built-in gradient: its name, its group in the picker, and what it is.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GradientPreset {
    pub name: &'static str,
    pub group: &'static str,
    pub kind: GradientKind,
    pub angle: f32,
    pub stops: &'static [(f32, u32)],
}

impl GradientPreset {
    pub fn gradient(&self) -> Gradient {
        Gradient { kind: self.kind, angle: self.angle, stops: self.stops.to_vec() }
    }
}

const fn lin(name: &'static str, group: &'static str, angle: f32, stops: &'static [(f32, u32)]) -> GradientPreset {
    GradientPreset { name, group, kind: GradientKind::Linear, angle, stops }
}

const fn rad(name: &'static str, stops: &'static [(f32, u32)]) -> GradientPreset {
    GradientPreset { name, group: "Spotlight", kind: GradientKind::Radial, angle: 180.0, stops }
}

impl Background {
    /// The built-in backdrops: name, top colour, bottom colour (0xRRGGBB). Kept for older
    /// callers; they're among [`Background::PRESETS`] by the same names.
    pub const BACKDROPS: &[(&str, u32, u32)] = &[
        ("Studio", 0x2C2C2E, 0x111113),
        ("Dusk", 0x2B1B4A, 0xE0603A),
        ("Ocean", 0x0B2545, 0x13A3A0),
        ("Forest", 0x0F2A1D, 0x5E9B6A),
        ("Sunrise", 0xF6C76A, 0xF08A7A),
        ("Berry", 0x3A0CA3, 0xD7267A),
        ("Paper", 0xF4F1EA, 0xDCD6C8),
    ];

    /// The built-in gradients, in the picker's groups and order: soft (light), deep (dark, for
    /// light text), vivid, and spotlight (radial, a light centre).
    pub const PRESETS: &[GradientPreset] = &[
        lin("Sunrise", "Soft", 180.0, &[(0.0, 0xF6C76A), (1.0, 0xF08A7A)]),
        lin("Paper", "Soft", 180.0, &[(0.0, 0xF4F1EA), (1.0, 0xDCD6C8)]),
        lin("Peach", "Soft", 135.0, &[(0.0, 0xFFE1C6), (1.0, 0xFBB6B0)]),
        lin("Mint", "Soft", 135.0, &[(0.0, 0xD9F5E5), (1.0, 0xA8E0D1)]),
        lin("Lilac", "Soft", 135.0, &[(0.0, 0xE9E1FF), (1.0, 0xC7D2FE)]),
        lin("Sky", "Soft", 180.0, &[(0.0, 0xDCEBFF), (1.0, 0xA9C9F5)]),
        lin("Studio", "Deep", 180.0, &[(0.0, 0x2C2C2E), (1.0, 0x111113)]),
        lin("Ocean", "Deep", 180.0, &[(0.0, 0x0B2545), (1.0, 0x13A3A0)]),
        lin("Forest", "Deep", 180.0, &[(0.0, 0x0F2A1D), (1.0, 0x5E9B6A)]),
        lin("Midnight", "Deep", 160.0, &[(0.0, 0x0B1020), (0.5, 0x1B2347), (1.0, 0x2E2A5C)]),
        lin("Graphite", "Deep", 135.0, &[(0.0, 0x3A3A3E), (1.0, 0x18181B)]),
        lin("Plum", "Deep", 160.0, &[(0.0, 0x2A1035), (1.0, 0x5B1E4F)]),
        lin("Dusk", "Vivid", 180.0, &[(0.0, 0x2B1B4A), (1.0, 0xE0603A)]),
        lin("Berry", "Vivid", 180.0, &[(0.0, 0x3A0CA3), (1.0, 0xD7267A)]),
        lin("Aurora", "Vivid", 135.0, &[(0.0, 0x00C9A7), (0.55, 0x4D5BF0), (1.0, 0xA040F0)]),
        lin("Citrus", "Vivid", 135.0, &[(0.0, 0xFFB800), (1.0, 0xFF5E3A)]),
        lin("Lagoon", "Vivid", 135.0, &[(0.0, 0x00B4DB), (1.0, 0x0083B0)]),
        lin("Candy", "Vivid", 135.0, &[(0.0, 0xFF6CAB), (1.0, 0x7366FF)]),
        rad("Stage", &[(0.0, 0x3A3A40), (1.0, 0x0E0E10)]),
        rad("Glow", &[(0.0, 0xFFF4E0), (1.0, 0xF2B880)]),
        rad("Blue hour", &[(0.0, 0x3B5BDB), (1.0, 0x0B1238)]),
        rad("Rose", &[(0.0, 0xFFD6E0), (1.0, 0xE46A8E)]),
        rad("Teal light", &[(0.0, 0x2DD4BF), (1.0, 0x064E4A)]),
        rad("Ember", &[(0.0, 0xFF8A3D), (1.0, 0x3A0D02)]),
        // a screen recording's backdrops (a take's, and the Studio's backdrop source)
        lin("Twilight", "Screen", 125.0, &[(0.0, 0x1E1B4B), (0.5, 0x6D28D9), (1.0, 0xF472B6)]),
        lin("Tide", "Screen", 210.0, &[(0.0, 0x0B3B5C), (0.5, 0x1D7FA8), (1.0, 0x7DD3C0)]),
        lin("Sunset", "Screen", 150.0, &[(0.0, 0x3B0A0A), (0.5, 0xB4361C), (1.0, 0xF6A04D)]),
        lin("Meadow", "Screen", 240.0, &[(0.0, 0x0F3D3A), (0.5, 0x2F9E7A), (1.0, 0xC8F2D8)]),
        lin("Slate", "Screen", 180.0, &[(0.0, 0x111214), (0.5, 0x2A2D33), (1.0, 0x4A4F59)]),
        lin("Sand", "Screen", 110.0, &[(0.0, 0x8A6A4A), (0.5, 0xD8BC94), (1.0, 0xF3E6D0)]),
    ];

    /// A screen recording's backdrops, in the order older takes and the Studio's backdrop
    /// source number them (a take's `Look::backdrop`, the source's `preset`).
    pub const SCREEN: [&str; 6] = ["Twilight", "Tide", "Sunset", "Meadow", "Slate", "Sand"];

    /// The screen backdrop an older take or the Studio's backdrop source numbers `i` (none
    /// below 0).
    pub fn of_screen_backdrop(i: i64) -> Option<Background> {
        let name = Self::SCREEN.get(usize::try_from(i).ok()?.min(Self::SCREEN.len() - 1))?;
        Self::of_preset(name)
    }

    /// What it draws at `w`×`h`, RGBA: a colour, a gradient, or a picture covering it, cut to
    /// fit. `None` for the blur (it's made of the picture under it) or a picture that won't
    /// open.
    pub fn raster(&self, w: u32, h: u32) -> Option<Vec<u8>> {
        let (w, h) = (w.max(1), h.max(1));
        match self {
            Background::Color { color } => {
                Some([(color >> 16) as u8, (color >> 8) as u8, *color as u8, 255].repeat((w * h) as usize))
            }
            Background::Backdrop { .. } | Background::Gradient { .. } => Some(self.gradient()?.raster(w, h)),
            Background::Picture { path } => {
                let path = std::path::Path::new(path);
                let c = crate::media::contents(path).ok()?;
                let (pw, ph) = (c.width.max(1) as f32, c.height.max(1) as f32);
                // read at the size that covers the frame, then the middle cut out
                let k = (w as f32 / pw).max(h as f32 / ph);
                let size = (((pw * k).ceil() as u32).max(w), ((ph * k).ceil() as u32).max(h));
                let rgba = crate::media::frame_at(path, 0, size).ok()?;
                let (x0, y0) = ((size.0 - w) / 2, (size.1 - h) / 2);
                let mut out = Vec::with_capacity((w * h * 4) as usize);
                for y in 0..h {
                    let s = (((y + y0) * size.0 + x0) * 4) as usize;
                    out.extend_from_slice(rgba.get(s..s + (w * 4) as usize)?);
                }
                Some(out)
            }
            Background::Blur { .. } => None,
        }
    }

    /// The picker's groups, in order.
    pub const GROUPS: &[&str] = &["Soft", "Deep", "Vivid", "Spotlight", "Screen"];

    fn default_amount() -> f32 {
        0.6
    }

    fn default_dim() -> f32 {
        0.2
    }

    /// The blur's usual settings.
    pub fn blur() -> Background {
        Background::Blur { amount: Self::default_amount(), dim: Self::default_dim() }
    }

    /// A backdrop's two colours (top, bottom), by its name (case doesn't matter).
    pub fn backdrop(name: &str) -> Option<(u32, u32)> {
        Self::BACKDROPS.iter().find(|(n, _, _)| n.eq_ignore_ascii_case(name)).map(|(_, a, b)| (*a, *b))
    }

    /// A preset's gradient, by its name (case doesn't matter).
    pub fn preset(name: &str) -> Option<Gradient> {
        Self::PRESETS.iter().find(|p| p.name.eq_ignore_ascii_case(name)).map(GradientPreset::gradient)
    }

    /// A preset, as a background.
    pub fn of_preset(name: &str) -> Option<Background> {
        Self::preset(name).map(|gradient| Background::Gradient { gradient })
    }

    /// The gradient it draws, if it's one (a backdrop by name: its preset's).
    pub fn gradient(&self) -> Option<Gradient> {
        match self {
            Background::Gradient { gradient } => Some(gradient.clone()),
            Background::Backdrop { name } => Self::preset(name),
            _ => None,
        }
    }

    /// The preset it is, if its values are one's (a backdrop by name, or a gradient picked from
    /// the presets and not changed).
    pub fn preset_name(&self) -> Option<&'static str> {
        let g = self.gradient()?;
        Self::PRESETS.iter().find(|p| p.gradient() == g).map(|p| p.name)
    }
}

/// Linear (along an angle) or radial (from the centre out).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GradientKind {
    #[default]
    Linear,
    Radial,
}

/// A gradient: 2 to 4 colours at places 0..1 along it. Linear ones run along `angle` (degrees,
/// as CSS has it: 0 toward the top, 90 toward the right, 180 top to bottom); radial ones from the
/// centre to the farthest corner. One stop: that colour.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Gradient {
    #[serde(default)]
    pub kind: GradientKind,
    #[serde(default = "Gradient::default_angle")]
    pub angle: f32,
    /// (place 0..1, 0xRRGGBB), in order of place.
    pub stops: Vec<(f32, u32)>,
}

impl Gradient {
    /// The most stops a gradient has.
    pub const MAX_STOPS: usize = 4;

    fn default_angle() -> f32 {
        180.0
    }

    /// Two colours, top to bottom.
    pub fn two(top: u32, bottom: u32) -> Gradient {
        Gradient { kind: GradientKind::Linear, angle: 180.0, stops: vec![(0.0, top), (1.0, bottom)] }
    }

    /// Its stops in order, places in 0..1, at most [`Gradient::MAX_STOPS`] (and at least one).
    pub fn tidy(&self) -> Gradient {
        let mut stops: Vec<(f32, u32)> = self
            .stops
            .iter()
            .map(|(p, c)| (if p.is_finite() { p.clamp(0.0, 1.0) } else { 0.0 }, c & 0xFF_FF_FF))
            .collect();
        stops.sort_by(|a, b| a.0.total_cmp(&b.0));
        stops.truncate(Self::MAX_STOPS);
        if stops.is_empty() {
            stops.push((0.0, 0));
        }
        let angle = if self.angle.is_finite() { self.angle.rem_euclid(360.0) } else { 180.0 };
        Gradient { kind: self.kind, angle, stops }
    }

    /// Its colour at `t` (0..1 along it): straight RGB, 0..255, mixed as CSS mixes (in sRGB).
    fn at(stops: &[(f32, [f32; 3])], t: f32) -> [f32; 3] {
        let (first, last) = (stops[0], stops[stops.len() - 1]);
        if t <= first.0 {
            return first.1;
        }
        if t >= last.0 {
            return last.1;
        }
        for w in stops.windows(2) {
            let (a, b) = (w[0], w[1]);
            if t <= b.0 {
                let k = if b.0 > a.0 { (t - a.0) / (b.0 - a.0) } else { 1.0 };
                return [0, 1, 2].map(|i| a.1[i] + (b.1[i] - a.1[i]) * k);
            }
        }
        last.1
    }

    /// The gradient drawn at `w`×`h`: opaque RGBA, row by row. The renderer, the export and the
    /// pickers' swatches all draw with it, so they look the same. Dithered a little, so dark
    /// gradients don't band.
    pub fn raster(&self, w: u32, h: u32) -> Vec<u8> {
        let g = self.tidy();
        let (w, h) = (w.max(1), h.max(1));
        let stops: Vec<(f32, [f32; 3])> =
            g.stops.iter().map(|(p, c)| (*p, [(c >> 16) as u8, (c >> 8) as u8, *c as u8].map(f32::from))).collect();
        let (fw, fh) = (w as f32, h as f32);
        let (cx, cy) = (fw / 2.0, fh / 2.0);
        // linear: along (sin a, -cos a) through the centre, as long as CSS makes it (corner to
        // corner along that direction); radial: to the farthest corner
        let a = g.angle.to_radians();
        let (dx, dy) = (a.sin(), -a.cos());
        let len = (fw * dx.abs() + fh * dy.abs()).max(1e-3);
        let radius = (cx * cx + cy * cy).sqrt().max(1e-3);
        // a 4×4 ordered dither, ±half a step
        const BAYER: [f32; 16] = [0., 8., 2., 10., 12., 4., 14., 6., 3., 11., 1., 9., 15., 7., 13., 5.];
        let mut out = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                let (px, py) = (x as f32 + 0.5 - cx, y as f32 + 0.5 - cy);
                let t = match g.kind {
                    GradientKind::Linear => (px * dx + py * dy) / len + 0.5,
                    GradientKind::Radial => (px * px + py * py).sqrt() / radius,
                };
                let c = Self::at(&stops, t);
                let d = BAYER[((y & 3) * 4 + (x & 3)) as usize] / 16.0 - 0.47;
                out.extend(c.map(|v| (v + d).round().clamp(0.0, 255.0) as u8));
                out.push(255);
            }
        }
        out
    }
}

fn yes() -> bool {
    true
}

impl Sequence {
    /// The fonts its text clips name, each face once (what a device must have, or download,
    /// before it draws the project; docs/plans/fonts.md §6).
    pub fn fonts_used(&self) -> Vec<lightair_fonts::FontRef> {
        let mut out: Vec<lightair_fonts::FontRef> = Vec::new();
        for clip in self.tracks.iter().flat_map(|t| &t.clips) {
            if let Some(Content::Text(style)) = &clip.content
                && let Some(font) = &style.font
                && !out.iter().any(|f| f.same_face(font) && f.weight == font.weight)
            {
                out.push(font.clone());
            }
        }
        out
    }
}

impl Media {
    /// A stand-in of `size` with no file (where something is placed as a picture that big).
    pub(crate) fn sized(size: (u32, u32)) -> Media {
        Media {
            id: Id::nil(),
            name: String::new(),
            kind: MediaKind::Video,
            path: PathBuf::new(),
            duration_ms: 0,
            width: size.0,
            height: size.1,
            audio: Vec::new(),
            studio_take: None,
            item: None,
            look: None,
            transcript: None,
            tracks: Vec::new(),
            zooms: None,
            screen: None,
            bin: None,
            tags: Vec::new(),
            composition: None,
            extra: Default::default(),
        }
    }

    /// Whether it's worth editing through a proxy: a video larger than 1080p (a studio_take's: its
    /// screen recording).
    pub fn wants_proxy(&self) -> bool {
        self.kind == MediaKind::Video && (self.width > 1920 || self.height > 1080 || self.proxy_choice().is_some())
    }

    /// Where its proxy is (or goes): named by the file's content (its length and a checksum of
    /// its start, middle and end), so the proxy is found wherever the file is: moved to another
    /// folder or disk, or copied to another device with its proxy (a phone editing a desktop's
    /// take). Unreadable: by its path.
    pub fn proxy_path(&self) -> PathBuf {
        let name = content_name(&self.path)
            .unwrap_or_else(|| format!("{:016x}", fnv(self.path.to_string_lossy().as_bytes(), FNV)));
        match self.proxy_choice() {
            // one asked for (Media › Proxies…): named by its size and format too
            Some(c) => crate::sound::cache().join(format!("proxy-{name}-{}.{}", c.tag(), c.format.extension())),
            None => crate::sound::cache().join(format!("proxy-{name}.mp4")),
        }
    }

    /// Its proxy, when it has one made. One made before proxies were named by content (by the
    /// path, size and time) is found too, and renamed.
    pub fn proxy(&self) -> Option<PathBuf> {
        if !self.wants_proxy() {
            return None;
        }
        let path = self.proxy_path();
        if path.is_file() {
            return Some(path);
        }
        if self.proxy_choice().is_some() {
            return None;
        }
        let old = self.old_proxy_path();
        (old.is_file() && std::fs::rename(&old, &path).is_ok()).then_some(path)
    }

    /// Where proxies went before they were named by content.
    fn old_proxy_path(&self) -> PathBuf {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.path.hash(&mut h);
        if let Ok(m) = std::fs::metadata(&self.path) {
            m.len().hash(&mut h);
            m.modified().ok().hash(&mut h);
        }
        crate::sound::cache().join(format!("proxy-{:016x}.mp4", h.finish()))
    }
}

/// FNV-1a's offset basis (a fixed, documented hash: every build and device names a file alike).
const FNV: u64 = 0xcbf2_9ce4_8422_2325;

fn fnv(bytes: &[u8], mut h: u64) -> u64 {
    for b in bytes {
        h = (h ^ *b as u64).wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// A file's name by content: its length, and FNV-1a over 64 KB from its start, middle and end
/// (enough to tell recordings apart without reading gigabytes). Remembered by path, length and
/// time, so asking again costs one look at the file's metadata.
pub fn content_name(path: &Path) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    type Known = std::collections::HashMap<(PathBuf, u64, Option<std::time::SystemTime>), String>;
    static KNOWN: std::sync::Mutex<Option<Known>> = std::sync::Mutex::new(None);
    const PIECE: u64 = 64 << 10;
    // (an object's place in a shared video: the video's content with it, as another take's can have
    // the same place)
    if crate::slots::is_slot(path) {
        let own = fnv(&std::fs::read(path).ok()?, FNV);
        return Some(format!("{}-{own:016x}", content_name(&crate::slots::sheet_of(path)?)?));
    }
    let mut f = std::fs::File::open(path).ok()?;
    let meta = f.metadata().ok()?;
    let len = meta.len();
    let key = (path.to_path_buf(), len, meta.modified().ok());
    if let Some(name) = KNOWN.lock().ok()?.as_ref().and_then(|k| k.get(&key)) {
        return Some(name.clone());
    }
    let mut h = FNV;
    let mut piece = Vec::with_capacity(PIECE as usize);
    for at in [0, (len / 2).saturating_sub(PIECE / 2), len.saturating_sub(PIECE)] {
        f.seek(SeekFrom::Start(at)).ok()?;
        piece.clear();
        f.by_ref().take(PIECE).read_to_end(&mut piece).ok()?;
        h = fnv(&piece, h);
    }
    let name = format!("{len:x}-{h:016x}");
    KNOWN.lock().ok()?.get_or_insert_default().insert(key, name.clone());
    Some(name)
}

impl Sequence {
    /// Empty: one video track and one audio track.
    pub fn new(size: (u32, u32), fps: u32) -> Sequence {
        Sequence {
            version: SEQUENCE_VERSION,
            size,
            fps: fps as f64,
            non_drop: false,
            acted: Default::default(),
            tracks: vec![Track::new(TrackKind::Video), Track::new(TrackKind::Audio)],
            markers: Vec::new(),
            range: None,
            snap_to: SnapSet::default(),
            zooms: Vec::new(),
            zooms_hidden: false,
            layouts: Vec::new(),
            custom_layouts: Vec::new(),
            export: None,
            youtube: None,
            language: None,
            background: None,
            safe_area: None,
            master_db: 0.0,
            ducking: Ducking::default(),
            extra: Default::default(),
        }
    }

    /// Effect keys from before effects had ids ("fx.<place>.<setting>"), named for their
    /// effects ("fx.<id>.<setting>").
    pub fn name_effect_keys(&mut self) {
        for c in self.tracks.iter_mut().flat_map(|t| t.clips.iter_mut()) {
            let old: Vec<String> = c.anim.keys().filter(|p| p.starts_with("fx.")).cloned().collect();
            for p in old {
                let Some((n, setting)) = p["fx.".len()..].split_once('.') else { continue };
                let Some(e) = n.parse::<usize>().ok().and_then(|n| c.effects.get(n)) else { continue };
                let named = format!("fx.{}.{setting}", e.id);
                if let Some(keys) = c.anim.remove(&p) {
                    c.anim.insert(named, keys);
                }
            }
        }
    }

    /// Its frame rate, exactly (29.97 as 30000/1001).
    pub fn rate(&self) -> crate::timecode::Rate {
        crate::timecode::Rate::of_fps(self.fps)
    }

    /// Sets its frame rate (and whether its timecode drops frames, where the rate can).
    pub fn set_rate(&mut self, rate: crate::timecode::Rate, drop_frame: bool) {
        self.fps = rate.fps();
        self.non_drop = rate.can_drop() && !drop_frame;
    }

    /// Whether its timecode drops frame numbers (29.97 and 59.94, unless set not to).
    pub fn drop_frame(&self) -> bool {
        self.rate().can_drop() && !self.non_drop
    }

    /// `ms` on the timeline as its timecode (`HH:MM:SS:FF`, `;` before the frames for drop
    /// frame).
    pub fn timecode(&self, ms: u64) -> String {
        self.rate().timecode(ms, self.drop_frame())
    }

    /// `ms` moved to the nearest frame's start on its timeline.
    pub fn snap_frame(&self, ms: u64) -> u64 {
        self.rate().snap(ms)
    }

    pub fn duration_ms(&self) -> u64 {
        self.tracks.iter().flat_map(|t| t.clips.iter().map(Clip::end_ms)).max().unwrap_or(0)
    }

    /// (track, clip) indices of a clip.
    pub fn find(&self, clip: Id) -> Option<(usize, usize)> {
        self.tracks.iter().enumerate().find_map(|(t, tr)| tr.clips.iter().position(|c| c.id == clip).map(|c| (t, c)))
    }

    pub fn clip(&self, id: Id) -> Option<&Clip> {
        self.find(id).map(|(t, c)| &self.tracks[t].clips[c])
    }

    pub fn clip_mut(&mut self, id: Id) -> Option<&mut Clip> {
        self.find(id).map(|(t, c)| &mut self.tracks[t].clips[c])
    }

    fn kind_for(m: &Media) -> TrackKind {
        if m.kind == MediaKind::Audio { TrackKind::Audio } else { TrackKind::Video }
    }

    /// A track of `kind` free over `start..end`, the preferred one first; a new one if none is
    /// (video tracks go above the others, audio tracks below).
    pub(crate) fn free_track(&mut self, kind: TrackKind, preferred: Option<usize>, start: u64, end: u64) -> usize {
        if let Some(p) =
            preferred.filter(|p| self.tracks.get(*p).is_some_and(|t| t.kind == kind && t.free(start, end, None)))
        {
            return p;
        }
        // the bottom-most free video track (the main one), the top-most free audio track
        let found = match kind {
            TrackKind::Video => {
                // (nor a privacy cut's covers' own track)
                let covers = |t: &Track| t.clips.iter().any(|c| c.cover.is_some());
                let free = |t: &Track| t.kind == kind && !t.is_guests() && !covers(t) && t.free(start, end, None);
                self.tracks.iter().rposition(free)
            }
            TrackKind::Audio => self.tracks.iter().position(|t| t.kind == kind && t.free(start, end, None)),
        };
        if let Some(i) = found {
            return i;
        }
        match kind {
            TrackKind::Video => {
                self.tracks.insert(0, Track::new(TrackKind::Video));
                0
            }
            TrackKind::Audio => {
                self.tracks.push(Track::new(TrackKind::Audio));
                self.tracks.len() - 1
            }
        }
    }

    /// Places an adjustment layer at `start` for `len` on the top free video track (a new one at
    /// the top if none is), so it applies to everything under it; its id.
    pub fn place_adjustment(&mut self, start: u64, len: u64) -> Id {
        let mut clip = Clip::new(Id::nil(), start, len.max(100));
        clip.adjustment = true;
        let t = match self.tracks.iter().position(|t| t.kind == TrackKind::Video && t.free(start, start + len, None)) {
            Some(0) => 0,
            _ => {
                self.tracks.insert(0, Track::new(TrackKind::Video));
                0
            }
        };
        let id = clip.id;
        self.tracks[t].clips.push(clip);
        self.tracks[t].sort();
        id
    }

    /// Places generated content (text, a shape) at `start` for `len` on the top free video track
    /// (a new one above if none is free); its id.
    pub fn place_content(&mut self, content: Content, start: u64, len: u64) -> Id {
        self.place_content_on(content, start, len, None)
    }

    /// A made picture placed on `track` when that's a video track free then, else as
    /// [`Sequence::place_content`] does.
    pub fn place_content_on(&mut self, content: Content, start: u64, len: u64, track: Option<usize>) -> Id {
        let mut clip = Clip::new(Id::nil(), start, len);
        clip.content = Some(content);
        let wanted = track.filter(|t| {
            self.tracks
                .get(*t)
                .is_some_and(|tr| tr.kind == TrackKind::Video && !tr.captions && tr.free(start, start + len, None))
        });
        // over the pictures: the top free video track
        let t = match wanted
            .or_else(|| self.tracks.iter().position(|t| t.kind == TrackKind::Video && t.free(start, start + len, None)))
        {
            Some(i) if wanted == Some(i) => i,
            Some(i) if !self.tracks[i].captions && self.tracks[i].clips.iter().all(|c| c.content.is_some()) => i,
            _ => {
                self.tracks.insert(0, Track::new(TrackKind::Video));
                0
            }
        };
        let id = clip.id;
        self.tracks[t].clips.push(clip);
        self.tracks[t].sort();
        id
    }

    /// The main track: the bottom video track (where the magnet keeps clips end to end).
    pub fn main_track(&self) -> Option<usize> {
        // (a remote guest's own picture track, under the take's, is never the main one)
        self.tracks.iter().rposition(|t| t.kind == TrackKind::Video && !t.is_guests())
    }

    /// Track `t`'s clips end to end from the start, in their order (the magnet).
    pub fn pack(&mut self, t: usize) {
        let Some(track) = self.tracks.get_mut(t) else { return };
        track.sort();
        let mut at = 0;
        for c in &mut track.clips {
            c.start_ms = at;
            at = c.end_ms();
        }
    }

    /// Whether the main track's clips are end to end from the start (nothing for the magnet to
    /// close). A main track with no clips counts as packed.
    pub fn main_is_packed(&self) -> bool {
        let Some(t) = self.main_track() else { return true };
        let mut at = 0;
        let mut clips: Vec<&Clip> = self.tracks[t].clips.iter().collect();
        clips.sort_by_key(|c| c.start_ms);
        clips.iter().all(|c| {
            let ok = c.start_ms == at;
            at = c.end_ms();
            ok
        })
    }

    /// The magnet: closes the gaps on the main track (its clips end to end from the start, in
    /// their order). What goes with a clip as it moves up: the clips linked with it and the
    /// clips on other tracks that start inside it (connected to it), each by as much. Locked
    /// tracks stay put (a locked main track isn't closed). Whether anything moved.
    pub fn close_main_gaps(&mut self) -> bool {
        let Some(main) = self.main_track().filter(|t| !self.tracks[*t].locked) else { return false };
        self.tracks[main].sort();
        // (clip, old start, old end, how far it moves up), for the clips that move
        let mut at = 0;
        let mut shifts: Vec<(Id, u64, u64, u64)> = Vec::new();
        for c in &self.tracks[main].clips {
            let by = c.start_ms.saturating_sub(at);
            if by > 0 {
                shifts.push((c.id, c.start_ms, c.end_ms(), by));
            }
            at += c.end_ms().saturating_sub(c.start_ms);
        }
        if shifts.is_empty() {
            return false;
        }
        let mut moves: std::collections::HashMap<Id, u64> = std::collections::HashMap::new();
        let mains: Vec<Id> = self.tracks[main].clips.iter().map(|c| c.id).collect();
        for (id, start, end, by) in &shifts {
            moves.insert(*id, *by);
            for (ti, t) in self.tracks.iter().enumerate() {
                if ti == main || t.locked {
                    continue;
                }
                // (a privacy cut's cover goes where the edit's end needs it: [`crate::covers`])
                for c in t.clips.iter().filter(|c| c.cover.is_none()) {
                    let linked = self.clip(*id).and_then(|m| m.link).is_some_and(|l| c.link == Some(l));
                    let inside = c.start_ms >= *start && c.start_ms < *end;
                    if (linked || inside) && !mains.contains(&c.id) {
                        moves.entry(c.id).or_insert(*by);
                    }
                }
            }
        }
        for t in &mut self.tracks {
            let mut floor = 0;
            for c in &mut t.clips {
                if let Some(by) = moves.get(&c.id) {
                    c.start_ms = c.start_ms.saturating_sub(*by).max(floor);
                }
                floor = floor.max(c.end_ms());
            }
            t.sort();
        }
        true
    }

    /// Cuts away what's before `at` of the clips under it (`only`: those clips; else every
    /// unlocked one). Their ids.
    pub fn delete_left(&mut self, at: u64, only: &[Id]) -> Vec<Id> {
        let under = self.under(at, only);
        only.iter().for_each(|c| self.act_on_cover(*c));
        for c in &under {
            self.cut_start(*c, at);
        }
        under
    }

    fn under(&self, at: u64, only: &[Id]) -> Vec<Id> {
        self.tracks
            .iter()
            .filter(|t| !t.locked)
            .flat_map(|t| t.clips.iter())
            .filter(|c| c.start_ms < at && at < c.end_ms() && (only.is_empty() || only.contains(&c.id)))
            .map(|c| c.id)
            .collect()
    }

    /// The canvas's cameras, A first: each medium shown by a clip marked as a take's camera, in
    /// the order the tracks show them (top first), then by when.
    pub fn cameras(&self) -> Vec<Id> {
        let mut out: Vec<(usize, u64, Id)> = Vec::new();
        for (ti, t) in self.tracks.iter().enumerate().filter(|(_, t)| t.kind == TrackKind::Video) {
            for c in t.clips.iter().filter(|c| c.role == Some(TakeRole::Camera)) {
                if !out.iter().any(|o| o.2 == c.media) {
                    out.push((ti, c.start_ms, c.media));
                }
            }
        }
        out.sort_by_key(|o| (o.0, o.1));
        out.into_iter().map(|o| o.2).collect()
    }

    /// The layout of your own called `id`.
    pub fn custom_layout(&self, id: Id) -> Option<&crate::edit::CustomLayout> {
        self.custom_layouts.iter().find(|c| c.id == id)
    }

    /// The clips linked with `clip` (itself included). A privacy cut's cover goes with the take
    /// it covers, but nothing goes with it: it's moved, trimmed and deleted on its own.
    pub fn linked(&self, clip: Id) -> Vec<Id> {
        let Some(link) = self.clip(clip).filter(|c| c.cover.is_none()).and_then(|c| c.link) else { return vec![clip] };
        self.tracks.iter().flat_map(|t| t.clips.iter()).filter(|c| c.link == Some(link)).map(|c| c.id).collect()
    }

    /// A point marker at `at`, or the one starting within `near` of it taken away.
    pub fn toggle_marker(&mut self, at: u64, near: u64) {
        match self.markers.iter().position(|m| m.at_ms.abs_diff(at) <= near) {
            Some(i) => {
                self.markers.remove(i);
            }
            None => self.add_marker(Marker::at(at)),
        }
    }

    /// Adds a marker, kept in time order.
    pub fn add_marker(&mut self, m: Marker) {
        let i = self.markers.partition_point(|o| o.at_ms <= m.at_ms);
        self.markers.insert(i, m);
    }

    /// The markers at or after `from` moved by `by` ms (a ripple: time taken out or put in
    /// there); those inside time taken out end up where it was taken from.
    pub fn shift_markers(&mut self, from: u64, by: i64) {
        for m in self.markers.iter_mut().filter(|m| m.at_ms >= from) {
            m.at_ms = (m.at_ms as i64 + by).max(from as i64) as u64;
        }
        self.markers.sort_by_key(|m| m.at_ms);
    }

    /// What "export between in and out" exports: its in and out marks (within it), or all of it.
    pub fn export_range(&self) -> (u64, u64) {
        let end = self.duration_ms();
        match self.range {
            Some((a, b)) if b.min(end) > a => (a, b.min(end)),
            _ => (0, end),
        }
    }

    /// Takes `ranges` (the clip's source time) out of a clip: what's left of it stays in order
    /// from its start, and the clips after it on its track move up to close the gaps. The
    /// timeline time taken out.
    pub fn cut_out(&mut self, clip: Id, ranges: &[(u64, u64)]) -> u64 {
        let mut removed = 0;
        // from the last range back: what's still to cut stays in the first piece, `clip`
        for &(a, b) in ranges.iter().rev() {
            let Some((t, _)) = self.find(clip) else { break };
            let piece = self.tracks[t].clips.iter().find(|c| c.id == clip).cloned().expect("found");
            let (a, b) = (a.max(piece.in_ms), b.min(piece.out_ms));
            if b <= a {
                continue;
            }
            let at = |s: u64| piece.start_ms + piece.rel_of((s - piece.in_ms) as f64).round() as u64;
            let (ta, tb) = (at(a), at(b).min(piece.end_ms()));
            // split out the middle and drop it
            let middle = if ta > piece.start_ms { self.split(clip, ta) } else { Some(clip) };
            let Some(middle) = middle else { continue };
            if tb < piece.end_ms() {
                self.split(middle, tb);
            }
            self.remove(middle);
            // what follows moves up, the markers with it
            for c in self.tracks[t].clips.iter_mut().filter(|c| c.start_ms >= tb) {
                c.start_ms -= tb - ta;
            }
            self.shift_markers(ta, -((tb - ta) as i64));
            removed += tb - ta;
            if middle == clip {
                break;
            }
        }
        removed
    }

    /// Captions: a text clip for each line (start, end, text) in `style` at `place`, on the captions track
    /// (made at the top, or emptied first). The track's index.
    pub fn set_captions(&mut self, lines: &[(u64, u64, String)], style: &TextStyle, place: Transform) -> usize {
        let timed: Vec<_> = lines.iter().map(|(a, b, t)| (*a, *b, t.clone(), Vec::new())).collect();
        self.set_captions_timed(&timed, style, place, crate::highlight::WordHighlight::default())
    }

    /// Captions with each line's words' timings (start, end, in the project's time), drawn with
    /// `highlight` for the word being said.
    pub fn set_captions_timed(
        &mut self,
        lines: &[crate::highlight::TimedLine],
        style: &TextStyle,
        place: Transform,
        highlight: crate::highlight::WordHighlight,
    ) -> usize {
        let t = match self.tracks.iter().position(|t| t.captions) {
            Some(t) => t,
            None => {
                let mut track = Track::new(TrackKind::Video);
                track.captions = true;
                self.tracks.insert(0, track);
                0
            }
        };
        let mut clips: Vec<Clip> = Vec::new();
        for (a, b, text, words) in lines {
            // never over the line before; at least 0.4 s on screen
            let a = (*a).max(clips.last().map_or(0, Clip::end_ms));
            let b = (*b).max(a + 400);
            let mut c = Clip::new(Id::nil(), a, b - a);
            c.content = Some(Content::Text(TextStyle { text: text.clone(), ..style.clone() }));
            c.transform = place;
            c.words = words
                .iter()
                .map(|(s, e)| (*s as i64 - a as i64, *e as i64 - a as i64))
                .map(|(s, e)| (s as i32, e as i32))
                .collect();
            c.highlight = highlight;
            clips.push(c);
        }
        // the gap before the next line closed, so they don't flicker
        for i in 1..clips.len() {
            let (start, end) = (clips[i].start_ms, clips[i - 1].end_ms());
            if start > end && start - end < 300 {
                clips[i - 1].out_ms += start - end;
            }
        }
        self.tracks[t].clips = clips;
        t
    }

    /// The caption style: white words in a dark box, low in the frame.
    pub fn caption_style(&self) -> (TextStyle, Transform) {
        let h = self.size.1 as f32;
        let style = TextStyle {
            text: String::new(),
            size: (h / 18.0).max(18.0),
            color: 0xFFFFFF,
            bold: true,
            align: 1,
            background: Some((0x000000, 0.6)),
            outline: None,
            width: self.size.0 as f32 * 0.8,
            font: None,
        };
        (style, Transform { y: h * 0.38, ..Transform::default() })
    }

    /// The clip just before `clip` on its track, if it ends where `clip` starts.
    pub fn before(&self, clip: Id) -> Option<&Clip> {
        let (t, c) = self.find(clip)?;
        let me = &self.tracks[t].clips[c];
        c.checked_sub(1).map(|p| &self.tracks[t].clips[p]).filter(|p| p.end_ms() == me.start_ms)
    }

    /// Moves a clip to `start` on `track` (same kind). False (and nothing moves) if it would
    /// overlap another clip there.
    pub fn move_clip(&mut self, clip: Id, track: usize, start: u64) -> bool {
        self.act_on_cover(clip);
        let Some((t, c)) = self.find(clip) else { return false };
        let Some(dest) = self.tracks.get(track) else { return false };
        let len = self.tracks[t].clips[c].len_ms();
        if dest.kind != self.tracks[t].kind || dest.locked || !dest.free(start, start + len, Some(clip)) {
            return false;
        }
        let mut moved = self.tracks[t].clips.remove(c);
        moved.start_ms = start;
        self.tracks[track].clips.push(moved);
        self.tracks[track].sort();
        true
    }

    /// Moves a clip's left edge to timeline time `at` (its in point follows), within its medium
    /// and its neighbours.
    pub fn trim_start(&mut self, clip: Id, at: u64) {
        self.act_on_cover(clip);
        self.cut_start(clip, at);
    }

    /// [`Sequence::trim_start`] by an edit that isn't of this clip in particular.
    fn cut_start(&mut self, clip: Id, at: u64) {
        let Some((t, c)) = self.find(clip) else { return };
        let prev_end = if c > 0 { self.tracks[t].clips[c - 1].end_ms() } else { 0 };
        let cl = &mut self.tracks[t].clips[c];
        let speed = cl.speed.max(0.05) as f64;
        let end = cl.end_ms();
        let was = cl.start_ms;
        // (one shorter than the shortest already gets no shorter)
        let last = end.saturating_sub(100).max(was);
        if cl.content.is_some() {
            // made pictures have no medium to run out of
            let at = at.clamp(prev_end, last);
            crate::covers::restarted(cl, cl.in_ms as i64 + ((at as i64 - was as i64) as f64 * speed).round() as i64);
            cl.start_ms = at;
            cl.in_ms = 0;
            cl.out_ms = ((end - at) as f64 * speed).round() as u64;
        } else {
            // the earliest the edge can go: the medium's start, the clip before (left of its
            // start a ramped clip plays at its first speed)
            let first = cl.speed_at_rel(0.0);
            let earliest = cl.start_ms.saturating_sub((cl.in_ms as f64 / first) as u64).max(prev_end);
            let at = at.clamp(earliest, last);
            let in_ms = if at >= cl.start_ms {
                cl.in_ms as i64 + cl.advance((at - cl.start_ms) as f64) as i64
            } else {
                cl.in_ms as i64 - ((cl.start_ms - at) as f64 * first) as i64
            };
            cl.in_ms = in_ms.max(0) as u64;
            cl.start_ms = at;
        }
        // keyframes stay where they were on the timeline
        let moved = cl.start_ms as i64 - was as i64;
        for k in &mut cl.keyframes {
            k.at_ms = (k.at_ms as i64 - moved).max(0) as u64;
        }
        for k in &mut cl.volume_keys {
            k.at_ms = (k.at_ms as i64 - moved).max(0) as u64;
        }
        cl.shift_keys(-moved);
    }

    /// Cuts a clip at timeline time `at`: the second half becomes a clip of its own (its id).
    pub fn split(&mut self, clip: Id, at: u64) -> Option<Id> {
        let (t, c) = self.find(clip)?;
        let cl = self.tracks[t].clips[c].clone();
        let s = cl.source_at(at).filter(|_| at > cl.start_ms)?;
        // keyframes on either side of the cut, with the transform at the cut on both
        let cut = at - cl.start_ms;
        let here = cl.transform_at(at);
        let (mut before, mut after) = (Vec::new(), Vec::new());
        if !cl.keyframes.is_empty() {
            before = cl.keyframes.iter().filter(|k| k.at_ms < cut).copied().collect();
            before.push(Keyframe { at_ms: cut, transform: here });
            after.push(Keyframe { at_ms: 0, transform: here });
            after.extend(
                cl.keyframes
                    .iter()
                    .filter(|k| k.at_ms > cut)
                    .map(|k| Keyframe { at_ms: k.at_ms - cut, transform: k.transform }),
            );
        }
        let loud = cl.volume_at(at);
        let (mut vbefore, mut vafter) = (Vec::new(), Vec::new());
        if !cl.volume_keys.is_empty() {
            vbefore = cl.volume_keys.iter().filter(|k| k.at_ms < cut).copied().collect();
            vbefore.push(VolumeKey { at_ms: cut, volume: loud, bend: 0.0 });
            // (the part of a bent segment after the cut: the bend that matches it halfway; the
            // part before it is the same curve, so its key keeps its bend)
            let bend = match cl.volume_keys.iter().rposition(|k| k.at_ms < cut) {
                Some(i) if i + 1 < cl.volume_keys.len() && cl.volume_keys[i].bend != 0.0 => {
                    let (a, b) = (cl.volume_keys[i], cl.volume_keys[i + 1]);
                    let xc = (cut - a.at_ms) as f32 / (b.at_ms - a.at_ms).max(1) as f32;
                    let (yc, ym) = (bend_curve(xc, a.bend), bend_curve(xc + (1.0 - xc) * 0.5, a.bend));
                    let f = ((ym - yc) / (1.0 - yc).max(1e-6)).clamp(1e-4, 1.0 - 1e-4);
                    ((f.ln() / 0.5f32.ln()).log2() / 2.5).clamp(-1.0, 1.0)
                }
                _ => 0.0,
            };
            vafter.push(VolumeKey { at_ms: 0, volume: loud, bend });
            vafter.extend(
                cl.volume_keys.iter().filter(|k| k.at_ms > cut).map(|k| VolumeKey { at_ms: k.at_ms - cut, ..*k }),
            );
        }
        let (abefore, aafter) = cl.split_keys(cut);
        let first = &mut self.tracks[t].clips[c];
        first.out_ms = s;
        first.keyframes = before;
        first.volume_keys = vbefore;
        first.anim = abefore;
        // a fade (and an animation in or out) belongs to the end it was on
        first.fade_out_ms = 0;
        first.motion.exit = None;
        // a transition belongs to the cut it was on: the first half's start
        let second = Clip {
            id: Id::new(),
            start_ms: at,
            in_ms: s,
            keyframes: after,
            volume_keys: vafter,
            anim: aafter,
            transition: None,
            fade_in_ms: 0,
            motion: crate::motion::Motions { enter: None, ..cl.motion },
            words: cl
                .words
                .iter()
                .map(|(a, b)| (a - (at - cl.start_ms) as i32, b - (at - cl.start_ms) as i32))
                .collect(),
            ..cl
        };
        let id = second.id;
        self.tracks[t].clips.insert(c + 1, second);
        Some(id)
    }

    /// Cuts every unlocked clip under the playhead (CapCut's split with nothing selected).
    pub fn split_all(&mut self, at: u64) -> Vec<Id> {
        let under: Vec<Id> = self
            .tracks
            .iter()
            .filter(|t| !t.locked)
            .flat_map(|t| t.clips.iter().filter(|c| c.start_ms < at && at < c.end_ms()).map(|c| c.id))
            .collect();
        under.into_iter().filter_map(|c| self.split(c, at)).collect()
    }

    /// Sets a clip's speed (its length follows). False if it would then run into the next clip.
    pub fn set_speed(&mut self, clip: Id, speed: f32) -> bool {
        let Some((t, c)) = self.find(clip) else { return false };
        let mut changed = self.tracks[t].clips[c].clone();
        changed.speed = speed.clamp(0.1, 16.0);
        let next = self.tracks[t].clips.get(c + 1).map_or(u64::MAX, |n| n.start_ms);
        if changed.end_ms() > next {
            return false;
        }
        self.tracks[t].clips[c] = changed;
        true
    }

    /// Takes a clip away.
    pub fn remove(&mut self, clip: Id) {
        self.act_on_cover(clip);
        self.take_out(clip);
    }

    /// [`Sequence::remove`] by an edit that isn't of this clip in particular.
    pub(crate) fn take_out(&mut self, clip: Id) {
        if let Some((t, c)) = self.find(clip) {
            self.tracks[t].clips.remove(c);
        }
    }

    /// Removes empty tracks beyond one of each kind.
    pub fn tidy(&mut self) {
        for kind in [TrackKind::Video, TrackKind::Audio] {
            while self.tracks.iter().filter(|t| t.kind == kind).count() > 1 {
                let Some(i) = self.tracks.iter().position(|t| t.kind == kind && t.clips.is_empty()) else { break };
                self.tracks.remove(i);
            }
        }
    }

    /// Times things snap to: every clip's edges, and the start.
    pub fn snap_points(&self, except: Option<Id>) -> Vec<u64> {
        let mut v: Vec<u64> = self
            .tracks
            .iter()
            .flat_map(|t| t.clips.iter().filter(|c| Some(c.id) != except).flat_map(|c| [c.start_ms, c.end_ms()]))
            .collect();
        v.push(0);
        v.sort();
        v.dedup();
        v
    }

    /// The times a drag may snap to under `set` (clip edges and the start; markers and their
    /// ends, clip markers too; the in and out marks; the playhead `at`), nearest first by the
    /// caller. `except` leaves one clip's own edges out.
    pub fn snap_targets(&self, except: Option<Id>, set: SnapSet, playhead: u64) -> Vec<SnapPoint> {
        let mut v = Vec::new();
        if set.clip_edges {
            v.push(SnapPoint { at: 0, kind: SnapKind::ClipEdge });
            for c in self.tracks.iter().flat_map(|t| t.clips.iter()).filter(|c| Some(c.id) != except) {
                v.push(SnapPoint { at: c.start_ms, kind: SnapKind::ClipEdge });
                v.push(SnapPoint { at: c.end_ms(), kind: SnapKind::ClipEdge });
            }
        }
        if set.markers {
            for m in &self.markers {
                v.push(SnapPoint { at: m.at_ms, kind: SnapKind::Marker(m.name.clone()) });
                if m.len_ms > 0 {
                    v.push(SnapPoint { at: m.end_ms(), kind: SnapKind::Marker(m.name.clone()) });
                }
            }
            for c in self.tracks.iter().flat_map(|t| t.clips.iter()) {
                for m in &c.markers {
                    if let Some(at) = c.marker_time(m) {
                        v.push(SnapPoint { at, kind: SnapKind::Marker(m.name.clone()) });
                    }
                }
            }
        }
        if let (true, Some((a, b))) = (set.in_out, self.range) {
            v.push(SnapPoint { at: a, kind: SnapKind::In });
            v.push(SnapPoint { at: b, kind: SnapKind::Out });
        }
        if set.playhead {
            v.push(SnapPoint { at: playhead, kind: SnapKind::Playhead });
        }
        v
    }

    /// Track `tr`'s pictures are drawn: a video track not hidden and, while any video track is
    /// soloed, soloed itself.
    /// A privacy cut's cover is drawn whatever is soloed: it hides, it isn't a picture.
    pub fn picture_shown(&self, tr: &Track) -> bool {
        tr.kind == TrackKind::Video
            && !tr.hidden
            && (tr.solo
                || tr.clips.iter().any(|c| c.cover.is_some())
                || !self.tracks.iter().any(|t| t.kind == TrackKind::Video && t.solo))
    }

    /// The tracks whose pictures are drawn ([`Sequence::picture_shown`]), in order, with their places. For
    /// going through them all: whether any is soloed is looked at once, not again for each (a long
    /// recording's scenes make a thousand tracks).
    pub fn pictured(&self) -> impl DoubleEndedIterator<Item = (usize, &Track)> {
        let solo = self.tracks.iter().any(|t| t.kind == TrackKind::Video && t.solo);
        self.tracks.iter().enumerate().filter(move |(_, tr)| {
            tr.kind == TrackKind::Video
                && !tr.hidden
                && (!solo || tr.solo || tr.clips.iter().any(|c| c.cover.is_some()))
        })
    }

    /// The clips drawn at `t`: the one showing on each of those tracks, in order.
    pub fn pictured_at(&self, t: u64) -> impl Iterator<Item = &Clip> {
        self.pictured().filter_map(move |(_, tr)| tr.clips.iter().find(|c| c.start_ms <= t && t < c.end_ms()))
    }

    /// The video clips showing at `t`, back to front, with their track.
    pub fn video_at(&self, t: u64) -> Vec<(usize, &Clip)> {
        let mut out: Vec<(usize, &Clip)> = self
            .pictured()
            .filter_map(|(i, tr)| tr.clips.iter().find(|c| c.start_ms <= t && t < c.end_ms()).map(|c| (i, c)))
            .collect();
        // the top track (index 0) is in front: drawn last
        out.reverse();
        out
    }
}

impl SeqMut<'_> {
    /// Places a part at `start` (made content lasting `len`): a medium as [`Sequence::place`]
    /// does, made content over the pictures; in its box when it has one. The clip's id.
    pub fn place_part(&mut self, part: Part, start: u64, len: u64, track: Option<usize>) -> Option<Id> {
        let (w, h) = (self.size.0 as f32, self.size.1 as f32);
        match (part.media, part.content) {
            (Some(m), _) => {
                let id = self.add_media(m);
                let c = self.place(id, start, track)?;
                if let Some(p) = part.place {
                    let tr = self.transform_for(self.media(id), None, p);
                    self.clip_mut(c)?.transform = tr;
                }
                Some(c)
            }
            (None, Some(mut content)) => {
                // its sizes from the canvas's pixels to the sequence's
                let k = part.place.map_or(1.0, |p| h / p.canvas.1.max(1) as f32);
                match &mut content {
                    Content::Text(t) => {
                        t.size *= k;
                        t.width *= k;
                    }
                    Content::Shape(sh) => {
                        sh.width *= k;
                        sh.height *= k;
                        sh.radius *= k;
                    }
                }
                let c = self.place_content_on(content, start, len.max(500), track);
                if let Some(p) = part.place {
                    let tr = Transform {
                        x: (p.x + p.w / 2.0) * w - w / 2.0,
                        y: (p.y + p.h / 2.0) * h - h / 2.0,
                        scale: 1.0,
                        rotation: p.rotation,
                        opacity: p.opacity,
                    };
                    self.clip_mut(c)?.transform = tr;
                }
                Some(c)
            }
            _ => None,
        }
    }

    /// Adds the parts of one thing (a Library item's media; a studio_take's picture, layers and
    /// sounds, from [`Media::studio_take_layout`]): the first at `at` (on `track` if it's free
    /// there), or at the main track's end; every other part from the same moment. Made layers
    /// last as long as the longest part. A studio_take's look is `look_dir/<item>.json` when
    /// given (a workspace keeps them there). Each video's sound goes on an audio track of its own
    /// (muted where the scene had it muted); a studio_take without a scene shows its second picture
    /// small, bottom right; the parts are linked. The clips placed.
    pub fn add_parts(
        &mut self,
        parts: Vec<Part>,
        at: Option<u64>,
        track: Option<usize>,
        look_dir: Option<&Path>,
    ) -> Vec<Id> {
        // a raw recording's guests' files: each at its own time, on tracks of their own
        // (crate::guests), after the take's own parts
        // (only with the recording they're of: a guest's file on its own goes where it's put)
        let is_guests = |p: &Part| p.media.as_ref().is_some_and(|m| m.guest().is_some());
        let take_folder = parts.iter().find_map(|p| p.media.as_ref()?.take_folder());
        // (a raw recording's guests line up with it even when it brought nothing else, a show of
        // only remote guests)
        let with_host = parts.iter().any(|p| !is_guests(p)) || take_folder.is_some();
        let kept_folder = take_folder.clone();
        let (guests, parts): (Vec<Part>, Vec<Part>) = parts.into_iter().partition(|p| with_host && is_guests(p));
        let len = parts.iter().filter_map(|p| p.media.as_ref()).map(|m| m.duration_ms).max().unwrap_or(5_000);
        // a raw recording's timeline: everything from where it's put (else the main track's end),
        // each object at its own times
        let timed = parts.iter().any(|p| !p.spans.is_empty());
        // (into an empty sequence: its empty starting tracks give way to the take's own)
        let empty = self.tracks.iter().all(|t| t.clips.is_empty());
        let fresh = timed && empty;
        // (nothing in it was made by the old rules)
        if empty && self.zooms.is_empty() {
            self.version = SEQUENCE_VERSION;
        }
        let unused: Vec<Id> = if fresh { self.tracks.iter().map(|t| t.id).collect() } else { Vec::new() };
        let mut start: Option<u64> = timed.then(|| {
            at.unwrap_or_else(|| {
                self.main_track().and_then(|t| self.tracks[t].clips.last().map(Clip::end_ms)).unwrap_or(0)
            })
        });
        let mut pictures = 0;
        let mut placed_all: Vec<Id> = Vec::new();
        // the screens whose zooms go on the canvas, once the cameras they name are there too
        let mut to_canvas: Vec<Id> = Vec::new();
        // (as scenes, a switch's transition is the timeline's own, not each object's fade)
        let folds = timed
            && self.compounds.can_push()
            && kept_folder
                .as_ref()
                .and_then(|f| lightair_store::raw_timeline::Timeline::read(f))
                .is_some_and(|t| !t.visits(|_| None).is_empty());
        for mut part in parts {
            if folds {
                part.spans.iter_mut().for_each(|s| (s.fade_in_ms, s.fade_out_ms) = (0, 0));
            }
            if let Some(m) = &mut part.media
                && m.studio_take.is_some()
                && let (Some(dir), Some(item)) = (look_dir, m.item)
            {
                let look = dir.join(format!("{item}.json"));
                match m.screen.as_ref().map(|s| s.recorded) {
                    None => m.look = Some(look),
                    // (from before takes kept their screens' looks: as it was made to look since)
                    Some(false) if let Ok(edit) = crate::edit::Edit::load(&look) => {
                        crate::raw_layout::looks_as(&mut part, &edit)
                    }
                    Some(_) => {}
                }
            }
            if !part.spans.is_empty()
                && let Some(t) = start
            {
                let on_canvas = part.zooms_on_canvas;
                let placed = self.place_timed(part, t);
                if on_canvas {
                    to_canvas.extend(&placed);
                }
                placed_all.extend(placed);
                continue;
            }
            let screen = part.media.as_ref().is_some_and(|m| m.screen.is_some()).then(|| part.zooms.take());
            let video = part.media.as_ref().is_some_and(|m| m.kind == MediaKind::Video);
            let unplaced = part.place.is_none();
            let quiet = part.mute_own_sound;
            let part_canvas = part.zooms_on_canvas;
            let placed = match start {
                Some(t) => self.place_part(part, t, len, None),
                // the first: where it was dropped (or the main track's end)
                None => match part.media.take() {
                    Some(m) => {
                        let id = self.add_media(m);
                        let c = match at {
                            Some(t) => self.place(id, t, track),
                            None => self.append(id),
                        };
                        if let (Some(c), Some(p)) = (c, part.place) {
                            let tr = self.transform_for(self.media(id), None, p);
                            if let Some(cl) = self.clip_mut(c) {
                                cl.transform = tr;
                            }
                        }
                        c
                    }
                    None => self.place_part(part, at.unwrap_or(0), len, track),
                },
            };
            let Some(c) = placed else { continue };
            if start.is_none() {
                start = self.clip(c).map(|c| c.start_ms);
            }
            placed_all.push(c);
            if let Some(zooms) = screen {
                self.place_screen(&[c], zooms);
                if part_canvas {
                    to_canvas.push(c);
                }
            }
            // a video's sound on an audio track of its own, linked (one per audio track of its file)
            let sounds = self.detach_sounds(c);
            if quiet {
                for a in &sounds {
                    if let Some(a) = self.clip_mut(*a) {
                        a.muted = true;
                    }
                }
            }
            placed_all.extend(sounds);
            // a studio_take without a scene: its second picture (the camera beside the screen)
            // small, bottom right
            if video && unplaced {
                pictures += 1;
                if pictures > 1 {
                    let (w, h) = (self.size.0 as f32, self.size.1 as f32);
                    if let Some(cl) = self.clip_mut(c) {
                        cl.transform = Transform { x: w * 0.34, y: h * 0.31, scale: 0.25, ..Transform::default() };
                    }
                }
            }
        }
        if !guests.is_empty() {
            let from = start.unwrap_or(at.unwrap_or(0));
            let host = placed_all.clone();
            let pauses = take_folder.as_deref().map(lightair_store::raw_guests::pauses).unwrap_or_default();
            let mut theirs = self.place_guests(guests, from, &host, &pauses);
            // where their object was on air
            if let Some(folder) = &take_folder {
                let cut = self.place_guest_pictures(folder, &theirs);
                theirs.extend(cut);
            }
            placed_all.extend(theirs);
        }
        self.tracks.retain(|t| !(unused.contains(&t.id) && t.clips.is_empty()));
        // a raw recording's privacy cuts, over everything: what viewers saw instead
        if let Some(folder) = &take_folder {
            let from = start.unwrap_or(at.unwrap_or(0));
            let pictured = |c: &&Clip| placed_all.contains(&c.id);
            let end = self
                .tracks
                .iter()
                .filter(|t| t.kind == TrackKind::Video)
                .flat_map(|t| t.clips.iter().filter(pictured))
                .map(Clip::end_ms)
                .max();
            if let Some(end) = end.filter(|e| *e > from) {
                placed_all.extend(self.cover_take(folder, from, end - from));
            }
        }
        // a studio_take's camera recordings are its camera (the layouts track arranges them)
        self.mark_take_cameras(&placed_all);
        for screen in to_canvas {
            self.zooms_to_canvas(screen, None);
        }
        // an unbaked sound file's track plays it as its strip did live
        self.apply_take_strips(&placed_all);
        // a raw recording's bus, mix and master files: in the project, not on the timeline
        if let Some(folder) = take_folder {
            for m in Media::raw_extras(&folder) {
                if !self.media.iter().any(|have| have.path == m.path) {
                    self.add_media(m);
                }
            }
        }
        // a raw recording opens as its scenes
        if let Some(scenes) = kept_folder
            .filter(|_| folds)
            .and_then(|f| self.fold_take(&f, start.unwrap_or(at.unwrap_or(0)), &placed_all))
        {
            return scenes;
        }
        // the parts of one thing go together (linkage)
        if placed_all.len() > 1 {
            let link = Id::new();
            for c in &placed_all {
                if let Some(c) = self.clip_mut(*c) {
                    c.link = Some(link);
                }
            }
        }
        placed_all
    }

    /// Of `clips`, those playing a raw recording's unbaked sound file (its `take.json` entry has
    /// the strip's settings, Bake off): their tracks take those settings (trim, polarity, mono,
    /// sync offset, fader, pan and effects), so the clean file plays as it was heard live and
    /// stays editable. Baked files' tracks are left as they are.
    fn apply_take_strips(&mut self, clips: &[Id]) {
        let folder = clips.iter().find_map(|c| self.media(self.clip(*c)?.media)?.take_folder());
        let Some(folder) = folder else { return };
        let take: serde_json::Value = std::fs::read(folder.join("take.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let strips: Vec<(PathBuf, &serde_json::Value)> = take["audio_tracks"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|a| a["strip"].is_object())
            .filter_map(|a| Some((folder.join(a["file"].as_str()?), &a["strip"])))
            .collect();
        for c in clips {
            let Some(path) = self.clip(*c).and_then(|c| self.media(c.media)).map(|m| m.path.clone()) else { continue };
            let Some((_, strip)) = strips.iter().find(|(f, _)| *f == path) else { continue };
            let Some(t) = self.tracks.iter_mut().find(|t| t.clips.iter().any(|x| x.id == *c)) else { continue };
            let num = |k: &str| strip[k].as_f64().unwrap_or(0.0) as f32;
            t.trim_db = num("trim_db");
            t.invert = strip["invert"].as_bool().unwrap_or(false);
            t.mono = strip["mono"].as_bool().unwrap_or(false);
            t.sync_ms = strip["sync_ms"].as_i64().unwrap_or(0) as i32;
            t.gain_db = num("volume_db");
            t.pan = num("pan");
            t.audio_effects = strip["effects"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|e| {
                    Some(ClipEffect {
                        id: serde_json::from_value(e["id"].clone()).unwrap_or_else(|_| Id::new()),
                        kind: e["kind"].as_str()?.to_string(),
                        settings: e["settings"].as_object().cloned().unwrap_or_default(),
                        on: e["enabled"].as_bool().unwrap_or(true),
                    })
                })
                .collect();
        }
    }

    /// Of `clips`, those playing a studio_take's camera recording (its `take.json` says
    /// `"kind": "camera"`) when a studio_take is among them: given [`TakeRole::Camera`].
    pub(crate) fn mark_take_cameras(&mut self, clips: &[Id]) {
        let folder = clips.iter().find_map(|c| self.media(self.clip(*c)?.media)?.take_folder());
        let Some(folder) = folder else { return };
        let take: serde_json::Value = std::fs::read(folder.join("take.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        // each camera's background and its other effects as they were live: those the Editor
        // draws (the catalog's shader effects, Live's own) come as the same effects
        type Camera = (PathBuf, Option<CamBackground>, Vec<ClipEffect>);
        let cameras: Vec<Camera> = take["video"]
            .as_array()
            .into_iter()
            .flatten()
            // (a remote guest as on air is a camera too, when their own recording isn't here)
            .filter(|v| matches!(v["kind"].as_str(), Some("camera" | "guest")))
            .filter_map(|v| {
                let effects = v["effects"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|e| {
                        // (the catalog's shaders, and the Studio's colour grade, beauty and relight:
                        // drawn alike)
                        let kind = e["kind"].as_str().filter(|k| {
                            k.starts_with("fx.")
                                || *k == crate::studio_grade::KIND
                                || crate::looks::FACE_LOOKS.contains(k)
                        })?;
                        let mut fx = ClipEffect::new(kind, e["settings"].as_object().cloned().unwrap_or_default());
                        fx.on = e["on"].as_bool().unwrap_or(true);
                        Some(fx)
                    })
                    .collect();
                v["file"].as_str().map(|f| (folder.join(f), CamBackground::of_take(v), effects))
            })
            .collect();
        for c in clips {
            let camera = self
                .clip(*c)
                .and_then(|cl| self.media(cl.media))
                .filter(|m| m.kind == MediaKind::Video)
                .and_then(|m| cameras.iter().find(|(path, _, _)| *path == m.path))
                .map(|(_, background, effects)| (background.clone(), effects.clone()));
            if let Some((background, effects)) = camera
                && let Some(cl) = self.clip_mut(*c)
            {
                cl.role = Some(TakeRole::Camera);
                cl.background = background;
                // (its Face blur is there already)
                if cl.effects.iter().all(|e| e.kind == crate::face_blur::KIND) {
                    cl.effects.splice(0..0, effects);
                }
            }
        }
    }

    /// Places all of a medium at `start` (on `track` if it's free there); the new clip's id.
    pub fn place(&mut self, media: Id, start: u64, track: Option<usize>) -> Option<Id> {
        let m = self.media(media)?.clone();
        let len = if m.kind == MediaKind::Image { 5_000 } else { m.duration_ms.max(1) };
        let mut clip = Clip::new(media, start, len);
        // (a take's file on its own: its faces hidden as they were live)
        clip.effects.extend(crate::face_blur::was_on(&m));
        let t = self.free_track(Sequence::kind_for(&m), track, start, start + len);
        let id = clip.id;
        self.tracks[t].clips.push(clip);
        self.tracks[t].sort();
        Some(id)
    }

    /// Places a medium at the end of the main track (the bottom video track, or the first audio
    /// track for sound).
    pub fn append(&mut self, media: Id) -> Option<Id> {
        let kind = Sequence::kind_for(self.media(media)?);
        let t = match kind {
            TrackKind::Video => self.main_track(),
            TrackKind::Audio => self.tracks.iter().position(|t| t.kind == kind),
        };
        let end = t.and_then(|t| self.tracks[t].clips.last().map(Clip::end_ms)).unwrap_or(0);
        self.place(media, end, t)
    }

    /// A video clip's sound as clips of their own, one per audio track of its file, each on an
    /// audio track of its own, linked (the video clip muted). Their ids.
    pub fn detach_sounds(&mut self, clip: Id) -> Vec<Id> {
        let tracks = self
            .clip(clip)
            .and_then(|c| self.media(c.media))
            .map_or(0, |m| if m.audio.iter().any(|f| *f != m.path) { 0 } else { m.tracks.len() });
        if tracks < 2 {
            return self.detach_sound(clip).into_iter().collect();
        }
        let mut made = Vec::new();
        for n in 0..tracks as u32 {
            // the video stays as it was until the last one is apart
            if let Some(c) = self.clip_mut(clip) {
                c.muted = false;
            }
            if let Some(id) = self.detach_sound(clip) {
                if let Some(c) = self.clip_mut(id) {
                    c.stream = Some(n);
                }
                made.push(id);
            }
        }
        made
    }

    /// A video clip's sound as a clip of its own on an audio track (the video clip muted). The
    /// new clip's id; `None` for clips without sound.
    pub fn detach_sound(&mut self, clip: Id) -> Option<Id> {
        let (t, c) = self.find(clip)?;
        let cl = self.tracks[t].clips[c].clone();
        let m = self.media(cl.media)?;
        if self.tracks[t].kind != TrackKind::Video || cl.content.is_some() || m.audio.is_empty() || cl.muted {
            return None;
        }
        let at = self.free_track(TrackKind::Audio, None, cl.start_ms, cl.end_ms());
        let sound = Clip {
            id: Id::new(),
            transform: Transform::default(),
            transition: None,
            filter: Filter::default(),
            keyframes: Vec::new(),
            anim: Default::default(),
            hidden: Vec::new(),
            effects: Vec::new(),
            crop: (0.0, 0.0, 0.0, 0.0),
            flip_h: false,
            flip_v: false,
            link: Some(cl.link.unwrap_or(cl.id)),
            motion: Default::default(),
            blend: BlendMode::Normal,
            key: None,
            masks: Vec::new(),
            tilt: (0.0, 0.0),
            grade: None,
            role: None,
            background: None,
            zooms: Vec::new(),
            zooms_gone: Vec::new(),
            shrinks: None,
            ..cl
        };
        let id = sound.id;
        self.tracks[at].clips.push(sound);
        self.tracks[at].sort();
        if let Some(v) = self.clip_mut(clip) {
            // its fades stay: they're its picture's too; it and its sound go together
            v.link = Some(v.link.unwrap_or(clip));
            v.muted = true;
            v.volume_keys.clear();
            v.voice = None;
            v.audio_effects.clear();
        }
        Some(id)
    }

    /// Moves a clip's right edge to timeline time `at` (its out point follows), within its medium
    /// (images stretch freely) and the clip after.
    pub fn trim_end(&mut self, clip: Id, at: u64) {
        self.act_on_cover(clip);
        self.cut_end(clip, at);
    }

    /// [`SeqMut::trim_end`] by an edit that isn't of this clip in particular.
    fn cut_end(&mut self, clip: Id, at: u64) {
        let Some((t, c)) = self.find(clip) else { return };
        let next_start = self.tracks[t].clips.get(c + 1).map_or(u64::MAX, |n| n.start_ms);
        let media = self.tracks[t].clips[c].media;
        let compound = self.tracks[t].clips[c].compound.and_then(|id| self.compounds.iter().find(|k| k.id == id));
        let (limit, image) = match compound {
            Some(k) => (k.sequence.duration_ms(), false),
            None => self.media(media).map_or((u64::MAX, false), |m| (m.duration_ms, m.kind == MediaKind::Image)),
        };
        let cl = &mut self.tracks[t].clips[c];
        // (one shorter than the shortest already gets no shorter)
        let first = (cl.start_ms + 100).min(cl.end_ms());
        let at = at.clamp(first, next_start.max(first));
        let out = cl.in_ms + cl.advance((at - cl.start_ms) as f64) as u64;
        cl.out_ms = if image { out } else { out.min(limit) };
    }

    /// Cuts away what's after `at` of the clips under it.
    pub fn delete_right(&mut self, at: u64, only: &[Id]) -> Vec<Id> {
        let under = self.under(at, only);
        only.iter().for_each(|c| self.act_on_cover(*c));
        for c in &under {
            self.cut_end(*c, at);
        }
        under
    }

    /// Moves the studio_takes' own zooms (their look's, or as edited on them) onto the zoom track,
    /// through each of their clips on the picture tracks, so the zoom track is where every zoom is
    /// (a take's camera then zooms no more: its zooms are left empty). Zooms that would overlap
    /// one already on the track are left out; a take whose folder isn't here keeps its own. Whether
    /// anything changed.
    pub fn absorb_take_zooms(&mut self) -> bool {
        let mut changed = false;
        let takes: Vec<Id> = self
            .media
            .iter()
            // a take not on this device yet keeps its own (its look can't be read)
            .filter(|m| {
                m.fills_frame()
                    && m.studio_take.as_ref().is_some_and(|f| f.is_dir())
                    && m.zooms.as_ref().is_none_or(|z| !z.is_empty())
            })
            .map(|m| m.id)
            .collect();
        for id in takes {
            let Some(m) = self.media(id).cloned() else { continue };
            let own = m.zooms.clone().unwrap_or_else(|| take_look_zooms(&m));
            let clips: Vec<Clip> = self
                .tracks
                .iter()
                .filter(|t| t.kind == TrackKind::Video)
                .flat_map(|t| t.clips.iter())
                .filter(|c| c.media == id && c.content.is_none())
                .cloned()
                .collect();
            for c in &clips {
                for z in &own {
                    let (s0, s1) = (z.start_ms.max(c.in_ms), z.end_ms.min(c.out_ms));
                    if s1 <= s0 {
                        continue;
                    }
                    let at = |s: u64| c.start_ms + c.rel_of((s - c.in_ms) as f64) as u64;
                    let (a, b) = (at(s0), at(s1));
                    if self.zooms.iter().any(|o| a < o.end_ms && o.start_ms < b) {
                        continue;
                    }
                    self.zooms.push(crate::edit::Zoom { start_ms: a, end_ms: b, ..z.clone() });
                }
            }
            self.zooms.sort_by_key(|z| z.start_ms);
            if let Some(m) = self.media.iter_mut().find(|m| m.id == id) {
                m.zooms = Some(Vec::new());
            }
            changed = true;
        }
        changed
    }
}

/// A sequence with the media it draws from: one canvas of a project (its sequence, and the
/// project's media, which every canvas shares). It reads as the sequence (it derefs to it);
/// what needs the media (a clip's file, its sound, its proxy) is here. What the renderer, the
/// mix and the export take.
#[derive(Debug, Clone, Copy)]
pub struct SeqRef<'a> {
    pub media: &'a [Media],
    pub seq: &'a Sequence,
    /// The project's compounds, which its compound clips play.
    pub compounds: &'a [Canvas],
    /// The project's multicams, which its multicam cuts play.
    pub multicams: &'a [crate::multicam::Multicam],
    /// The project's variables, and the values shown now: what the renderer fills bindings and
    /// `{{ }}` with ([`crate::variables`]).
    pub variables: &'a [Variable],
    pub values: &'a BTreeMap<String, serde_json::Value>,
}

/// No values.
pub(crate) static NO_VALUES: BTreeMap<String, serde_json::Value> = BTreeMap::new();

impl<'a> SeqRef<'a> {
    pub fn new(media: &'a [Media], seq: &'a Sequence) -> SeqRef<'a> {
        SeqRef { media, seq, compounds: &[], multicams: &[], variables: &[], values: &NO_VALUES }
    }

    /// It, filled with the project's `variables` and the `values` shown now.
    pub fn with_values(self, variables: &'a [Variable], values: &'a BTreeMap<String, serde_json::Value>) -> SeqRef<'a> {
        SeqRef { variables, values, ..self }
    }

    /// It, its compound clips playing `compounds`.
    pub fn with_compounds(self, compounds: &'a [Canvas]) -> SeqRef<'a> {
        SeqRef { compounds, ..self }
    }

    /// It, its multicam cuts playing `multicams`.
    pub fn with_multicams(self, multicams: &'a [crate::multicam::Multicam]) -> SeqRef<'a> {
        SeqRef { multicams, ..self }
    }

    pub fn compound(&self, id: Id) -> Option<&'a Canvas> {
        self.compounds.iter().find(|c| c.id == id)
    }

    /// A compound's sequence, with the same media and compounds.
    pub fn nested(&self, id: Id) -> Option<SeqRef<'a>> {
        Some(SeqRef { seq: &self.compound(id)?.sequence, ..*self })
    }

    pub fn media(&self, id: Id) -> Option<&'a Media> {
        media_of(self.media, id)
    }

    /// The media its clips use, each once, in the media's order.
    pub fn media_used(&self) -> Vec<&'a Media> {
        let used: Vec<Id> = self.seq.tracks.iter().flat_map(|t| t.clips.iter().map(|c| c.media)).collect();
        self.media.iter().filter(|m| used.contains(&m.id)).collect()
    }
}

impl std::ops::Deref for SeqRef<'_> {
    type Target = Sequence;

    fn deref(&self) -> &Sequence {
        self.seq
    }
}

/// The project's compounds as a sequence being changed sees them.
#[derive(Debug)]
pub enum Compounds<'a> {
    /// All of them, and it can add one (a canvas's).
    All(&'a mut Vec<Canvas>),
    /// None (a compound's own sequence, or one of no project).
    Hidden,
}

impl Compounds<'_> {
    /// The project's, to change (none where they're hidden).
    pub fn all_mut(&mut self) -> &mut [Canvas] {
        match self {
            Compounds::All(all) => all,
            Compounds::Hidden => &mut [],
        }
    }

    /// Whether [`Compounds::push`] can.
    pub fn can_push(&self) -> bool {
        matches!(self, Compounds::All(_))
    }

    /// Adds `compound`; false where it can't.
    pub fn push(&mut self, compound: Canvas) -> bool {
        match self {
            Compounds::All(all) => {
                all.push(compound);
                true
            }
            Compounds::Hidden => false,
        }
    }

    fn again(&mut self) -> Compounds<'_> {
        match self {
            Compounds::All(all) => Compounds::All(all),
            Compounds::Hidden => Compounds::Hidden,
        }
    }
}

impl std::ops::Deref for Compounds<'_> {
    type Target = [Canvas];

    fn deref(&self) -> &[Canvas] {
        match self {
            Compounds::All(all) => all,
            Compounds::Hidden => &[],
        }
    }
}

/// A canvas's sequence being changed, with the project's media (adding a medium adds it for
/// every canvas). It derefs to the sequence; what places media or needs to know them is here.
#[derive(Debug)]
pub struct SeqMut<'a> {
    pub media: &'a mut Vec<Media>,
    pub seq: &'a mut Sequence,
    /// The project's compounds (not the one being changed, when it's a compound's).
    pub compounds: Compounds<'a>,
    /// The project's multicams.
    pub multicams: &'a [crate::multicam::Multicam],
    /// The project's variables and values (as [`SeqRef`]'s).
    pub variables: &'a [Variable],
    pub values: &'a BTreeMap<String, serde_json::Value>,
}

impl<'a> SeqMut<'a> {
    pub fn new(media: &'a mut Vec<Media>, seq: &'a mut Sequence) -> SeqMut<'a> {
        SeqMut { media, seq, compounds: Compounds::Hidden, multicams: &[], variables: &[], values: &NO_VALUES }
    }

    pub fn media(&self, id: Id) -> Option<&Media> {
        media_of(self.media, id)
    }

    pub fn media_mut(&mut self, id: Id) -> Option<&mut Media> {
        self.media.iter_mut().find(|m| m.id == id)
    }

    /// Adds a medium (once per file); its id.
    pub fn add_media(&mut self, m: Media) -> Id {
        add_media_to(self.media, m)
    }

    /// It read-only.
    pub fn view(&self) -> SeqRef<'_> {
        SeqRef {
            media: self.media,
            seq: self.seq,
            compounds: &self.compounds,
            multicams: self.multicams,
            variables: self.variables,
            values: self.values,
        }
    }

    /// It again, for a call that takes it by value.
    pub fn reborrow(&mut self) -> SeqMut<'_> {
        SeqMut {
            media: self.media,
            seq: self.seq,
            compounds: self.compounds.again(),
            multicams: self.multicams,
            variables: self.variables,
            values: self.values,
        }
    }
}

impl std::ops::Deref for SeqMut<'_> {
    type Target = Sequence;

    fn deref(&self) -> &Sequence {
        self.seq
    }
}

impl std::ops::DerefMut for SeqMut<'_> {
    fn deref_mut(&mut self) -> &mut Sequence {
        self.seq
    }
}

/// The medium with id `id` among `media`.
pub fn media_of(media: &[Media], id: Id) -> Option<&Media> {
    media.iter().find(|m| m.id == id)
}

/// Adds `m` to `media` unless its file is there already; its id (or the one already there's). A
/// screen shown by two objects of a show is there for each: they look their own way.
fn add_media_to(media: &mut Vec<Media>, m: Media) -> Id {
    let object = |m: &Media| m.screen.as_ref().map(|s| s.object);
    if let Some(e) = media.iter().find(|e| e.path == m.path && object(e) == object(&m)) {
        return e.id;
    }
    let id = m.id;
    media.push(m);
    id
}

/// A safe area's guide: its name and its box (fractions of the frame: x, y, width, height).
pub type Guide = (&'static str, (f32, f32, f32, f32));

/// Guides drawn over a canvas while editing, showing what stays clear (never exported).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SafeArea {
    /// Television's: action safe (93% of the frame) and title safe (90%).
    Broadcast,
    /// What short-video and video apps leave clear of their buttons, names and captions (on a
    /// vertical canvas: the top, the bottom and the right edge; on a landscape one: the player's
    /// controls at the bottom). Approximate: each app differs a little.
    Social,
}

impl SafeArea {
    pub const ALL: [(&'static str, SafeArea); 2] =
        [("Broadcast", SafeArea::Broadcast), ("Social apps", SafeArea::Social)];

    pub fn name(self) -> &'static str {
        Self::ALL.iter().find(|(_, a)| *a == self).map_or("Safe area", |(n, _)| n)
    }

    /// Its guides on a canvas of `size`.
    pub fn guides(self, size: (u32, u32)) -> Vec<Guide> {
        match self {
            SafeArea::Broadcast => {
                vec![("Action safe", (0.035, 0.035, 0.93, 0.93)), ("Title safe", (0.05, 0.05, 0.9, 0.9))]
            }
            SafeArea::Social if size.1 > size.0 => vec![("Clear of the app", (0.06, 0.14, 0.76, 0.62))],
            SafeArea::Social => vec![("Clear of the app", (0.05, 0.05, 0.9, 0.8))],
        }
    }
}

/// One of a project's canvases: a named frame with its own timeline (its size, frame rate,
/// tracks, markers, zooms, background, export settings and safe area are its sequence's). The
/// media are the project's.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Canvas {
    pub id: Id,
    pub name: String,
    pub sequence: Sequence,
    /// Fields this version doesn't know (written by a newer one), kept as they are.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl Canvas {
    /// An empty canvas (one video track and one audio track).
    pub fn new(name: &str, size: (u32, u32), fps: f64) -> Canvas {
        let mut sequence = Sequence::new(size, 30);
        sequence.fps = if fps > 0.0 { fps } else { 30.0 };
        Canvas { id: Id::new(), name: name.into(), sequence, extra: Default::default() }
    }

    /// A canvas's name by its shape: "Landscape", "Vertical" or "Square".
    pub fn shape_name(size: (u32, u32)) -> &'static str {
        match size.0.cmp(&size.1) {
            std::cmp::Ordering::Greater => "Landscape",
            std::cmp::Ordering::Less => "Vertical",
            std::cmp::Ordering::Equal => "Square",
        }
    }
}

/// How a timeline copied to another size places its pictures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Refit {
    /// Each picture where it was relative to the frame, whole inside it.
    #[default]
    Fit,
    /// As `Fit`, but a picture that filled the old frame (centred, unturned, at least as large
    /// as fitted) fills the new one, cut at its sides.
    Fill,
}

impl Sequence {
    /// The sequence at another size, its pictures refitted (see [`Refit`]): positions move with
    /// the frame (keys too), made content (text, shapes) and borders scale with its shorter
    /// side, a text's wrap width with its width. What's in fractions of the frame or the
    /// picture (zooms, crops, hidden areas, animations, safe areas) stays as it is. An export
    /// size set on it is dropped (it exports at its own size).
    pub fn refit(&mut self, media: &[Media], size: (u32, u32), how: Refit) {
        let (ow, oh) = (self.size.0.max(1) as f32, self.size.1.max(1) as f32);
        let (nw, nh) = (size.0.max(1) as f32, size.1.max(1) as f32);
        let (kx, ky) = (nw / ow, nh / oh);
        let k = kx.min(ky);
        // how much larger than fitted a picture of `aspect` is when it covers a `w`×`h` frame
        let cover = |aspect: f32, w: f32, h: f32| {
            let (_, _, fw, fh) = crate::compose::fit(aspect, 0.0, 0.0, w, h);
            (w / fw.max(1.0)).max(h / fh.max(1.0))
        };
        for track in self.tracks.iter_mut().filter(|t| t.kind == TrackKind::Video) {
            for c in &mut track.clips {
                let tr = c.transform;
                let fills =
                    tr.x.abs() <= ow * 0.02 && tr.y.abs() <= oh * 0.02 && tr.rotation.abs() < 0.5 && tr.scale >= 0.99;
                let grow = match (how, &c.content, media_of(media, c.media)) {
                    (Refit::Fill, None, Some(m)) if fills && m.width > 0 && m.height > 0 => {
                        let aspect = m.width as f32 / m.height as f32;
                        let was = cover(aspect, ow, oh);
                        cover(aspect, nw, nh) * (tr.scale / was).max(1.0) / tr.scale
                    }
                    _ => 1.0,
                };
                let move_tr = |t: &mut Transform| {
                    t.x *= kx;
                    t.y *= ky;
                    t.scale *= grow;
                };
                move_tr(&mut c.transform);
                for f in &mut c.keyframes {
                    move_tr(&mut f.transform);
                }
                for (p, by) in [
                    ("x", kx),
                    ("y", ky),
                    ("scale", grow),
                    ("text.size", k),
                    ("text.width", kx),
                    ("shape.width", k),
                    ("shape.height", k),
                    ("shape.radius", k),
                    ("shape.stroke", k),
                ] {
                    for key in c.anim.get_mut(p).into_iter().flatten() {
                        key.v *= by;
                    }
                }
                match &mut c.content {
                    Some(Content::Text(t)) => {
                        t.size *= k;
                        t.width *= kx;
                    }
                    Some(Content::Shape(sh)) => {
                        sh.width *= k;
                        sh.height *= k;
                        sh.radius *= k;
                        if let Some(stroke) = &mut sh.stroke {
                            stroke.1 *= k;
                        }
                    }
                    None => {}
                }
                if let Some(b) = &mut c.border {
                    b.1 *= k;
                }
            }
        }
        self.size = size;
        if let Some(e) = &mut self.export {
            e.size = None;
        }
    }
}

impl Sequence {
    /// A clip's picture fitted whole in the frame, filling it, or filling it and following its
    /// subject (its settings; its `analysed` is the caller's to keep).
    pub fn reframe_clip(&mut self, media: &[Media], clip: Id, how: ReframeHow) {
        let frame = (self.size.0 as f32, self.size.1 as f32);
        let Some(c) = self.clip_mut(clip) else { return };
        let picture = media_of(media, c.media).filter(|m| !m.fills_frame() && m.height > 0);
        let fill = picture.map_or(1.0, |m| crate::reframe::cover(m.width as f32 / m.height as f32, frame));
        match how {
            ReframeHow::Fit => {
                c.reframe = None;
                c.transform.scale = 1.0;
            }
            ReframeHow::Fill => {
                c.reframe = None;
                c.transform.scale = fill;
            }
            ReframeHow::Follow(r) => {
                c.reframe = Some(r);
                c.transform.scale = c.transform.scale.max(fill);
            }
        }
        c.transform.x = 0.0;
        c.transform.y = 0.0;
        c.keyframes.clear();
        for p in ["x", "y", "scale"] {
            c.anim.remove(p);
        }
    }

    /// Bakes what a followed clip's frame does into position keys (every `step_ms`), so it can
    /// be adjusted by hand; the clip follows no more. False when it isn't followed, isn't
    /// studied, or follows a pointer (a take's screen).
    pub fn bake_reframe(&mut self, media: &[Media], clip: Id, step_ms: u64) -> bool {
        let frame = (self.size.0 as f32, self.size.1 as f32);
        let Some(c) = self.clip(clip).cloned() else { return false };
        let Some(r) = c.reframe else { return false };
        let Some(m) = media_of(media, c.media).cloned() else { return false };
        let Some(plan) = crate::reframe::plan_for(&c, &m) else { return false };
        if plan.screen || m.height == 0 {
            return false;
        }
        let aspect = m.width as f32 / m.height as f32;
        let (_, _, bw, bh) = crate::compose::fit(aspect, 0.0, 0.0, frame.0, frame.1);
        let scale = c.transform.scale.max(crate::reframe::cover(aspect, frame));
        let (mut xs, mut ys) = (Vec::new(), Vec::new());
        for (src, at) in plan.sample(c.in_ms, c.out_ms, step_ms) {
            let ms = c.rel_of(src.saturating_sub(c.in_ms) as f64).round() as u64;
            let o = crate::reframe::offset(
                at,
                (frame.0 / 2.0 + c.transform.x, frame.1 / 2.0 + c.transform.y),
                (bw * scale, bh * scale),
                frame,
                r.headroom,
            );
            xs.push(crate::keys::Key::new(ms, c.transform.x + o.0));
            ys.push(crate::keys::Key::new(ms, c.transform.y + o.1));
        }
        let Some(c) = self.clip_mut(clip) else { return false };
        c.reframe = None;
        c.transform.scale = scale;
        c.anim.insert("x".into(), xs);
        c.anim.insert("y".into(), ys);
        true
    }
}

/// How [`Sequence::reframe_clip`] places a picture.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ReframeHow {
    Fit,
    Fill,
    Follow(crate::reframe::Reframe),
}

/// The project format's version: 2 has canvases (a project's media shared by its canvases,
/// each with its own sequence); 3 has web compositions, variables and bindings.
pub const PROJECT_VERSION: u32 = 3;

/// An Editor project (docs/plans/video-editor.md): its media and its canvases (each a named
/// frame with its own timeline), one file in the workspace's `edits` folder.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Project {
    pub id: Id,
    pub name: String,
    pub created_ms: i64,
    pub modified_ms: i64,
    #[serde(default)]
    pub version: u32,
    /// The files its canvases use, shared by them all.
    #[serde(default)]
    pub media: Vec<Media>,
    /// Large videos edited through smaller copies (the export reads the originals).
    #[serde(default = "yes")]
    pub proxies: bool,
    /// In the order their tabs show; never empty.
    pub canvases: Vec<Canvas>,
    /// Sequences played by compound clips (not shown as canvases).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub compounds: Vec<Canvas>,
    /// Cameras of one moment lined up, played by multicam cuts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub multicams: Vec<crate::multicam::Multicam>,
    /// Its variables: named values its clips' properties are bound to and its text fills
    /// `{{ name }}` with (one design, many videos).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub variables: Vec<Variable>,
    /// The values shown now in the Editor (a variable's default where missing).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub values: BTreeMap<String, serde_json::Value>,
    /// Fields this version doesn't know (written by a newer one), kept as they are.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// A project as the list shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct ProjectInfo {
    pub id: Id,
    pub name: String,
    pub modified_ms: i64,
    /// Its longest canvas's length.
    pub duration_ms: u64,
    /// Its first canvas's size.
    pub size: (u32, u32),
    pub canvases: usize,
    /// Written by a newer Lightair: it opens read-only (saved only as a copy).
    pub newer: bool,
}

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

impl Project {
    /// A project with one empty canvas of `size`, named by its shape.
    pub fn new(name: &str, size: (u32, u32), fps: u32) -> Project {
        let now = now_ms();
        Project {
            id: Id::new(),
            name: name.into(),
            created_ms: now,
            modified_ms: now,
            version: PROJECT_VERSION,
            media: Vec::new(),
            proxies: true,
            canvases: vec![Canvas::new(Canvas::shape_name(size), size, fps as f64)],
            compounds: Vec::new(),
            multicams: Vec::new(),
            variables: Vec::new(),
            values: BTreeMap::new(),
            extra: Default::default(),
        }
    }

    // ------------------------------------------------------------ canvases

    pub fn canvas(&self, id: Id) -> Option<&Canvas> {
        self.canvases.iter().find(|c| c.id == id)
    }

    pub fn canvas_mut(&mut self, id: Id) -> Option<&mut Canvas> {
        self.canvases.iter_mut().find(|c| c.id == id)
    }

    /// Where a canvas is in the tabs.
    pub fn canvas_index(&self, id: Id) -> Option<usize> {
        self.canvases.iter().position(|c| c.id == id)
    }

    /// A canvas's sequence (or a compound's, by its id) with the project's media and compounds.
    pub fn seq(&self, canvas: Id) -> Option<SeqRef<'_>> {
        let c = self.canvases.iter().chain(&self.compounds).find(|c| c.id == canvas)?;
        Some(SeqRef {
            media: &self.media,
            seq: &c.sequence,
            compounds: &self.compounds,
            multicams: &self.multicams,
            variables: &self.variables,
            values: &self.values,
        })
    }

    /// A canvas's sequence (or a compound's) with the project's media, to change. A compound
    /// being changed sees no compounds (the compound clips inside it draw nothing there).
    pub fn seq_mut(&mut self, canvas: Id) -> Option<SeqMut<'_>> {
        if let Some(c) = self.canvases.iter_mut().find(|c| c.id == canvas) {
            return Some(SeqMut {
                media: &mut self.media,
                seq: &mut c.sequence,
                compounds: Compounds::All(&mut self.compounds),
                multicams: &self.multicams,
                variables: &self.variables,
                values: &self.values,
            });
        }
        let c = self.compounds.iter_mut().find(|c| c.id == canvas)?;
        Some(SeqMut {
            media: &mut self.media,
            seq: &mut c.sequence,
            compounds: Compounds::Hidden,
            multicams: &self.multicams,
            variables: &self.variables,
            values: &self.values,
        })
    }

    /// The first canvas's sequence (a project always has one).
    pub fn first(&self) -> SeqRef<'_> {
        SeqRef {
            media: &self.media,
            seq: &self.canvases.first().expect("a project has a canvas").sequence,
            compounds: &self.compounds,
            multicams: &self.multicams,
            variables: &self.variables,
            values: &self.values,
        }
    }

    pub fn first_mut(&mut self) -> SeqMut<'_> {
        let c = self.canvases.first_mut().expect("a project has a canvas");
        SeqMut {
            media: &mut self.media,
            seq: &mut c.sequence,
            compounds: Compounds::All(&mut self.compounds),
            multicams: &self.multicams,
            variables: &self.variables,
            values: &self.values,
        }
    }

    /// A copy with every binding and `{{ }}` filled in ([`crate::variables`]): `values` over its
    /// own [`Project::values`] over the variables' defaults. Its `values` are then every
    /// variable's. What a render draws; a batch render makes one per row.
    pub fn resolved(&self, values: &BTreeMap<String, serde_json::Value>) -> Project {
        let mut p = self.clone();
        let mut given = self.values.clone();
        given.extend(values.iter().map(|(k, v)| (k.clone(), v.clone())));
        p.values = crate::variables::values_of(&self.variables, &given);
        for c in p.canvases.iter_mut().chain(p.compounds.iter_mut()) {
            crate::variables::resolve_sequence(&mut c.sequence, &mut p.media, &p.values);
        }
        p
    }

    pub fn compound(&self, id: Id) -> Option<&Canvas> {
        self.compounds.iter().find(|c| c.id == id)
    }

    /// Makes the clips `clips` of a canvas (or a compound) one compound clip: they move, as
    /// they were placed and on tracks as theirs were, into a new compound named `name` (the
    /// canvas's size, rate and background), and a clip playing it takes their place, from the
    /// first one's start to the last one's end: on the lowest video track they were on (or a
    /// free one) when any of them is a picture, else, sound alone, on the highest audio track
    /// they were on (or a free one, or a new one below). The compound's id and the new clip's.
    pub fn make_compound(&mut self, canvas: Id, clips: &[Id], name: &str) -> Option<(Id, Id)> {
        let mut s = self.seq_mut(canvas)?;
        let mut picked: Vec<(usize, Clip)> = Vec::new();
        for id in clips {
            if let Some((t, c)) = s.find(*id) {
                picked.push((t, s.tracks[t].clips[c].clone()));
            }
        }
        let start = picked.iter().map(|(_, c)| c.start_ms).min()?;
        let end = picked.iter().map(|(_, c)| c.end_ms()).max()?;
        let mut used: Vec<usize> = picked.iter().map(|(t, _)| *t).collect();
        used.sort();
        used.dedup();
        let mut nested = Sequence::new(s.size, 30);
        nested.fps = s.fps;
        nested.non_drop = s.non_drop;
        nested.version = s.version;
        nested.background = s.background.clone();
        nested.tracks = used
            .iter()
            .map(|t| {
                let from = &s.tracks[*t];
                let mut track = Track { name: from.name.clone(), ..Track::new(from.kind) };
                track.clips = picked
                    .iter()
                    .filter(|(pt, _)| pt == t)
                    .map(|(_, c)| Clip { start_ms: c.start_ms - start, ..c.clone() })
                    .collect();
                track.sort();
                track
            })
            .collect();
        for (_, c) in &picked {
            s.take_out(c.id);
        }
        // with a picture among them it goes on the lowest video track they were on; sound alone, on
        // the highest audio track they were on (a free one, else a new one), where it sounds
        let kind = if used.iter().any(|t| s.tracks[*t].kind == TrackKind::Video) {
            TrackKind::Video
        } else {
            TrackKind::Audio
        };
        let preferred = match kind {
            TrackKind::Video => used.iter().rev().copied().find(|t| s.tracks[*t].kind == TrackKind::Video),
            TrackKind::Audio => used.iter().copied().find(|t| s.tracks[*t].kind == TrackKind::Audio),
        };
        let mut clip = Clip::new(Id::nil(), start, end - start);
        let compound = Canvas { id: Id::new(), name: name.into(), sequence: nested, extra: Default::default() };
        clip.compound = Some(compound.id);
        let t = s.free_track(kind, preferred, start, end);
        let clip_id = clip.id;
        s.tracks[t].clips.push(clip);
        s.tracks[t].sort();
        let id = compound.id;
        self.compounds.push(compound);
        Some((id, clip_id))
    }

    /// Puts a compound clip's contents back in its place, as they play in it (moved to where it
    /// starts, cut to its stretch), on free tracks of their kinds; the compound stays in the
    /// project. Only for a clip at its compound's own speed. The clips put back.
    pub fn break_apart(&mut self, canvas: Id, clip: Id) -> Vec<Id> {
        let Some(s) = self.seq(canvas) else { return Vec::new() };
        let Some(c) = s.clip(clip).cloned() else { return Vec::new() };
        let Some(mut nested) = c.compound.and_then(|id| s.compound(id)).map(|n| n.sequence.clone()) else {
            return Vec::new();
        };
        if c.speed != 1.0 || c.speed_ramped() {
            return Vec::new();
        }
        // first cut its contents to what the compound clip shows (in the compound's own time, so
        // a clip of it starting before the canvas's 0 is cut, not moved), then put them back
        let (from, to) = (c.in_ms, c.out_ms);
        let mut media = self.media.clone();
        let shown: Vec<(TrackKind, Clip)> = {
            let mut inner = SeqMut::new(&mut media, &mut nested);
            for t in 0..inner.tracks.len() {
                let ids: Vec<Id> = inner.tracks[t]
                    .clips
                    .iter()
                    .filter(|k| k.start_ms < to && k.end_ms() > from)
                    .map(|k| k.id)
                    .collect();
                for id in ids {
                    if inner.clip(id).is_some_and(|k| k.start_ms < from) {
                        inner.cut_start(id, from);
                    }
                    if inner.clip(id).is_some_and(|k| k.end_ms() > to) {
                        inner.cut_end(id, to);
                    }
                }
            }
            inner
                .tracks
                .iter()
                .flat_map(|t| {
                    t.clips.iter().filter(|k| k.start_ms < to && k.end_ms() > from).map(move |k| (t.kind, k.clone()))
                })
                .collect()
        };
        let Some(mut s) = self.seq_mut(canvas) else { return Vec::new() };
        s.remove(clip);
        let mut out = Vec::new();
        for (kind, mut k) in shown {
            k.id = Id::new();
            k.start_ms = c.start_ms + (k.start_ms - from);
            let (a, b) = (k.start_ms, k.end_ms());
            let t = s.free_track(kind, None, a, b);
            out.push(k.id);
            s.tracks[t].clips.push(k);
            s.tracks[t].sort();
        }
        out
    }

    /// `base`, or "`base` 2", "`base` 3"… whichever no canvas is called yet.
    fn free_name(&self, base: &str) -> String {
        let taken = |n: &str| self.canvases.iter().any(|c| c.name.eq_ignore_ascii_case(n));
        if !taken(base) {
            return base.into();
        }
        (2..).map(|i| format!("{base} {i}")).find(|n| !taken(n)).expect("a free name")
    }

    /// Adds an empty canvas at the end (named by its shape when `name` is `None`); its id.
    pub fn add_canvas(&mut self, name: Option<&str>, size: (u32, u32), fps: f64) -> Id {
        let name = name.map_or_else(|| self.free_name(Canvas::shape_name(size)), str::to_string);
        let c = Canvas::new(&name, size, fps);
        let id = c.id;
        self.canvases.push(c);
        id
    }

    /// Copies a canvas's timeline to a new canvas of `size` just after it, its pictures refitted
    /// (`how`); from then on the two are edited apart. Named by its shape when `name` is
    /// `None`. Its clips and tracks get ids of their own. Its id.
    pub fn copy_canvas(&mut self, from: Id, size: (u32, u32), how: Refit, name: Option<&str>) -> Option<Id> {
        let at = self.canvas_index(from)?;
        let mut c = self.canvases[at].clone();
        c.id = Id::new();
        c.name = name.map_or_else(|| self.free_name(Canvas::shape_name(size)), str::to_string);
        for t in &mut c.sequence.tracks {
            t.id = Id::new();
            for clip in &mut t.clips {
                clip.id = Id::new();
            }
        }
        // (its scenes are the canvas's own too: each copied, and laid out for the new shape)
        let mut scenes: Vec<Canvas> = Vec::new();
        for clip in c.sequence.tracks.iter_mut().flat_map(|t| &mut t.clips).filter(|c| c.is_scene()) {
            let Some(k) = clip.compound.and_then(|k| self.compounds.iter().find(|x| x.id == k)) else { continue };
            let mut own = Canvas { sequence: crate::scene_clips::with_new_ids(k.sequence.clone()), ..k.clone() };
            own.id = Id::new();
            if size != own.sequence.size {
                own.sequence.refit(&self.media, size, how);
            }
            clip.compound = Some(own.id);
            scenes.push(own);
        }
        if size != c.sequence.size {
            c.sequence.refit(&self.media, size, how);
        }
        self.compounds.extend(scenes);
        let id = c.id;
        self.canvases.insert(at + 1, c);
        Some(id)
    }

    /// As [`Project::copy_canvas`] at another shape, each picture's frame following its subject
    /// (`reframe`: the clips' pictures fill the new frame, and are studied afterwards: their
    /// `analysed` is empty until then). The ids of the clips that follow come back with the
    /// canvas's.
    pub fn copy_canvas_following(
        &mut self,
        from: Id,
        size: (u32, u32),
        reframe: crate::reframe::Reframe,
        name: Option<&str>,
    ) -> Option<(Id, Vec<Id>)> {
        let id = self.copy_canvas(from, size, Refit::Fill, name)?;
        let media = self.media.clone();
        // (the canvas, and its scenes)
        let mut of = vec![id];
        of.extend(
            self.canvas(id)?
                .sequence
                .tracks
                .iter()
                .flat_map(|t| &t.clips)
                .filter(|c| c.is_scene())
                .filter_map(|c| c.compound),
        );
        let all = self.canvases.iter_mut().chain(&mut self.compounds).filter(|c| of.contains(&c.id));
        let mut followed = Vec::new();
        for seq in all.map(|c| &mut c.sequence) {
            // a raw take's objects are where they were live: the largest screen (of each scene) fills the new frame, and what
            // filled the old one; the cameras and the rest stay where they were beside it
            let screens: Vec<(Id, PathBuf, f32)> = seq
                .tracks
                .iter()
                .flat_map(|t| &t.clips)
                .filter(|c| c.object.is_some())
                .filter_map(|c| Some((c, media_of(&media, c.media).filter(|m| m.screen.is_some())?)))
                .filter_map(|(c, m)| Some((m.id, m.studio_take.clone()?, c.transform.scale)))
                .collect();
            let main = |m: &Media| {
                let of = screens.iter().filter(|(_, take, _)| m.studio_take.as_ref() == Some(take));
                let largest = of.fold(None, |a: Option<&(Id, PathBuf, f32)>, b| match a {
                    Some(a) if a.2 >= b.2 => Some(a),
                    _ => Some(b),
                });
                largest.is_some_and(|l| l.0 == m.id)
            };
            // (a frozen frame of that screen goes with it)
            let clips = seq.tracks.iter().flat_map(|t| &t.clips);
            let mains: Vec<Id> =
                clips.filter(|c| media_of(&media, c.media).is_some_and(&main)).filter_map(|c| c.object).collect();
            for t in seq.tracks.iter_mut().filter(|t| t.kind == TrackKind::Video) {
                for clip in &mut t.clips {
                    let medium = media_of(&media, clip.media);
                    let filled = clip.transform.scale >= 0.99 && clip.keyframes.is_empty();
                    if clip.is_scene() {
                        continue;
                    }
                    let follows = clip.object.is_none_or(|o| mains.contains(&o)) || filled;
                    if follows && crate::reframe::followable(clip, medium) {
                        if clip.object.is_some() {
                            let opacity = clip.transform.opacity;
                            clip.transform = Transform { opacity, ..Default::default() };
                            clip.keyframes.clear();
                            ["x", "y", "scale", "rotation"].iter().for_each(|k| drop(clip.anim.remove(*k)));
                            (clip.radius, clip.border) = (0.0, None);
                        }
                        clip.reframe = Some(reframe);
                        followed.push(clip.id);
                    }
                }
            }
        }
        Some((id, followed))
    }

    /// Renames a canvas (an empty name is refused).
    pub fn rename_canvas(&mut self, id: Id, name: &str) -> bool {
        let name = name.trim();
        match self.canvas_mut(id) {
            Some(c) if !name.is_empty() => {
                c.name = name.into();
                true
            }
            _ => false,
        }
    }

    /// Removes a canvas (never the last one; the media stay).
    pub fn delete_canvas(&mut self, id: Id) -> bool {
        match self.canvas_index(id) {
            Some(i) if self.canvases.len() > 1 => {
                self.canvases.remove(i);
                true
            }
            _ => false,
        }
    }

    /// Moves a canvas's tab to place `to` (the last place when beyond it).
    pub fn move_canvas(&mut self, id: Id, to: usize) -> bool {
        let Some(i) = self.canvas_index(id) else { return false };
        let c = self.canvases.remove(i);
        let to = to.min(self.canvases.len());
        self.canvases.insert(to, c);
        true
    }

    // ------------------------------------------------------------ media

    pub fn media(&self, id: Id) -> Option<&Media> {
        media_of(&self.media, id)
    }

    /// Adds a medium (once per file); its id.
    pub fn add_media(&mut self, m: Media) -> Id {
        add_media_to(&mut self.media, m)
    }

    /// Whether any canvas uses a medium.
    pub fn media_used(&self, id: Id) -> bool {
        self.multicams.iter().any(|m| m.angles.iter().any(|a| a.media == id))
            || self
                .canvases
                .iter()
                .chain(&self.compounds)
                .any(|c| c.sequence.tracks.iter().any(|t| t.clips.iter().any(|k| k.media == id && k.content.is_none())))
    }

    /// Removes a medium and its clips from every canvas; how many clips went.
    pub fn remove_media(&mut self, id: Id) -> usize {
        let mut gone = 0;
        for t in self.canvases.iter_mut().chain(self.compounds.iter_mut()).flat_map(|c| c.sequence.tracks.iter_mut()) {
            let before = t.clips.len();
            t.clips.retain(|k| k.media != id || k.content.is_some());
            gone += before - t.clips.len();
        }
        self.media.retain(|m| m.id != id);
        gone
    }

    /// The media used on any canvas that want a proxy and have none yet.
    pub fn proxies_missing(&self) -> Vec<Media> {
        if !self.proxies {
            return Vec::new();
        }
        self.media
            .iter()
            .filter(|m| m.wants_proxy() && (self.media_used(m.id) || m.proxy_choice().is_some()) && m.proxy().is_none())
            .cloned()
            .collect()
    }

    /// The fonts any canvas's text names, each face once.
    pub fn fonts_used(&self) -> Vec<lightair_fonts::FontRef> {
        let mut out: Vec<lightair_fonts::FontRef> = Vec::new();
        for font in self.canvases.iter().chain(&self.compounds).flat_map(|c| c.sequence.fonts_used()) {
            if !out.iter().any(|f| f.same_face(&font) && f.weight == font.weight) {
                out.push(font);
            }
        }
        out
    }

    /// Its longest canvas's length.
    pub fn duration_ms(&self) -> u64 {
        self.canvases.iter().map(|c| c.sequence.duration_ms()).max().unwrap_or(0)
    }

    // ------------------------------------------------------------ files

    pub fn dir(workspace: &Path) -> PathBuf {
        workspace.join("edits")
    }

    fn path(workspace: &Path, id: Id) -> PathBuf {
        Self::dir(workspace).join(format!("{id}.json"))
    }

    /// The workspace's projects, the latest changed first.
    pub fn list(workspace: &Path) -> Vec<ProjectInfo> {
        // (what's waiting to be written first, so the list is current)
        flush_saves();
        let mut out: Vec<ProjectInfo> = std::fs::read_dir(Self::dir(workspace))
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
            .filter_map(|e| serde_json::from_slice::<Project>(&std::fs::read(e.path()).ok()?).ok())
            .map(|p| ProjectInfo {
                id: p.id,
                name: p.name.clone(),
                modified_ms: p.modified_ms,
                duration_ms: p.duration_ms(),
                size: p.canvases.first().map_or((0, 0), |c| c.sequence.size),
                canvases: p.canvases.len(),
                newer: p.is_newer(),
            })
            .collect();
        out.sort_by_key(|p| std::cmp::Reverse(p.modified_ms));
        out
    }

    pub fn load(workspace: &Path, id: Id) -> std::io::Result<Project> {
        flush_saves();
        let mut p: Project =
            serde_json::from_slice(&std::fs::read(Self::path(workspace, id))?).map_err(std::io::Error::other)?;
        if p.canvases.is_empty() {
            p.canvases.push(Canvas::new("Landscape", (1920, 1080), 30.0));
        }
        for c in p.canvases.iter_mut().chain(p.compounds.iter_mut()) {
            c.sequence.name_effect_keys();
            // a rate written to a few places (29.97) read as the exact one it stands for
            // (30000/1001); times stay where they are: the frame grid finds the frame each is in
            c.sequence.fps = c.sequence.rate().fps();
        }
        Ok(p)
    }

    /// Whether a newer Lightair wrote it (its format's version is past this one's): it can be
    /// read and played, but saving over it would lose what this version doesn't understand, so
    /// it's saved only as a copy ([`Project::save_as_copy`]).
    pub fn is_newer(&self) -> bool {
        self.version > PROJECT_VERSION
    }

    /// Saves it as a new project (its own id, " (copy)" after its name, this version's format;
    /// the fields this version doesn't know kept as they were): how a newer document is kept
    /// after changes. The copy's id.
    pub fn save_as_copy(&mut self, workspace: &Path) -> std::io::Result<Id> {
        self.id = Id::new();
        self.name = format!("{} (copy)", self.name);
        self.version = PROJECT_VERSION;
        self.created_ms = now_ms();
        self.save(workspace)?;
        Ok(self.id)
    }

    /// Saves it (whole, through a temporary file), marked changed now. A document a newer
    /// Lightair wrote is refused (save it as a copy).
    pub fn save(&mut self, workspace: &Path) -> std::io::Result<()> {
        if self.is_newer() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("“{}” was made by a newer Lightair: save it as a copy", self.name),
            ));
        }
        // (a document from before versions were written is this version's)
        self.version = PROJECT_VERSION;
        self.modified_ms = now_ms();
        let path = Self::path(workspace, self.id);
        std::fs::create_dir_all(Self::dir(workspace))?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?)?;
        std::fs::rename(tmp, path)
    }

    /// [`Project::save`] off the caller's thread (the Editor saves after every change): the
    /// project is stamped now, and a copy is written by one writer thread, which keeps only the
    /// newest copy of each project waiting. [`flush_saves`] waits for what's waiting.
    pub fn save_soon(&mut self, workspace: &Path) -> std::io::Result<()> {
        if self.is_newer() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("“{}” was made by a newer Lightair: save it as a copy", self.name),
            ));
        }
        self.version = PROJECT_VERSION;
        self.modified_ms = now_ms();
        saver::queue(Self::path(workspace, self.id), Self::dir(workspace), self.clone());
        Ok(())
    }

    /// Removes the project (its file; the media it uses stay).
    pub fn delete(workspace: &Path, id: Id) -> std::io::Result<()> {
        std::fs::remove_file(Self::path(workspace, id))
    }
}

/// Waits until every project [`Project::save_soon`] was given is written (before quitting).
pub fn flush_saves() {
    saver::flush();
}

/// The projects' writer thread ([`Project::save_soon`]).
mod saver {
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::{Condvar, Mutex, OnceLock};
    use std::time::Duration;

    use super::Project;

    #[derive(Default)]
    struct Queue {
        /// By file: its folder and the newest copy.
        waiting: HashMap<PathBuf, (PathBuf, Project)>,
        /// The writer is writing.
        busy: bool,
    }

    fn shared() -> &'static (Mutex<Queue>, Condvar) {
        static Q: OnceLock<(Mutex<Queue>, Condvar)> = OnceLock::new();
        Q.get_or_init(|| {
            let _ = std::thread::Builder::new().name("lightair-project-saver".into()).spawn(write_loop);
            (Mutex::new(Queue::default()), Condvar::new())
        })
    }

    pub(super) fn queue(path: PathBuf, dir: PathBuf, project: Project) {
        let (m, cv) = shared();
        m.lock().unwrap_or_else(|e| e.into_inner()).waiting.insert(path, (dir, project));
        cv.notify_all();
    }

    pub(super) fn flush() {
        let (m, cv) = shared();
        let mut q = m.lock().unwrap_or_else(|e| e.into_inner());
        // (at most a few seconds: a stuck disk doesn't hold the quit forever)
        let until = std::time::Instant::now() + Duration::from_secs(5);
        while (!q.waiting.is_empty() || q.busy) && std::time::Instant::now() < until {
            q = cv.wait_timeout(q, Duration::from_millis(50)).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    fn write_loop() {
        let (m, cv) = shared();
        loop {
            let batch: Vec<(PathBuf, (PathBuf, Project))> = {
                let mut q = m.lock().unwrap_or_else(|e| e.into_inner());
                while q.waiting.is_empty() {
                    q = cv.wait(q).unwrap_or_else(|e| e.into_inner());
                }
                q.busy = true;
                q.waiting.drain().collect()
            };
            for (path, (dir, project)) in batch {
                if let Err(e) = write(&path, &dir, &project) {
                    tracing::warn!(%e, file = %path.display(), "a project couldn't be saved");
                }
            }
            m.lock().unwrap_or_else(|e| e.into_inner()).busy = false;
            cv.notify_all();
        }
    }

    fn write(path: &std::path::Path, dir: &std::path::Path, project: &Project) -> std::io::Result<()> {
        std::fs::create_dir_all(dir)?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(project).map_err(std::io::Error::other)?)?;
        std::fs::rename(tmp, path)
    }
}

/// A studio_take's own zooms: its look file's, else the automatic ones from its input log.
pub fn take_look_zooms(m: &Media) -> Vec<crate::edit::Zoom> {
    let Some(folder) = &m.studio_take else { return Vec::new() };
    let look = m.look.clone().unwrap_or_else(|| folder.join("edit.json"));
    match crate::edit::Edit::load(&look) {
        Ok(e) => e.zooms,
        Err(_) => lightair_store::input_log::Log::read(&folder.join("input.bin"))
            .map(|log| crate::zoom::auto(&log, m.duration_ms))
            .unwrap_or_default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[allow(unused_imports)]
    use crate::sequence::Project;

    fn medium(name: &str, kind: MediaKind, ms: u64, sound: bool) -> Media {
        let path = PathBuf::from(format!("/m/{name}"));
        Media {
            id: Id::new(),
            name: name.into(),
            kind,
            path: path.clone(),
            duration_ms: ms,
            width: 1920,
            height: 1080,
            audio: if sound { vec![path] } else { Vec::new() },
            studio_take: None,
            item: Some(Id::nil()),
            look: None,
            transcript: None,
            tracks: Vec::new(),
            zooms: None,
            screen: None,
            bin: None,
            tags: Vec::new(),
            composition: None,
            extra: Default::default(),
        }
    }

    #[test]
    fn the_parts_of_one_thing_start_together_their_sounds_apart_and_linked() {
        let mut s_project = Project::new("", (1920, 1080), 30);
        let mut s = s_project.first_mut();
        let mut screen = medium("screen.mp4", MediaKind::Video, 6_000, true);
        screen.studio_take = Some("/takes/a.lightair-raw".into());
        // a camera whose sound the scene had muted
        let camera = Part { mute_own_sound: true, ..Part::of(medium("camera.mp4", MediaKind::Video, 6_000, true)) };
        let mic = Part::of(medium("mic.wav", MediaKind::Audio, 6_000, false));
        let title = Part {
            name: "Title".into(),
            media: None,
            content: Some(Content::Text(TextStyle::title("Hi"))),
            place: None,
            ..Part::default()
        };
        let placed =
            s.add_parts(vec![Part::of(screen), camera, mic, title], Some(2_000), None, Some(Path::new("/ws/looks")));
        // the screen and its sound, the camera and its sound, the mic, the title
        assert_eq!(placed.len(), 6);
        assert!(placed.iter().all(|c| s.clip(*c).unwrap().start_ms == 2_000), "together, from where it was dropped");
        let link = s.clip(placed[0]).unwrap().link;
        assert!(link.is_some() && placed.iter().all(|c| s.clip(*c).unwrap().link == link), "linked");
        // the screen's look kept in the workspace, its sound on a track of its own
        let screen = s.clip(placed[0]).unwrap();
        assert_eq!(
            s.media(screen.media).unwrap().look.as_deref(),
            Some(Path::new(&format!("/ws/looks/{}.json", Id::nil())))
        );
        let (t, _) = s.find(placed[1]).unwrap();
        assert_eq!(s.tracks[t].kind, TrackKind::Audio);
        // the second picture small, bottom right, its sound muted as the scene had it; the screen's
        // and the mic's not; the title as long as the longest part
        assert_eq!(s.clip(placed[2]).unwrap().transform.scale, 0.25);
        assert!(s.clip(placed[3]).unwrap().muted);
        assert!(!s.clip(placed[1]).unwrap().muted && !s.clip(placed[4]).unwrap().muted);
        assert_eq!(s.clip(placed[5]).unwrap().len_ms(), 6_000);
        // dropped nowhere in particular: at the main track's end
        let more = s.add_parts(vec![Part::of(medium("b.mp4", MediaKind::Video, 1_000, false))], None, None, None);
        assert_eq!(s.clip(more[0]).unwrap().start_ms, 8_000);
    }

    #[test]
    fn projects_are_files_in_the_workspace() {
        let ws = tempfile::tempdir().unwrap();
        let mut a = Project::new("Intro", (1920, 1080), 30);
        a.save(ws.path()).unwrap();
        let mut b = Project::new("Tutorial", (1080, 1920), 60);
        // saved later: the same millisecond doesn't count (no guessed sleep)
        b.save(ws.path()).unwrap();
        while b.modified_ms <= a.modified_ms {
            b.save(ws.path()).unwrap();
        }
        let list = Project::list(ws.path());
        assert_eq!(list.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["Tutorial", "Intro"], "latest first");
        assert_eq!(Project::load(ws.path(), a.id).unwrap().name, "Intro");
        Project::delete(ws.path(), a.id).unwrap();
        assert_eq!(Project::list(ws.path()).len(), 1);
    }

    fn video(seq: &mut SeqMut, name: &str, ms: u64) -> Id {
        seq.add_media(Media {
            id: Id::new(),
            name: name.into(),
            kind: MediaKind::Video,
            path: PathBuf::from(format!("/m/{name}.mp4")),
            duration_ms: ms,
            width: 1920,
            height: 1080,
            audio: vec![PathBuf::from(format!("/m/{name}.mp4"))],
            studio_take: None,
            item: None,
            look: None,
            transcript: None,
            tracks: Vec::new(),
            zooms: None,
            screen: None,
            bin: None,
            tags: Vec::new(),
            composition: None,
            extra: Default::default(),
        })
    }

    #[test]
    fn clips_go_end_to_end_and_overlaps_go_up_a_track() {
        let mut s_project = Project::new("", (1920, 1080), 30);
        let mut s = s_project.first_mut();
        let a = video(&mut s, "a", 10_000);
        let b = video(&mut s, "b", 4_000);
        let ca = s.append(a).unwrap();
        let cb = s.append(b).unwrap();
        assert_eq!(s.clip(cb).unwrap().start_ms, 10_000, "after the first");
        assert_eq!(s.duration_ms(), 14_000);
        // placed over the first clip: a new track above it
        let over = s.place(b, 2_000, None).unwrap();
        let (t_over, _) = s.find(over).unwrap();
        let (t_main, _) = s.find(ca).unwrap();
        assert!(t_over < t_main, "above (in front)");
        let shown: Vec<Id> = s.video_at(3_000).iter().map(|(_, c)| c.id).collect();
        assert_eq!(shown, vec![ca, over], "back to front");
        // a move onto an occupied place is refused
        assert!(!s.move_clip(over, t_main, 1_000));
        assert!(s.move_clip(over, t_main, 14_000));
        s.tidy();
        assert_eq!(s.tracks.iter().filter(|t| t.kind == TrackKind::Video).count(), 1);
    }

    #[test]
    fn trims_and_splits_keep_the_medium_in_step() {
        let mut s_project = Project::new("", (1920, 1080), 30);
        let mut s = s_project.first_mut();
        let a = video(&mut s, "a", 10_000);
        let c = s.append(a).unwrap();
        s.trim_start(c, 2_000);
        let cl = s.clip(c).unwrap().clone();
        assert_eq!((cl.start_ms, cl.in_ms, cl.out_ms), (2_000, 2_000, 10_000));
        s.trim_end(c, 50_000);
        assert_eq!(s.clip(c).unwrap().out_ms, 10_000, "not past the medium's end");
        s.clip_mut(c).unwrap().speed = 2.0;
        assert_eq!(s.clip(c).unwrap().len_ms(), 4_000);
        let second = s.split(c, 4_000).unwrap();
        let (first, second) = (s.clip(c).unwrap().clone(), s.clip(second).unwrap().clone());
        assert_eq!((first.in_ms, first.out_ms), (2_000, 6_000));
        assert_eq!((second.start_ms, second.in_ms, second.out_ms), (4_000, 6_000, 10_000));
        assert_eq!(second.source_at(5_000), Some(8_000));
        assert!(s.snap_points(None).contains(&4_000));
    }

    #[test]
    fn titles_keyframes_split_and_trim() {
        let mut s_project = Project::new("", (1920, 1080), 30);
        let mut s = s_project.first_mut();
        let t = s.place_content(Content::Text(TextStyle::title("Hi")), 1_000, 4_000);
        assert_eq!(s.tracks[0].kind, TrackKind::Video);
        let c = s.clip_mut(t).unwrap();
        c.keyframes = vec![
            Keyframe { at_ms: 0, transform: Transform { x: 0.0, ..Transform::default() } },
            Keyframe { at_ms: 4_000, transform: Transform { x: 400.0, ..Transform::default() } },
        ];
        assert_eq!(c.transform_at(3_000).x, 200.0, "halfway, eased");
        assert!(c.transform_at(1_500).x < 50.0, "slow at first");
        let second = s.split(t, 3_000).unwrap();
        assert_eq!(s.clip(t).unwrap().transform_at(3_000).x, 200.0);
        assert_eq!(s.clip(second).unwrap().transform_at(3_000).x, 200.0);
        assert_eq!(s.clip(second).unwrap().transform_at(5_000).x, 400.0);
        // a made picture stretches either way; its keyframes stay put on the timeline
        s.trim_start(t, 0);
        let first = s.clip(t).unwrap();
        assert_eq!((first.start_ms, first.end_ms()), (0, 3_000));
        assert_eq!(first.transform_at(1_000).x, 0.0);
        assert_eq!(first.transform_at(3_000).x, 200.0);
        s.trim_end(second, 9_000);
        assert_eq!(s.clip(second).unwrap().end_ms(), 9_000);
    }

    #[test]
    fn a_proxy_made_under_its_old_name_is_found_and_renamed() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("big.mp4");
        // contents of this run's own: the proxy's name is the content's, and the cache is shared
        // by every test (and test program) running at once
        let mut contents = vec![7u8; 300 << 10];
        contents[..36].copy_from_slice(Id::new().to_string().as_bytes());
        std::fs::write(&file, contents).unwrap();
        let mut s_project = Project::new("", (1920, 1080), 30);
        let mut s = s_project.first_mut();
        let id = video(&mut s, "big", 1_000);
        let mut m = s.media(id).unwrap().clone();
        m.path = file.clone();
        (m.kind, m.width, m.height) = (MediaKind::Video, 3840, 2160);
        std::fs::create_dir_all(crate::sound::cache()).unwrap();
        let _ = std::fs::remove_file(m.proxy_path());
        std::fs::write(m.old_proxy_path(), b"proxy").unwrap();
        assert_eq!(m.proxy(), Some(m.proxy_path()));
        assert!(!m.old_proxy_path().exists() && m.proxy_path().is_file());
        // the name is the content's: a copy elsewhere has the same
        let copy = dir.path().join("copy.mp4");
        std::fs::copy(&file, &copy).unwrap();
        assert_eq!(content_name(&copy), content_name(&file));
        std::fs::remove_file(m.proxy_path()).unwrap();
    }

    #[test]
    fn cutting_words_out_closes_up_the_track() {
        let mut s_project = Project::new("", (1920, 1080), 30);
        let mut s = s_project.first_mut();
        let a = video(&mut s, "a", 10_000);
        let b = video(&mut s, "b", 4_000);
        let first = s.append(a).unwrap();
        let next = s.append(b).unwrap();
        // the clip starts 1 s into its medium: cut 2–3 s and 6–8 s of the medium
        s.trim_start(first, 1_000);
        s.move_clip(first, 0, 0);
        let removed = s.cut_out(first, &[(2_000, 3_000), (6_000, 8_000)]);
        assert_eq!(removed, 3_000);
        let pieces: Vec<(u64, u64, u64)> = s.tracks[0].clips.iter().map(|c| (c.start_ms, c.in_ms, c.out_ms)).collect();
        assert_eq!(pieces[..3], [(0, 1_000, 2_000), (1_000, 3_000, 6_000), (4_000, 8_000, 10_000)]);
        assert_eq!(s.clip(next).unwrap().start_ms, 7_000, "the next clip moved up by what was cut");
    }

    #[test]
    fn deleting_left_and_right_of_the_playhead_and_the_magnet_closing_the_gap() {
        let mut s_project = Project::new("", (1920, 1080), 30);
        let mut s = s_project.first_mut();
        let a = video(&mut s, "a", 4_000);
        let b = video(&mut s, "b", 4_000);
        let first = s.append(a).unwrap();
        let second = s.append(b).unwrap();
        // the first's start cut at 1 s: the magnet closes the gap
        s.delete_left(1_000, &[first]);
        assert_eq!(s.clip(first).unwrap().start_ms, 1_000);
        let main = s.main_track().unwrap();
        s.pack(main);
        assert_eq!((s.clip(first).unwrap().start_ms, s.clip(second).unwrap().start_ms), (0, 3_000));
        // the second's end cut at 5 s (2 s into it)
        s.delete_right(5_000, &[]);
        assert_eq!(s.clip(second).unwrap().end_ms(), 5_000);
    }

    #[test]
    fn a_marker_toggles_and_one_near_the_playhead_is_taken_away() {
        let mut s_project = Project::new("", (1920, 1080), 30);
        let mut s = s_project.first_mut();
        s.toggle_marker(2_000, 50);
        s.toggle_marker(500, 50);
        assert_eq!(s.markers.iter().map(|m| m.at_ms).collect::<Vec<_>>(), vec![500, 2_000], "in time order");
        s.toggle_marker(2_020, 50);
        assert_eq!(s.markers.iter().map(|m| m.at_ms).collect::<Vec<_>>(), vec![500], "one near is taken away");
    }

    #[test]
    fn a_detached_sound_stays_linked_to_its_video() {
        let mut s_project = Project::new("", (1920, 1080), 30);
        let mut s = s_project.first_mut();
        let a = video(&mut s, "a", 4_000);
        let b = video(&mut s, "b", 4_000);
        let first = s.append(a).unwrap();
        let second = s.append(b).unwrap();
        let sound = s.detach_sound(second).unwrap();
        let mut both = s.linked(second);
        both.sort();
        let mut want = vec![second, sound];
        want.sort();
        assert_eq!(both, want);
        assert_eq!(s.linked(first), vec![first], "the other clip isn't");
    }
}
