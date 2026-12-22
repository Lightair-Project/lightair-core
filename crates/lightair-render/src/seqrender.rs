//! A sequence rendered (docs/plans/video-editor.md, phase 1): the frame at any moment (every
//! visible track's clip, back to front, placed by its transform), playback, and export with every
//! clip's sound cut, sped, set to its volume, placed in time and mixed. It draws the sequence
//! filled in from its project's variables ([`crate::variables`]); web compositions come from a
//! [`FrameSource`] (docs/plans/editor-compositions.md).

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use lightair_model::Id;

use crate::compose::{Compositor, Layer, Pixels, Unpremultiply, fit};
use crate::edit::{Edit, Look};
use crate::export::{Renderer, Source};
use crate::media::{self, MediaError, Picture, Stream};
use crate::sequence::{
    Canvas, Clip, Content, Media, MediaKind, SeqRef, Sequence, ShapeKind, ShapeStyle, TakeRole, TextStyle,
    TransitionKind, Variable, media_of,
};

/// Pictures of web compositions, from a browser (the desktop). Without one, the renderer draws a
/// composition clip from its bake, else a placeholder card with its name.
pub trait FrameSource: Send + Sync {
    /// The composition's picture at `req.time_s` (its own time, from its start), `req.size`
    /// pixels: premultiplied RGBA8, `size.0 * size.1 * 4` bytes. `None`: not available (the
    /// fallback is drawn).
    fn frame(&self, req: &FrameRequest<'_>) -> Option<Arc<[u8]>>;
}

/// What a [`FrameSource`] is asked for.
#[derive(Debug, Clone, Copy)]
pub struct FrameRequest<'a> {
    /// The composition (kind [`MediaKind::Composition`]): its folder (`path`) and its facts
    /// (`composition`).
    pub media: &'a Media,
    /// Its variables' values: the clip's, over the project's, over the composition's defaults.
    pub values: &'a BTreeMap<String, serde_json::Value>,
    /// The composition's own time (seconds from its start): exact from the frame index during an
    /// export, from the player's milliseconds otherwise.
    pub time_s: f64,
    /// The composition's own size (the clip's transform scales it).
    pub size: (u32, u32),
    /// The Editor's player (may be lower quality, or cached) rather than an export.
    pub preview: bool,
}

/// A composition's placeholder card drawn: the name on it, RGBA (premultiplied), its size.
type Placeholder = (String, Vec<u8>, (u32, u32));

/// A composition's own size (1920×1080 when it doesn't say).
fn composition_size(m: &Media) -> (u32, u32) {
    if m.width > 0 && m.height > 0 { (m.width, m.height) } else { (1920, 1080) }
}

mod screens;
mod switches;

/// At most this many moments a motion-blurred frame of the zoom track or a clip's move is drawn
/// at, about [`BLUR_STEP_PX`] apart (a whole frame's sharp edges show steps further apart than
/// a take's screen does).
const BLUR_SAMPLES: usize = 24;
const BLUR_STEP_PX: f32 = 1.5;

/// A picture read from a file: RGBA, and its size.
type Still = (Vec<u8>, (u32, u32));

/// A layer, before it's handed to the compositor.
#[derive(Clone)]
struct Pic {
    picture: Picture,
    size: (u32, u32),
    center: (f32, f32),
    draw: (f32, f32),
    rotation: f32,
    opacity: f32,
    premultiplied: bool,
    filter: crate::sequence::Filter,
    masks: Vec<(f32, f32, f32, f32)>,
    effects: Vec<crate::sequence::ClipEffect>,
    time: f32,
    /// The part of the picture drawn (x, y, w, h; negative: mirrored).
    uv: (f32, f32, f32, f32),
    /// That part turned about its centre (radians: a stabilised clip's).
    turn: f32,
    /// Its corners rounded and its ring (a clip's radius and border).
    cut: Option<crate::compose::Cut>,
    blend: crate::sequence::BlendMode,
    key: Option<crate::sequence::Keyer>,
    /// Its masks, drawn (by their id, in `SequenceRenderer::mask_images`).
    mask: Option<u64>,
    /// A camera's person matte (by its id there) and its background effect.
    matte: Option<(u64, crate::cam_background::Look)>,
    /// A picture that comes premultiplied, drawn as pictures are (a compound's frame).
    unpremultiply: Unpremultiply,
    /// Mixed with what's under it in linear light (a film dissolve).
    linear: bool,
    /// Only what's on one side of a line across the frame (a wipe's edge; output pixels).
    keep: Option<(f32, f32, f32)>,
    /// Its 3D tilt (degrees).
    tilt: (f32, f32),
    /// An adjustment layer: drawn from what's under it.
    adjust: bool,
    /// Its grade, and its curves baked (by their id, in `SequenceRenderer::curve_tables`).
    grade: Option<crate::grade::Grade>,
    curves: Option<u64>,
    /// Its looks (beauty, relight: in `SequenceRenderer::look_inputs`, by this id).
    looks: Option<u64>,
}

/// How a transition draws one of its two clips (`crate::transitions::Side`): faded, moved,
/// grown, turned, tilted, blurred, masked, brightened, run through effects, mixed its own way.
type Shift = crate::transitions::Side;

/// Where a clip's picture landed in the last frame (result pixels; back to front).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Placed {
    pub clip: Id,
    pub center: (f32, f32),
    pub size: (f32, f32),
    /// Degrees.
    pub rotation: f32,
    /// Its 3D tilt (degrees, as `Clip::tilt`).
    pub tilt: (f32, f32),
}

impl Placed {
    /// Its picture's corners in its own turned frame (from its centre, before the turn), tilted
    /// with the compositor's perspective: top left, top right, bottom right, bottom left.
    fn tilted(&self) -> [(f32, f32); 4] {
        let (tx, ty) = (self.tilt.0.to_radians(), self.tilt.1.to_radians());
        let eye = (self.size.0.max(self.size.1) * 2.0).max(1.0);
        [(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)].map(|(lx, ly): (f32, f32)| {
            let (qx, qy) = ((lx - 0.5) * self.size.0, (ly - 0.5) * self.size.1);
            // around the horizontal axis, then the vertical, the eye two picture-sizes away
            let (y1, z1) = (qy * tx.cos(), qy * tx.sin());
            let (x2, z2) = (qx * ty.cos() + z1 * ty.sin(), -qx * ty.sin() + z1 * ty.cos());
            let w = 1.0 + z2 / eye;
            (x2 / w, y1 / w)
        })
    }

    /// From its own turned frame to result pixels.
    fn placed(&self, (x, y): (f32, f32)) -> (f32, f32) {
        let a = self.rotation.to_radians();
        (self.center.0 + x * a.cos() - y * a.sin(), self.center.1 + x * a.sin() + y * a.cos())
    }

    /// Its picture's four corners, tilted and turned (result pixels: top left, top right, bottom
    /// right, bottom left). With a tilt, part of that shape can lie outside what's drawn: see
    /// [`Placed::outline`].
    pub fn corners(&self) -> [(f32, f32); 4] {
        self.tilted().map(|p| self.placed(p))
    }

    /// The outline of what's drawn (result pixels, in order around it): the tilted picture, cut
    /// where it grows past its own box (as the compositor cuts it), turned. Four points
    /// untilted; up to eight with a tilt.
    pub fn outline(&self) -> Vec<(f32, f32)> {
        let (hw, hh) = (self.size.0 / 2.0, self.size.1 / 2.0);
        let mut poly: Vec<(f32, f32)> = self.tilted().to_vec();
        // cut by each side of the box in turn (Sutherland and Hodgman): (along y, which way, how far)
        for (along_y, sign, limit) in [(false, 1.0, hw), (false, -1.0, hw), (true, 1.0, hh), (true, -1.0, hh)] {
            let inside = |p: (f32, f32)| limit - sign * if along_y { p.1 } else { p.0 };
            let mut out = Vec::with_capacity(poly.len() + 2);
            for i in 0..poly.len() {
                let (a, b) = (poly[i], poly[(i + 1) % poly.len()]);
                let (da, db) = (inside(a), inside(b));
                if da >= 0.0 {
                    out.push(a);
                }
                if (da >= 0.0) != (db >= 0.0) {
                    let k = da / (da - db);
                    out.push((a.0 + (b.0 - a.0) * k, a.1 + (b.1 - a.1) * k));
                }
            }
            poly = out;
            if poly.is_empty() {
                break;
            }
        }
        poly.into_iter().map(|p| self.placed(p)).collect()
    }
}

/// Where a loupe's lens is drawn this frame (output pixels).
struct Lens {
    centre: (f32, f32),
    /// Its half size now (it grows in and out) and at its full size.
    half: (f32, f32),
    window: (f32, f32),
    /// Its corner radius (the circle's: its half width).
    radius: f32,
    /// How many times it magnifies.
    m: f32,
    circle: bool,
}

/// A take clip a loupe's pointers were made for: its medium, place, in, out and speed.
type LoupeKey = (Id, u64, u64, u64, u32);

/// A take's pointer on the timeline (for zooms that follow it): where its clip is, its source
/// time there, its pointer track, and where its screen is in the frame (fractions).
struct TakePointer {
    from: u64,
    to: u64,
    start: u64,
    /// The take's clip (where in the take it is, at its speed).
    clip: Clip,
    track: crate::pointer::Track,
    screen: (f32, f32, f32, f32),
    /// Where the layouts move the screen (timeline ms, its box), every few frames; empty: it
    /// stays at `screen`.
    moves: Vec<(u64, (f32, f32, f32, f32))>,
}

/// A take's pointer on the frame, where a zoom of the canvas follows it: its clip's stretch, and
/// where it is by the timeline's ms.
struct ScreenPointer {
    from: u64,
    to: u64,
    at: Vec<(u64, (f32, f32))>,
}

/// The takes' pointers a zoom or a loupe can follow, the first that's there first.
struct Pointers {
    takes: Vec<TakePointer>,
    screens: Vec<ScreenPointer>,
}

impl Pointers {
    fn at(&self, t: u64) -> Option<(f32, f32)> {
        if let Some(p) = self.screens.iter().find(|p| p.from <= t && t < p.to) {
            let i = p.at.partition_point(|(at, _)| *at <= t);
            return p.at.get(i.saturating_sub(1)).map(|(_, p)| *p);
        }
        self.takes.iter().find(|p| p.from <= t && t < p.to).and_then(|p| p.at(t))
    }
}

impl TakePointer {
    /// The pointer at timeline time `t`, as fractions of the frame.
    fn at(&self, t: u64) -> Option<(f32, f32)> {
        let s = self.clip.in_ms + self.clip.advance(t.saturating_sub(self.start) as f64) as u64;
        let p = self.track.at(s, 1.0)?;
        let b = self.screen_at(t);
        Some((b.0 + p.x * b.2, b.1 + p.y * b.3))
    }

    /// The screen's box at `t`, between the layouts' samples.
    fn screen_at(&self, t: u64) -> (f32, f32, f32, f32) {
        let i = self.moves.partition_point(|(at, _)| *at <= t);
        match (i.checked_sub(1).and_then(|j| self.moves.get(j)), self.moves.get(i)) {
            (Some((a, p)), Some((b, q))) => {
                let k = (t - a) as f32 / (b - a).max(1) as f32;
                let m = |x: f32, y: f32| x + (y - x) * k;
                (m(p.0, q.0), m(p.1, q.1), m(p.2, q.2), m(p.3, q.3))
            }
            (Some((_, p)), None) | (None, Some((_, p))) => *p,
            (None, None) => self.screen,
        }
    }
}

pub(crate) use screens::inner_box;

pub struct SequenceRenderer {
    /// The sequence, filled in from the project's variables, its scenes' objects on tracks of its own
    /// ([`crate::scene_clips`]).
    seq: Sequence,
    /// Which of its tracks are a scene's, and the transitions between scenes.
    scenes: crate::scene_clips::Unfolded,
    /// The project's variables, and every one's value now.
    variables: Vec<Variable>,
    values: BTreeMap<String, serde_json::Value>,
    /// Where web compositions' pictures come from (`None`: their bakes, else placeholders).
    frame_source: Option<Arc<dyn FrameSource>>,
    /// The frame being drawn's exact time (seconds), during an export.
    exact_s: Option<f64>,
    /// Drawing an export's frames (not the player's).
    exporting: bool,
    /// Composition placeholder cards drawn, by medium.
    placeholders: HashMap<Id, Placeholder>,
    /// The media its clips draw from (the project's).
    media: Vec<Media>,
    /// A preview reads proxies where there are (a project's `proxies`).
    use_proxies: bool,
    /// The compounds its compound clips play, and a renderer for each such clip (its frames kept
    /// on the GPU, drawn as the clip's picture); how deep in compounds this one is.
    compounds: Vec<Canvas>,
    /// The multicams its multicam cuts play.
    multicams: Vec<crate::multicam::Multicam>,
    nested: HashMap<Id, SequenceRenderer>,
    depth: u8,
    compositor: Compositor,
    fps: f64,
    /// At most this many moments a motion-blurred frame is drawn at (0: no motion blur).
    blur_samples: usize,
    /// Videos read in time order, by clip (one clip, one reader: two clips of a file at once).
    streams: HashMap<Id, Stream>,
    /// Stills, by medium: RGBA and size.
    stills: HashMap<Id, (Picture, (u32, u32))>,
    /// Your own layouts' picture slots' files, read (by path).
    slot_images: HashMap<String, Option<Still>>,
    /// Takes, by medium: drawn with their screen recording look at the sequence's size.
    takes: HashMap<Id, (Renderer, Option<PathBuf>)>,
    /// The studio_takes' looks, by medium (read once; the layouts track cuts a take's screen to
    /// its card).
    take_looks: std::cell::RefCell<HashMap<Id, Look>>,
    /// Text and shapes, made once per content.
    made: crate::generate::Cache,
    /// Frames drawn (`crate::frames`), by what and at what size: under and over the picture.
    frames: HashMap<u64, std::sync::Arc<crate::frames::Drawn>>,
    /// The background's gradient drawn: what, at what size, its RGBA.
    backdrop: Option<(crate::sequence::Gradient, (u32, u32), Picture)>,
    /// The background's picture read: its file, at what size, its RGBA.
    picture_backdrop: Option<(String, (u32, u32), Option<Picture>)>,
    /// The most a preview's frames are (`None`: the sequence's size), and the size they are.
    preview: Option<(u32, u32)>,
    out: (u32, u32),
    /// Proxies found, by medium (looked for again when the sequence is set).
    proxies: HashMap<Id, Option<PathBuf>>,
    /// Clips' masks drawn, by what they were drawn from (those off screen let go each frame).
    mask_images: HashMap<u64, crate::mask::MaskImage>,
    /// Where it would show some of a privacy cut uncovered (worked out with its first frame).
    bare: Option<Vec<(u64, u64)>>,
    /// The looks of this frame's clips, by id (`Pic::looks`).
    look_inputs: HashMap<u64, crate::looks::LayerLooks>,
    /// Morph cuts' two frames and the motion between them, by the cut they're for (the last
    /// few).
    morphs: Vec<(u64, std::sync::Arc<crate::morph::Morph>)>,
    /// Takes' input logs and looks, read once each (a smart zoom's pointer).
    take_inputs: HashMap<Id, Option<std::sync::Arc<(lightair_store::input_log::Log, Edit)>>>,
    /// Each camera clip's person matte found in its frame (not studied yet), by what it was
    /// made for.
    mattes: HashMap<Id, (u64, crate::matte::Found)>,
    /// Clips' grade curves baked, likewise.
    curve_tables: HashMap<u64, crate::grade::CurveTable>,
    /// Takes' screens drawn with their looks (`crate::seqrender::screens`).
    screens: screens::Screens,
    /// Draw the stage's viewing aids (a key's matte, the picture without its key): on in the
    /// Editor's preview, off everywhere else, so no export carries one.
    show_views: bool,
    placed: Vec<Placed>,
    /// The canvas camera (the zoom track's), with the zooms it was made for.
    canvas: Option<(Vec<crate::edit::Zoom>, crate::zoom::Camera)>,
    /// The takes' pointers for the loupes, with the clips they were made for.
    loupe_pointers: Option<(Vec<LoupeKey>, Pointers)>,
    /// A loupe's own drawing: the frame again through its m× camera, at its window's size
    /// (read back for its glass), with that size.
    lens: Option<(Compositor, (u32, u32))>,
    /// The layouts (a hash of them) the takes' pointers were placed for; and the takes' screens' clips.
    pointers_for: u64,
    screens_for: u64,
    /// Previews drawn into IOSurfaces for the window (macOS), not read back.
    zero_copy: bool,
    /// The viewer's scopes and false colour, run on a preview's frames.
    scope_link: Option<crate::scopes::ScopeLink>,
    /// Windows: the composition visual previews are presented into (`IDCompositionVisual*`).
    #[cfg(windows)]
    visual: usize,
    /// iOS, macOS: the `CAMetalLayer*` previews are presented into (0: none).
    #[cfg(any(target_os = "ios", target_os = "macos", target_os = "android"))]
    layer: usize,
}

/// A frame for the player: its pixels (BGRA in a preview), or (macOS) an IOSurface picture.
pub enum Shown {
    Pixels(Vec<u8>),
    #[cfg(target_os = "macos")]
    Surface(crate::surface::Frame),
    /// Windows: presented into the window's player visual (nothing for the UI to draw).
    #[cfg(windows)]
    Presented,
}

/// The size frames are made at: the sequence's, or fitted inside `preview` (never larger).
fn out_size(size: (u32, u32), preview: Option<(u32, u32)>) -> (u32, u32) {
    match preview {
        Some((pw, ph)) if pw < size.0 || ph < size.1 => {
            let k = (pw as f32 / size.0 as f32).min(ph as f32 / size.1 as f32);
            (even(size.0 as f32 * k), even(size.1 as f32 * k))
        }
        _ => size,
    }
}

/// Where a take's screen that follows its pointer is drawn (`placed`: its centre and size as its
/// transform puts them): covering the frame, moved so that `at` (a share of the screen, of which it
/// shows `view`) is in sight.
pub(crate) fn followed(
    frame: (f32, f32),
    clip: &Clip,
    m: &Media,
    placed: ((f32, f32), (f32, f32)),
    at: (f32, f32),
    view: lightair_store::views::Rect,
) -> ((f32, f32), (f32, f32)) {
    let (Some(r), Some(s)) = (&clip.reframe, &m.screen) else { return placed };
    // (where it is in what its zoom shows, inside the card around it)
    let i = inner_box(m, s);
    let at = (i.0 + (at.0 - view.0) / view.2 * i.2, i.1 + (at.1 - view.1) / view.3 * i.3);
    let (center, mut draw) = placed;
    if m.width > 0 && m.height > 0 {
        let aspect = m.width as f32 / m.height as f32;
        let (_, _, bw, bh) = crate::compose::fit(aspect, 0.0, 0.0, frame.0, frame.1);
        let k = clip.transform.scale.max(crate::reframe::cover(aspect, frame));
        draw = (bw * k, bh * k);
    }
    let o = crate::reframe::offset(at, center, draw, frame, r.headroom);
    ((center.0 + o.0, center.1 + o.1), draw)
}

fn even(v: f32) -> u32 {
    ((v.round() as u32).max(2)) & !1
}

/// What the Editor's preview compares: a clip with and without its sharpen and denoise, split at
/// a fraction of its width (`whole`: all of it without). Held for the process; only a renderer
/// told to show views (the Editor's preview) reads it, so no export does.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Compare {
    pub clip: Id,
    pub split: f32,
    pub whole: bool,
}

static COMPARE: std::sync::Mutex<Option<Compare>> = std::sync::Mutex::new(None);

/// Sets (or, with `None`, ends) the compare.
pub fn set_compare(c: Option<Compare>) {
    *COMPARE.lock().unwrap_or_else(|e| e.into_inner()) = c;
}

fn compare() -> Option<Compare> {
    *COMPARE.lock().unwrap_or_else(|e| e.into_inner())
}

impl SequenceRenderer {
    pub fn new(seq: SeqRef<'_>) -> Result<SequenceRenderer, MediaError> {
        Self::new_with(seq, None)
    }

    /// A renderer making previews of at most `preview` (see [`SequenceRenderer::set_preview`]).
    pub fn new_with(seq: SeqRef<'_>, preview: Option<(u32, u32)>) -> Result<SequenceRenderer, MediaError> {
        let out = out_size(seq.size, preview);
        let compositor = Compositor::new_with(out, Look::default(), preview.is_some()).map_err(MediaError::Failed)?;
        let r = crate::variables::Resolved::of(seq);
        let (unfolded, scenes) = crate::scene_clips::unfold(r.seq, &r.compounds);
        Ok(SequenceRenderer {
            seq: unfolded,
            scenes,
            variables: r.variables,
            values: r.values,
            frame_source: None,
            exact_s: None,
            exporting: false,
            placeholders: HashMap::new(),
            media: r.media,
            use_proxies: true,
            compounds: r.compounds,
            multicams: r.multicams,
            nested: HashMap::new(),
            depth: 0,
            compositor,
            fps: seq.fps.max(1.0),
            blur_samples: BLUR_SAMPLES,
            streams: HashMap::new(),
            stills: HashMap::new(),
            slot_images: HashMap::new(),
            takes: HashMap::new(),
            take_looks: Default::default(),
            made: Default::default(),
            backdrop: None,
            picture_backdrop: None,
            frames: HashMap::new(),
            preview,
            out,
            proxies: HashMap::new(),
            mask_images: HashMap::new(),
            look_inputs: HashMap::new(),
            morphs: Vec::new(),
            take_inputs: HashMap::new(),
            mattes: HashMap::new(),
            curve_tables: HashMap::new(),
            screens: Default::default(),
            show_views: false,
            bare: None,
            placed: Vec::new(),
            canvas: None,
            loupe_pointers: None,
            lens: None,
            pointers_for: 0,
            screens_for: 0,
            zero_copy: false,
            scope_link: None,
            #[cfg(windows)]
            visual: 0,
            #[cfg(any(target_os = "ios", target_os = "macos", target_os = "android"))]
            layer: 0,
        })
    }

    /// At most how many moments a frame is drawn at for the zoom track's and clips' motion blur
    /// (0 turns it off; 24 unless set): a player that can't keep up can ask for fewer.
    pub fn set_motion_blur_samples(&mut self, most: usize) {
        self.blur_samples = most;
    }

    /// Whether the stage's viewing aids are drawn (a chroma key's matte, the picture without its
    /// key; a grade's qualifier matte): they are in no export, which leaves this off.
    pub fn set_show_views(&mut self, on: bool) {
        self.show_views = on;
    }

    /// Half of a picture as a mask (the left of `split`, or the right), multiplied by the mask
    /// `own` it already has; in `mask_images` by its id.
    fn half_mask(&mut self, size: (u32, u32), split: f32, left: bool, own: Option<u64>) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (size, split.to_bits(), left, own).hash(&mut h);
        let key = h.finish();
        if self.mask_images.contains_key(&key) {
            return key;
        }
        let (w, h) = crate::mask::size_for(size);
        let edge = (split.clamp(0.0, 1.0) * w as f32).round() as u32;
        let mut alpha = vec![0u8; (w * h) as usize];
        let own = own.and_then(|id| self.mask_images.get(&id)).filter(|m| m.size == (w, h));
        for y in 0..h {
            for x in 0..w {
                let i = (y * w + x) as usize;
                if (x < edge) == left {
                    alpha[i] = own.map_or(255, |m| m.alpha[i]);
                }
            }
        }
        self.mask_images.insert(key, crate::mask::MaskImage { alpha, size: (w, h), id: key });
        key
    }

    /// A key as it's drawn: its viewing aid dropped unless they're shown.
    fn viewed_key(&self, key: Option<crate::sequence::Keyer>) -> Option<crate::sequence::Keyer> {
        match key {
            Some(crate::sequence::Keyer::Chroma {
                color,
                similarity,
                smoothness,
                spill,
                wrap,
                clip_black,
                clip_white,
                ..
            }) if !self.show_views => Some(crate::sequence::Keyer::Chroma {
                color,
                similarity,
                smoothness,
                spill,
                wrap,
                clip_black,
                clip_white,
                view: crate::sequence::KeyView::Result,
            }),
            k => k,
        }
    }

    /// Frames for a preview: at most `max`, and BGRA (as a window draws them); `None`: the
    /// sequence's own size, RGBA (for the export). Smaller frames are quicker to decode, draw
    /// and show.
    pub fn set_preview(&mut self, max: Option<(u32, u32)>) {
        let was = self.preview.is_some();
        self.preview = max;
        let out = out_size(self.seq.size, max);
        if (out != self.out || was != max.is_some())
            && let Ok(c) = Compositor::new_with(out, Look::default(), max.is_some())
        {
            self.compositor = c;
            self.out = out;
            self.takes.clear();
            self.take_looks.borrow_mut().clear();
            self.streams.clear();
            self.attach();
        }
    }

    /// macOS: previews drawn into IOSurfaces the window shows as they are (see
    /// [`SequenceRenderer::shown`]). Elsewhere it does nothing.
    /// The scopes panel and false colour of the viewer this preview is for (see
    /// [`crate::scopes`]): run on every frame drawn while the link wants them. `None`: none.
    pub fn set_scope_link(&mut self, link: Option<crate::scopes::ScopeLink>) {
        self.scope_link = link;
        self.compositor.set_scope_link(if self.preview.is_some() { self.scope_link.clone() } else { None });
    }

    pub fn set_zero_copy(&mut self, on: bool) {
        self.zero_copy = on;
        self.attach();
    }

    /// Windows: previews presented into `visual` (an `IDCompositionVisual*` the caller keeps
    /// alive), with zero copy on; `None`: read back.
    #[cfg(windows)]
    pub fn set_visual(&mut self, visual: Option<*mut std::ffi::c_void>) {
        self.visual = visual.map_or(0, |v| v as usize);
        // (a new compositor: the old one's surface goes with it)
        if let Ok(c) = crate::compose::Compositor::new_with(self.out, Look::default(), self.preview.is_some()) {
            self.compositor = c;
            self.takes.clear();
            self.take_looks.borrow_mut().clear();
            self.streams.clear();
        }
        self.attach();
    }

    /// iOS, macOS, Android: previews presented into `layer` (a `CAMetalLayer*`, on Android an
    /// `ANativeWindow*`, the caller keeps alive and shows, sized by the preview) instead of read back: [`SequenceRenderer::frame`] then returns
    /// nothing. `None`: read back again. False if the layer can't take them (read back as before).
    ///
    /// # Safety
    /// `layer` must be a valid `CAMetalLayer` for as long as this renderer presents into it.
    #[cfg(any(target_os = "ios", target_os = "macos", target_os = "android"))]
    pub unsafe fn present_into_layer(&mut self, layer: Option<*mut std::ffi::c_void>) -> bool {
        self.layer = layer.map_or(0, |l| l as usize);
        if self.layer == 0 {
            self.compositor.detach_layer();
            return true;
        }
        self.attach();
        self.compositor.presents_into_layer()
    }

    /// iOS, macOS: whether previews are presented into a layer.
    #[cfg(any(target_os = "ios", target_os = "macos", target_os = "android"))]
    pub fn presents_into_layer(&self) -> bool {
        self.compositor.presents_into_layer()
    }

    fn attach(&mut self) {
        // (a new compositor of a preview: the viewer's scopes with it)
        if self.preview.is_some() && self.scope_link.is_some() && !self.compositor.has_scopes() {
            self.compositor.set_scope_link(self.scope_link.clone());
        }
        // (what was put on its GPU goes with the one before)
        self.stills.clear();
        (self.backdrop, self.picture_backdrop) = (None, None);
        // (a preview only: an export reads its frames back)
        #[cfg(any(target_os = "ios", target_os = "macos", target_os = "android"))]
        if self.layer != 0 && self.preview.is_some() && !self.compositor.presents_into_layer() {
            // SAFETY: the caller of present_into_layer keeps the layer alive while it's set
            unsafe { self.compositor.attach_layer(self.layer as *mut std::ffi::c_void) };
        }
        #[cfg(target_os = "macos")]
        if self.zero_copy && self.preview.is_some() {
            self.compositor.attach_surface();
        }
        #[cfg(windows)]
        if self.zero_copy && self.preview.is_some() && self.visual != 0 {
            self.compositor.attach_visual(self.visual as *mut std::ffi::c_void);
        }
    }

    /// The frame at `t` for the player.
    pub fn shown(&mut self, t: u64) -> Shown {
        let pixels = self.frame(t);
        #[cfg(target_os = "macos")]
        if pixels.is_empty()
            && let Some(f) = self.compositor.surface_frame()
        {
            return Shown::Surface(f);
        }
        #[cfg(windows)]
        if pixels.is_empty() && self.compositor.presents() {
            return Shown::Presented;
        }
        Shown::Pixels(pixels)
    }

    /// Frames for the player from `from` to the end (see [`SequenceRenderer::play`]).
    pub fn play_shown(&mut self, from: u64, mut each: impl FnMut(u64, Shown) -> bool) {
        let end = self.seq.duration_ms();
        // frames on the canvas's grid (exact at 29.97: crate::timecode)
        let rate = crate::timecode::Rate::of_fps(self.fps);
        let mut i = rate.frame_from(from);
        loop {
            let t = rate.start_of(i);
            if t >= end {
                break;
            }
            let f = self.shown(t);
            if !each(t, f) {
                break;
            }
            i += 1;
        }
    }

    /// Frames for the player from `from` to the end, each made only once `due(t)` says so:
    /// `Some(true)` make it now, `Some(false)` skip it (late), `None` stop. For frames presented
    /// as they're made (Windows's player visual): made ahead, they'd show early.
    pub fn play_paced(
        &mut self,
        from: u64,
        mut due: impl FnMut(u64) -> Option<bool>,
        mut each: impl FnMut(u64, Shown) -> bool,
    ) {
        let end = self.seq.duration_ms();
        // frames on the canvas's grid (exact at 29.97: crate::timecode)
        let rate = crate::timecode::Rate::of_fps(self.fps);
        let mut i = rate.frame_from(from);
        loop {
            let t = rate.start_of(i);
            if t >= end {
                break;
            }
            i += 1;
            match due(t) {
                None => break,
                Some(false) => continue,
                Some(true) => {}
            }
            let f = self.shown(t);
            if !each(t, f) {
                break;
            }
        }
    }

    /// Windows: whether previews are presented into the player's visual.
    pub fn presents(&self) -> bool {
        #[cfg(windows)]
        return self.compositor.presents();
        #[cfg(not(windows))]
        return false;
    }

    /// The size frames come at.
    pub fn out_size(&self) -> (u32, u32) {
        self.out
    }

    /// Result pixels to frame pixels.
    fn k(&self) -> f32 {
        self.out.0 as f32 / self.seq.size.0.max(1) as f32
    }

    /// Whether a preview reads proxies where there are (a project's `proxies`; on at first).
    pub fn set_proxies(&mut self, on: bool) {
        if self.use_proxies != on {
            self.use_proxies = on;
            self.proxies.clear();
        }
    }

    /// Takes a changed sequence, or another canvas's (readers of clips that changed size start
    /// again).
    pub fn set(&mut self, seq: SeqRef<'_>) -> Result<(), MediaError> {
        let out = out_size(seq.size, self.preview);
        if seq.size != self.seq.size || out != self.out {
            self.compositor =
                Compositor::new_with(out, Look::default(), self.preview.is_some()).map_err(MediaError::Failed)?;
            self.out = out;
            self.takes.clear();
            self.take_looks.borrow_mut().clear();
            self.attach();
        }
        self.fps = seq.fps.max(1.0);
        // a studio_take whose zooms changed: its camera made again
        for m in seq.media {
            if media_of(&self.media, m.id).is_some_and(|old| old.zooms != m.zooms) {
                match (&m.zooms, self.takes.get_mut(&m.id)) {
                    (Some(z), Some((r, _))) => r.set_zooms(z),
                    _ => {
                        self.takes.remove(&m.id);
                    }
                }
            }
        }
        let r = crate::variables::Resolved::of(seq);
        (self.seq, self.scenes) = crate::scene_clips::unfold(r.seq, &r.compounds);
        self.media = r.media;
        self.compounds = r.compounds;
        self.multicams = r.multicams;
        self.variables = r.variables;
        self.values = r.values;
        self.bare = None;
        self.proxies.clear();
        self.take_inputs.clear();
        // (where the takes' pointers are on the frame goes by their screens' clips)
        let screens = self.screens_hash();
        if std::mem::replace(&mut self.screens_for, screens) != screens {
            self.canvas = None;
            self.loupe_pointers = None;
        }
        let alive: Vec<Id> = self.seq.tracks.iter().flat_map(|t| t.clips.iter().map(|c| c.id)).collect();
        self.streams.retain(|id, _| alive.contains(id));
        let scenes: Vec<Id> = self.scenes.runs.iter().map(|r| r.clip.id).collect();
        self.nested.retain(|id, _| alive.contains(id) || scenes.contains(id));
        self.screens.keep(&alive);
        Ok(())
    }

    /// Draws a studio_take with its look again (the look changed).
    pub fn forget_studio_take(&mut self, media: Id) {
        self.takes.remove(&media);
        self.take_looks.borrow_mut().remove(&media);
        self.loupe_pointers = None;
    }

    /// A studio_take's card in its picture (its rounded, shadowed edge, as fractions cut from
    /// the left, top, right and bottom) and its corners (a fraction of the card's short side);
    /// `None` for other media, or a take with no space around its screen.
    fn take_card(&self, m: &Media) -> Option<((f32, f32, f32, f32), f32)> {
        let folder = m.studio_take.as_ref().filter(|_| m.fills_frame())?;
        let look = *self.take_looks.borrow_mut().entry(m.id).or_insert_with(|| {
            let path = m.look.clone().unwrap_or_else(|| folder.join("edit.json"));
            Edit::load(&path).map(|e| e.look).unwrap_or_default()
        });
        if look.padding <= 0.0 {
            return None;
        }
        let (w, h) = (self.seq.size.0 as f32, self.seq.size.1.max(1) as f32);
        let pad = h * (look.padding + look.inset);
        let aspect = if m.width > 0 && m.height > 0 { m.width as f32 / m.height as f32 } else { w / h };
        let (x, y, bw, bh) = fit(aspect, pad, pad, w - 2.0 * pad, h - 2.0 * pad);
        let i = h * look.inset;
        let (x, y, bw, bh) = (x - i, y - i, bw + 2.0 * i, bh + 2.0 * i);
        Some(((x / w, y / h, 1.0 - (x + bw) / w, 1.0 - (y + bh) / h), look.radius))
    }

    pub fn sequence(&self) -> &Sequence {
        &self.seq
    }

    /// The sequence it draws (filled in from the project's variables), with its media.
    pub fn seq(&self) -> SeqRef<'_> {
        SeqRef::new(&self.media, &self.seq)
            .with_compounds(&self.compounds)
            .with_multicams(&self.multicams)
            .with_values(&self.variables, &self.values)
    }

    /// Where web compositions' pictures come from from now on (`None`: their bakes, else
    /// placeholder cards). Compound clips' renderers take it too.
    pub fn set_frame_source(&mut self, source: Option<Arc<dyn FrameSource>>) {
        for n in self.nested.values_mut() {
            n.set_frame_source(source.clone());
        }
        self.frame_source = source;
    }

    /// A clip's medium's own time (seconds) at timeline time `t`, held at its first or last
    /// frame outside it: from the export's exact time when there is one, else from `t`.
    fn source_time_s(&self, clip: &Clip, t: u64) -> f64 {
        let now = self.exact_s.map_or(t as f64, |s| s * 1000.0);
        let (start, len) = (clip.start_ms as f64, clip.len_ms() as f64);
        let rel = now - start;
        let rel = if (0.0..len).contains(&rel) { rel } else { rel.clamp(0.0, (len - 1.0).max(0.0)) };
        ((clip.in_ms as f64 + clip.advance(rel)) / 1000.0).min(clip.out_ms as f64 / 1000.0)
    }

    /// A composition clip's picture at `t`: from the frame source; else its bake when it was made
    /// from what the composition and its values are now (`None`, with `media` turned into that
    /// video, to be read as one); else a placeholder card.
    fn composition_picture(&mut self, clip: &Clip, media: &mut Media, t: u64) -> Option<(Picture, (u32, u32), bool)> {
        let values = crate::variables::composition_values(media, clip, &self.values);
        let size = composition_size(media);
        if let Some(source) = self.frame_source.clone() {
            let req = FrameRequest {
                media,
                values: &values,
                time_s: self.source_time_s(clip, t),
                size,
                preview: !self.exporting,
            };
            if let Some(px) = source.frame(&req).filter(|px| px.len() == size.0 as usize * size.1 as usize * 4) {
                return Some((Picture::Rgba(px.to_vec()), size, true));
            }
        }
        let bake = media.composition.as_ref().and_then(|c| c.bake_for(&media.path, &values)).filter(|p| p.is_file());
        match bake {
            Some(path) => {
                media.path = path;
                media.kind = MediaKind::Video;
                media.composition = None;
                media.audio.clear();
                None
            }
            None => Some(self.placeholder(media)),
        }
    }

    /// A composition's placeholder card: its name on a neutral card its shape (at most 960
    /// pixels across), drawn once.
    fn placeholder(&mut self, media: &Media) -> (Picture, (u32, u32), bool) {
        let name = Some(media.name.trim()).filter(|n| !n.is_empty()).unwrap_or("Composition").to_string();
        if let Some((n, px, size)) = self.placeholders.get(&media.id)
            && *n == name
        {
            return (Picture::Rgba(px.clone()), *size, true);
        }
        let (w, h) = composition_size(media);
        let k = (960.0 / w.max(h) as f32).min(1.0);
        let (cw, ch) = (even(w as f32 * k), even(h as f32 * k));
        let card = self.made.get(&Content::Shape(ShapeStyle {
            shape: ShapeKind::Rectangle,
            width: cw as f32,
            height: ch as f32,
            fill: Some((0x2B2E35, 0.92)),
            stroke: None,
            radius: cw.min(ch) as f32 * 0.04,
        }));
        let words = self.made.get(&Content::Text(TextStyle {
            text: name.clone(),
            size: (ch as f32 * 0.09).clamp(12.0, 96.0),
            color: 0xD8DAE0,
            bold: true,
            align: 1,
            background: None,
            outline: None,
            width: cw as f32 * 0.8,
            font: None,
        }));
        let mut px = card.rgba;
        let (pw, ph) = card.size;
        let (ox, oy) = ((pw as i64 - words.size.0 as i64) / 2, (ph as i64 - words.size.1 as i64) / 2);
        // the words over the card (both premultiplied)
        for y in 0..words.size.1 as i64 {
            for x in 0..words.size.0 as i64 {
                let (dx, dy) = (x + ox, y + oy);
                if dx < 0 || dy < 0 || dx >= pw as i64 || dy >= ph as i64 {
                    continue;
                }
                let s = ((y * words.size.0 as i64 + x) * 4) as usize;
                let d = ((dy * pw as i64 + dx) * 4) as usize;
                let a = words.rgba[s + 3] as u32;
                if a == 0 {
                    continue;
                }
                for c in 0..4 {
                    px[d + c] = (words.rgba[s + c] as u32 + px[d + c] as u32 * (255 - a) / 255).min(255) as u8;
                }
            }
        }
        self.placeholders.insert(media.id, (name, px.clone(), card.size));
        (Picture::Rgba(px), card.size, true)
    }

    /// Where a clip's picture sits (its centre and drawn size, result pixels) at `t`: by its
    /// transform there, the medium fitted to the frame (made pictures at their own size).
    pub fn placement(
        &self,
        clip: &Clip,
        media: Option<&Media>,
        made: Option<(u32, u32)>,
        t: u64,
    ) -> ((f32, f32), (f32, f32)) {
        let (w, h) = (self.seq.size.0 as f32, self.seq.size.1 as f32);
        let tr = clip.transform_at(t);
        let (bw, bh) = match (made, media) {
            (Some(s), _) => (s.0 as f32, s.1 as f32),
            (None, Some(m)) if !m.fills_frame() && m.width > 0 => {
                let (_, _, bw, bh) = fit(m.width as f32 / m.height.max(1) as f32, 0.0, 0.0, w, h);
                (bw, bh)
            }
            _ => (w, h),
        };
        ((w / 2.0 + tr.x, h / 2.0 + tr.y), (bw * tr.scale, bh * tr.scale))
    }

    /// The picture of one clip at timeline time `t` (held at its edge frame outside it):
    /// its pixels, its size, and whether it's premultiplied (made pictures).
    fn picture(&mut self, clip: &Clip, t: u64) -> Option<(Picture, (u32, u32), bool)> {
        let media = media_of(&self.media, clip.media).filter(|_| clip.compound.is_none() && clip.content.is_none());
        let screen = media.filter(|m| m.screen.is_some()).cloned();
        let fills_frame = media.is_some_and(Media::fills_frame);
        let full = media.map(|m| m.width.max(1));
        // Face blur on it (its own or its track's): nothing past here ever has its faces as they
        // are, whatever it's drawn with or through
        let hide = self.hide_of(clip, t);
        // (a take across the frame: hidden before its look is drawn round it)
        let (mut picture, size, premultiplied) = self.plain_picture(clip, t, hide.as_ref().filter(|_| fills_frame))?;
        if let Some(hide) = hide.filter(|_| !fills_frame) {
            let from = self.compositor.as_texture(&picture, size)?;
            let scale = (from.width() as f32 / full.unwrap_or(size.0) as f32).min(1.0);
            let hidden = crate::face_blur::hidden(&from, &hide, scale).ok()?;
            #[cfg(any(target_os = "macos", target_os = "ios"))]
            if let Picture::Buffer(b) = &picture {
                self.compositor.keep_until_drawn(b.clone());
            }
            picture = Picture::Texture(hidden);
        }
        // a take's screen: its zoom, pointer, clicks and keys over what's left of it
        if let Some(m) = screen {
            return Some(self.screened(clip, &m, t, picture, size));
        }
        Some((picture, size, premultiplied))
    }

    /// The time of its medium whose picture clip `clip` shows at `t`: a raw take's a little before,
    /// where the show had one captured a moment earlier ([`crate::take_screen::late`]).
    fn shown_ms(&self, clip: &Clip, t: u64) -> u64 {
        let s = clip.source_held(t);
        let late =
            media_of(&self.media, clip.media).filter(|_| clip.object.is_some()).map(|m| crate::take_screen::late(m, s));
        s.saturating_add_signed(-(late.unwrap_or(0) as i64))
    }

    /// What Face blur hides of clip `clip`'s picture at `t` (`None`: it has none on).
    fn hide_of(&self, clip: &Clip, t: u64) -> Option<crate::face_blur::Hide> {
        if clip.content.is_some() {
            return None;
        }
        let own = clip.effects_at(t);
        let on = match crate::face_blur::on(&own) {
            Some(e) => e.clone(),
            None => {
                let (i, _) = self.seq.find(clip.id)?;
                crate::face_blur::on(&self.seq.tracks[i].effects)?.clone()
            }
        };
        let media = media_of(&self.media, clip.media).filter(|_| clip.compound.is_none());
        let source = match clip.angle {
            Some(_) => crate::multicam::picture_source(self.seq(), clip, t)?,
            None => self.shown_ms(clip, t),
        };
        Some(crate::face_blur::hide(&on, media, source))
    }

    /// Clip `clip`'s picture at `t` as recorded (`hide`: what's hidden of a take's screen, which
    /// comes with its look drawn round it).
    fn plain_picture(
        &mut self,
        clip: &Clip,
        t: u64,
        hide: Option<&crate::face_blur::Hide>,
    ) -> Option<(Picture, (u32, u32), bool)> {
        if let Some(content) = clip.content_at(t) {
            let r = match (&content, clip.active_word(t)) {
                (Content::Text(style), Some(a)) => self.made.get_highlighted(style, &clip.highlight, a),
                _ => self.made.get(&content),
            };
            return Some((Picture::Rgba(r.rgba), r.size, true));
        }
        if let Some(id) = clip.compound {
            return self.compound_picture(clip, id, t);
        }
        let mut media = media_of(&self.media, clip.media)?.clone();
        // a web composition: from the frame source, else its bake (read below as a video), else
        // a placeholder
        if media.kind == MediaKind::Composition
            && let Some(p) = self.composition_picture(clip, &mut media, t)
        {
            return Some(p);
        }
        // a multicam cut: its angle's medium at the multicam's time (nothing where it hasn't
        // started or has ended)
        let s = match clip.angle {
            Some(_) => crate::multicam::picture_source(self.seq(), clip, t)?,
            None => self.shown_ms(clip, t),
        };
        if let Some(folder) = media.studio_take.as_ref().filter(|_| media.fills_frame()) {
            // a preview reads the screen's proxy when there is one
            let proxy = if self.preview.is_some() && self.use_proxies {
                self.proxies.entry(media.id).or_insert_with(|| media.proxy()).clone()
            } else {
                None
            };
            if self.takes.get(&media.id).is_none_or(|(_, used)| *used != proxy) {
                let mut source = Source::of_studio_take(folder)?;
                if let Some(p) = &proxy {
                    source.video = p.clone();
                }
                let look = media.look.clone().unwrap_or_else(|| folder.join("edit.json"));
                let mut edit = Edit::load(&look).unwrap_or_else(|_| Edit::new(media.duration_ms.max(1)));
                edit.size = self.out;
                edit.clips = Edit::new(media.duration_ms.max(1)).clips;
                // the zooms as edited on the zoom track
                if let Some(z) = &media.zooms {
                    edit.zooms = z.clone();
                }
                let r = Renderer::new(source, &edit).ok()?;
                self.takes.insert(media.id, (r, proxy));
            }
            let fps = self.fps;
            let frame = self.takes.get_mut(&media.id)?.0.source_frame_hiding(s, fps, hide)?;
            return Some((Picture::Rgba(frame), self.out, false));
        }
        if media.kind == MediaKind::Image {
            if let std::collections::hash_map::Entry::Vacant(e) = self.stills.entry(media.id) {
                let k = (2048.0 / media.width.max(media.height).max(1) as f32).min(1.0);
                let size = (even(media.width as f32 * k), even(media.height as f32 * k));
                // (put on the GPU once: its bytes copied there again for each frame cost more than
                // drawing everything else)
                let px = Picture::Rgba(media::frame_at(&media.path, 0, size).ok()?);
                let kept = self.compositor.as_texture(&px, size).map_or(px, Picture::Texture);
                e.insert((kept, size));
            }
            let (picture, size) = self.stills.get(&media.id)?;
            return Some((picture.clone(), *size, false));
        }
        // the size it's drawn at (enough for its largest scale), never more than the file's own
        let (_, draw) = self.placement(clip, Some(&media), None, t);
        let biggest = clip
            .keyframes
            .iter()
            .map(|k| k.transform.scale)
            .chain(clip.keys_of("scale").iter().map(|k| k.v))
            .fold(clip.transform.scale, f32::max);
        // (one object of a shared video is read as it is: it's cut from a decode at full size)
        // (nor is a take's screen: its zooms and pointer are drawn on it at its own size, as live; in a
        // preview as large as its zooms need)
        let closest = media.screen.as_ref().map(|_| clip.zooms.iter().map(|z| z.scale).fold(1.0f32, f32::max));
        let biggest = biggest * closest.unwrap_or(1.0);
        let k = if crate::slots::is_slot(&media.path) || (closest.is_some() && self.preview.is_none()) {
            1.0
        } else {
            (draw.0 * self.k() / clip.transform_at(t).scale.max(0.01) * biggest / media.width.max(1) as f32).min(1.0)
        };
        let size = (even(media.width as f32 * k), even(media.height as f32 * k));
        // a preview reads the proxy when there is one
        let proxy = if self.preview.is_some() && self.use_proxies {
            self.proxies.entry(media.id).or_insert_with(|| media.proxy()).clone()
        } else {
            None
        };
        let file = proxy.unwrap_or_else(|| media.path.clone());
        if self.streams.get(&clip.id).is_none_or(|s| s.size() != size || s.path() != file || s.fps() != self.fps) {
            let stream = Stream::new(&file, size, self.fps);
            // (a part of a raw take that knows what was live: the same picture however it's come to)
            let live = clip.object.is_some();
            self.streams.insert(clip.id, if live { stream.on_grid() } else { stream });
        }
        // as the decoder gave it: on macOS and iOS perhaps its own buffer, drawn with no copy
        let picture = self.streams.get_mut(&clip.id)?.picture(s)?.clone();
        Some((picture, size, false))
    }

    /// White across the frame (a dip to white).
    fn white(&self, opacity: f32) -> Pic {
        let (w, h, k) = (self.seq.size.0 as f32, self.seq.size.1 as f32, self.k());
        Pic {
            picture: Picture::Rgba(vec![255; 16]),
            size: (2, 2),
            center: (w / 2.0 * k, h / 2.0 * k),
            draw: (w * k, h * k),
            rotation: 0.0,
            opacity,
            premultiplied: false,
            filter: Default::default(),
            masks: Vec::new(),
            effects: Vec::new(),
            time: 0.0,
            uv: (0.0, 0.0, 1.0, 1.0),
            turn: 0.0,
            cut: None,
            blend: Default::default(),
            key: None,
            mask: None,
            matte: None,
            unpremultiply: Unpremultiply::No,
            linear: false,
            keep: None,
            tilt: (0.0, 0.0),
            adjust: false,
            grade: None,
            curves: None,
            looks: None,
        }
    }

    /// How long the medium a stinger, scene or composition plays over its cut runs: its own
    /// length at its own pace, no longer than the transition (a picture: all of it).
    fn over_length(&self, tn: &crate::sequence::Transition, m: Option<&Media>) -> u64 {
        match m {
            Some(m) if m.kind != MediaKind::Image && m.duration_ms > 0 => m.duration_ms.min(tn.duration_ms),
            _ => tn.duration_ms,
        }
    }

    /// Shows only the part of `pics` (one side of a transition) past the edge of a brightness
    /// reveal, through its own masks: the side's own picture's brightness, or the luma matte's
    /// (`matte`: a picture swept through by the edge, or a video whose every frame is the
    /// reveal, stretched over the transition's `window`).
    fn luma_reveal(
        &mut self,
        l: &crate::transitions::Luma,
        tn: &crate::sequence::Transition,
        matte: Option<&Media>,
        window: (u64, u64),
        t: u64,
        pics: &mut [Pic],
    ) {
        use crate::transitions::LumaOf;
        let Some(first) = pics.first() else { return };
        let l = *l;
        let read: Option<(Picture, (u32, u32))> = match (l.of, matte) {
            (LumaOf::Matte, Some(m)) => {
                let len = (window.1 - window.0).max(1);
                let mut c = Clip::new(m.id, window.0, len);
                c.id = derived_id(Id(uuid_of(tn, m.id)), 2);
                if m.kind == MediaKind::Video && m.duration_ms > 0 {
                    // a video matte: the whole of it over the transition, each frame the reveal
                    c.out_ms = m.duration_ms;
                    c.speed = m.duration_ms as f32 / len as f32;
                }
                self.picture(&c, t).map(|(p, size, _)| (p, size))
            }
            _ => Some((first.picture.clone(), first.size)),
        };
        let Some((picture, size)) = read else { return };
        let video = l.of == LumaOf::Matte && matte.is_some_and(|m| m.kind == MediaKind::Video);
        // drawn small: a brightness edge is soft
        let Some((alpha, (mw, mh))) = l.mask(&picture.rgba(), size, 256, video) else { return };
        let (mw, mh) = (mw as usize, mh as usize);
        for (n, p) in pics.iter_mut().enumerate() {
            let mut a = alpha.clone();
            // through the side's own masks as well
            if let Some(own) = p.mask.and_then(|id| self.mask_images.get(&id)) {
                let (ow, oh) = (own.size.0.max(1) as usize, own.size.1.max(1) as usize);
                for y in 0..mh {
                    for x in 0..mw {
                        let o = own.alpha[(y * oh / mh) * ow + x * ow / mw] as u32;
                        let i = y * mw + x;
                        a[i] = (a[i] as u32 * o / 255) as u8;
                    }
                }
            }
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            ("luma", t, l.at.to_bits(), n, p.mask, a.len()).hash(&mut h);
            a.hash(&mut h);
            let id = h.finish();
            self.mask_images.insert(id, crate::mask::MaskImage { alpha: a, size: (mw as u32, mh as u32), id });
            p.mask = Some(id);
        }
    }

    /// Where a take's pointer was at timeline time `t` in `clip` (fractions of the frame), from
    /// its input log; `None` for a clip that isn't a take's, or with no pointer then.
    fn pointer_in_frame(&mut self, clip: &Clip, t: u64) -> Option<(f32, f32)> {
        let m = media_of(&self.media, clip.media)?.clone();
        if m.screen.is_some() {
            return self.screen_pointer(clip, &m, t);
        }
        let folder = m.studio_take.clone()?;
        let input = self
            .take_inputs
            .entry(m.id)
            .or_insert_with(|| {
                let log = lightair_store::input_log::Log::read(&folder.join("input.bin")).ok()?;
                let look = m.look.clone().unwrap_or_else(|| folder.join("edit.json"));
                let edit = Edit::load(&look).unwrap_or_else(|_| Edit::new(m.duration_ms.max(1)));
                Some(std::sync::Arc::new((log, edit)))
            })
            .clone()?;
        let (log, edit) = &*input;
        let (mut ox, mut oy, mut dw, mut dh) = (0.0, 0.0, 1.0f32, 1.0f32);
        for r in &log.records {
            match r.entry {
                lightair_store::input_log::Entry::Display { x, y } => (ox, oy) = (x, y),
                lightair_store::input_log::Entry::DisplaySize { w, h } => (dw, dh) = (w.max(1.0), h.max(1.0)),
                _ => {}
            }
        }
        let (px, py) = log.pointer_at(std::time::Duration::from_millis(clip.source_held(t)))?;
        let (nx, ny) = (((px - ox) / dw).clamp(0.0, 1.0), ((py - oy) / dh).clamp(0.0, 1.0));
        // the screen inside the take's picture (its look's padding), the picture placed by its
        // clip
        let (fw, fh) = (self.seq.size.0 as f32, self.seq.size.1 as f32);
        let pad = (edit.look.padding + edit.look.inset) * fh;
        let aspect = m.width.max(1) as f32 / m.height.max(1) as f32;
        let sb = crate::compose::fit(aspect, pad, pad, fw - 2.0 * pad, fh - 2.0 * pad);
        let (center, draw) = self.placement(clip, Some(&m), None, t);
        let (bx, by) = (center.0 - draw.0 / 2.0, center.1 - draw.1 / 2.0);
        let (kx, ky) = (draw.0 / fw, draw.1 / fh);
        Some(((bx + (sb.0 + nx * sb.2) * kx) / fw, (by + (sb.1 + ny * sb.3) * ky) / fh))
    }

    /// A morph cut's two frames (the last before its `window`'s middle and the first after)
    /// and the motion between them, found once.
    fn morph(&mut self, a: &Clip, b: &Clip, window: (u64, u64)) -> Option<std::sync::Arc<crate::morph::Morph>> {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (a.id, b.id, a.in_ms, a.out_ms, b.in_ms, b.out_ms, window, self.out).hash(&mut h);
        let key = h.finish();
        if let Some((_, m)) = self.morphs.iter().find(|(k, _)| *k == key) {
            return Some(m.clone());
        }
        let (pa, sa, _) = self.picture(a, window.0.max(a.start_ms).min(a.end_ms().saturating_sub(1)))?;
        let pa = pa.rgba().into_owned();
        let (pb, sb, _) =
            self.picture(b, window.1.saturating_sub(1).clamp(b.start_ms, b.end_ms().saturating_sub(1)))?;
        let pb = pb.rgba().into_owned();
        let (pb, sb) = if sb == sa { (pb, sb) } else { (resized(&pb, sb, sa), sa) };
        let m = std::sync::Arc::new(crate::morph::Morph::study(&pa, &pb, sb)?);
        self.morphs.push((key, m.clone()));
        if self.morphs.len() > 3 {
            self.morphs.remove(0);
        }
        Some(m)
    }

    /// The Move transitions under way at `t`: their cut, how far through (eased) and their
    /// track.
    fn moves_at(&self, t: u64) -> Vec<(u64, f32, usize)> {
        let mut out = Vec::new();
        for (ti, tr) in self.seq.pictured() {
            for w in tr.clips.windows(2).filter(|w| w[0].end_ms() == w[1].start_ms) {
                let Some(tn) = w[1].transition.filter(|tn| tn.kind == TransitionKind::Move) else { continue };
                let (s, e) = tn.window(w[1].start_ms);
                if t >= s && t < e {
                    let k = (t - s) as f32 / (e - s).max(1) as f32;
                    let k = tn.ease.apply(k).unwrap_or(k * k * (3.0 - 2.0 * k));
                    out.push((w[1].start_ms, k, ti));
                }
            }
        }
        out
    }

    /// How the `i`th of a track's `clips` moves under a Move transition on another track whose
    /// cut it carries on across (a clip ending there and the next starting there, of the same
    /// medium): from where it was to where it goes, as the transition goes.
    fn carried(&self, clips: &[Clip], i: usize, track: usize, moving: &[(u64, f32, usize)], t: u64) -> Option<Shift> {
        let c = &clips[i];
        let (cut, k, _) =
            moving.iter().copied().find(|(cut, _, tr)| *tr != track && (c.start_ms == *cut || c.end_ms() == *cut))?;
        let (before, after) =
            if c.start_ms == cut { (clips.get(i.checked_sub(1)?)?, c) } else { (c, clips.get(i + 1)?) };
        if before.end_ms() != cut || after.start_ms != cut || before.media != after.media {
            return None;
        }
        let m = media_of(&self.media, c.media);
        let (ca, da) = self.placement(before, m, None, cut.saturating_sub(1).max(before.start_ms));
        let (cb, db) = self.placement(after, m, None, cut);
        let (own_c, own_d) = self.placement(c, m, None, t);
        let lerp = |x: f32, y: f32| x + (y - x) * k;
        let (tc, td) = ((lerp(ca.0, cb.0), lerp(ca.1, cb.1)), (lerp(da.0, db.0), lerp(da.1, db.1)));
        let (fw, fh) = (self.seq.size.0.max(1) as f32, self.seq.size.1.max(1) as f32);
        let grow = ((td.0 / own_d.0.max(1e-3)) * (td.1 / own_d.1.max(1e-3))).max(0.0).sqrt();
        Some(Shift { dx: (tc.0 - own_c.0) / fw, dy: (tc.1 - own_c.1) / fh, grow, ..Shift::default() })
    }

    /// A transition's colour over the frame (a dip, a flash, a light leak), through its shape.
    fn colour_over(&mut self, o: &crate::transitions::Over) -> Pic {
        let mut p = self.white(o.opacity.clamp(0.0, 1.0));
        let px = [(o.colour >> 16) as u8, (o.colour >> 8) as u8, o.colour as u8, 255];
        p.picture = Picture::Rgba(px.repeat(4));
        p.blend = o.blend;
        if let Some(m) = &o.mask {
            // (drawn at the mask's own small size: a colour has no detail to keep)
            let size = (64, (64.0 * self.seq.size.1 as f32 / self.seq.size.0.max(1) as f32).round().max(1.0) as u32);
            let list = vec![m.clone()];
            let id = crate::mask::id_of(&list, size);
            if !self.mask_images.contains_key(&id)
                && let Some(img) = crate::mask::draw(&list, size)
            {
                self.mask_images.insert(id, img);
            }
            p.mask = Some(id);
        }
        p
    }

    /// The sequence's background (`Sequence::background`) as pictures to draw first; `main` is
    /// the main track's picture now, if there is one.
    fn background(&mut self, main: Option<&Pic>) -> Vec<Pic> {
        use crate::sequence::Background;
        // (in the frame's pixels: a preview's are fewer)
        let (w, h) = (self.seq.size.0 as f32 * self.k(), self.seq.size.1 as f32 * self.k());
        let full = |picture: Picture, size: (u32, u32)| Pic {
            picture,
            size,
            center: (w / 2.0, h / 2.0),
            draw: (w, h),
            rotation: 0.0,
            opacity: 1.0,
            premultiplied: false,
            filter: Default::default(),
            masks: Vec::new(),
            effects: Vec::new(),
            time: 0.0,
            uv: (0.0, 0.0, 1.0, 1.0),
            turn: 0.0,
            cut: None,
            blend: Default::default(),
            key: None,
            mask: None,
            matte: None,
            unpremultiply: Unpremultiply::No,
            linear: false,
            keep: None,
            tilt: (0.0, 0.0),
            adjust: false,
            grade: None,
            curves: None,
            looks: None,
        };
        let rgb = |c: u32| [(c >> 16) as u8, (c >> 8) as u8, c as u8, 255];
        match &self.seq.background {
            None => vec![],
            Some(Background::Color { color }) => vec![full(Picture::Rgba(rgb(*color).repeat(4)), (2, 2))],
            Some(bg @ (Background::Backdrop { .. } | Background::Gradient { .. })) => {
                let Some(g) = bg.gradient() else { return vec![] };
                // drawn once at most 640 wide or tall (the sampler smooths it up), kept while
                // the gradient and the frame's shape stay
                let k = (640.0 / w.max(h).max(1.0)).min(1.0);
                let size = (((w * k).round() as u32).max(2), ((h * k).round() as u32).max(2));
                if self.backdrop.as_ref().is_none_or(|(og, os, _)| *og != g || *os != size) {
                    let px = Picture::Rgba(g.raster(size.0, size.1));
                    let kept = self.compositor.as_texture(&px, size).map_or(px, Picture::Texture);
                    self.backdrop = Some((g, size, kept));
                }
                self.backdrop.iter().map(|(_, _, p)| full(p.clone(), size)).collect()
            }
            Some(Background::Picture { path }) => {
                // read once at most 1920 wide or tall, covering the frame, kept while it stays
                let k = (1920.0 / w.max(h).max(1.0)).min(1.0);
                let size = (((w * k).round() as u32).max(2), ((h * k).round() as u32).max(2));
                if self.picture_backdrop.as_ref().is_none_or(|(p, s, _)| p != path || *s != size) {
                    let px =
                        Background::Picture { path: path.clone() }.raster(size.0, size.1).filter(|px| !px.is_empty());
                    let kept = px
                        .map(Picture::Rgba)
                        .map(|px| self.compositor.as_texture(&px, size).map_or(px, Picture::Texture));
                    self.picture_backdrop = Some((path.clone(), size, kept));
                }
                self.picture_backdrop.iter().filter_map(|(_, _, p)| p.clone()).map(|p| full(p, size)).collect()
            }
            Some(Background::Blur { amount, dim }) => {
                let Some(m) = main else { return vec![] };
                // the picture as shown (its crop), scaled to cover the frame
                let (dw, dh) = (m.draw.0.abs().max(1.0), m.draw.1.abs().max(1.0));
                let s = (w / dw).max(h / dh);
                let mut filter = m.filter;
                filter.blur = amount.clamp(0.0, 1.0);
                filter.brightness = (filter.brightness - dim.clamp(0.0, 1.0)).max(-1.0);
                filter.vignette = 0.0;
                vec![Pic {
                    picture: m.picture.clone(),
                    size: m.size,
                    center: (w / 2.0, h / 2.0),
                    draw: (dw * s * m.draw.0.signum(), dh * s * m.draw.1.signum()),
                    rotation: 0.0,
                    opacity: 1.0,
                    premultiplied: m.premultiplied,
                    filter,
                    masks: Vec::new(),
                    effects: Vec::new(),
                    time: m.time,
                    uv: m.uv,
                    turn: m.turn,
                    cut: None,
                    blend: Default::default(),
                    key: None,
                    mask: None,
                    matte: None,
                    unpremultiply: Unpremultiply::No,
                    linear: false,
                    keep: None,
                    tilt: (0.0, 0.0),
                    adjust: false,
                    grade: None,
                    curves: None,
                    looks: None,
                }]
            }
        }
    }

    /// The canvas camera at timeline time `t` (the zoom track), made when the zooms or the
    /// clips change: a zoom that follows the pointer follows the take under it (its input log,
    /// through where its screen is in the frame).
    fn canvas_view(&mut self, t: u64) -> Option<crate::zoom::View> {
        if self.seq.zooms.is_empty() || self.seq.zooms_hidden {
            return None;
        }
        self.forget_moved_pointers();
        if self.canvas.as_ref().is_none_or(|(z, _)| *z != self.seq.zooms) {
            let pointers = self.take_pointers();
            let len = self.seq.zooms.iter().map(|z| z.end_ms).max().unwrap_or(0) + 2_000;
            let cam = match self.zooms_move_all() {
                true => crate::zoom::Camera::of_canvas(&self.seq.zooms, len, |t| pointers.at(t)),
                false => crate::zoom::Camera::build(&self.seq.zooms, len, |t| pointers.at(t)),
            };
            self.canvas = Some((self.seq.zooms.clone(), cam));
        }
        self.canvas.as_ref().map(|(_, c)| c.at(t))
    }

    /// The layout over `t` when it's one of your own, and that layout (cloned).
    fn yours_at(&self, t: u64) -> Option<(crate::edit::CamLayout, crate::edit::CustomLayout)> {
        let layouts = &self.seq.layouts;
        let i = layouts
            .iter()
            .position(|l| l.start_ms <= t && t < l.end_ms)
            .or_else(|| layouts.iter().rposition(|l| l.end_ms <= t))?;
        let l = &layouts[i];
        let custom =
            l.custom.and_then(|id| self.seq.custom_layout(id)).filter(|_| l.kind == crate::edit::LayoutKind::Yours)?;
        Some((l.clone(), custom.clone()))
    }

    /// A slot's box on the output (px) and its corners' radius.
    fn slot_box(&self, sl: &crate::edit::CustomSlot) -> ((f32, f32, f32, f32), f32) {
        let (ow, oh) = (self.out.0 as f32, self.out.1 as f32);
        let r = (sl.rect.0 * ow, sl.rect.1 * oh, sl.rect.2 * ow, sl.rect.3 * oh);
        let radius = r.2.min(r.3)
            * match sl.shape {
                crate::edit::SlotShape::Square => 0.0,
                crate::edit::SlotShape::Rounded => 0.12,
                crate::edit::SlotShape::Circle => 0.5,
            };
        (r, radius)
    }

    /// A soft shadow under box `r` (px, corners `radius`): the frame darkened under a larger,
    /// feathered box a little below. `strength` 1 soft, 2 strong.
    fn box_shadow(&self, r: (f32, f32, f32, f32), radius: f32, strength: u8) -> Pic {
        let (ow, oh) = (self.out.0 as f32, self.out.1 as f32);
        let (spread, opacity) = if strength >= 2 { (oh * 0.035, 0.7) } else { (oh * 0.02, 0.45) };
        let (cx, cy) = (r.0 + r.2 / 2.0, r.1 + r.3 / 2.0 + spread * 0.5);
        let (hw, hh) = (r.2 / 2.0 + spread * 0.5, r.3 / 2.0 + spread * 0.5);
        Pic {
            picture: Picture::Rgba(Vec::new()),
            size: self.out,
            center: (cx, cy),
            draw: (2.0 * hw, 2.0 * hh),
            rotation: 0.0,
            opacity,
            premultiplied: false,
            filter: crate::sequence::Filter { brightness: -0.6, ..Default::default() },
            masks: Vec::new(),
            effects: Vec::new(),
            time: 0.0,
            uv: ((cx - hw) / ow, (cy - hh) / oh, 2.0 * hw / ow, 2.0 * hh / oh),
            turn: 0.0,
            cut: Some(crate::compose::Cut {
                centre: (cx, cy),
                half: (hw, hh),
                radius: radius + spread * 0.5,
                feather: spread * 1.8,
                border: 0.0,
                border_color: [0.0; 4],
            }),
            blend: Default::default(),
            key: None,
            mask: None,
            matte: None,
            unpremultiply: Unpremultiply::Encoded,
            linear: false,
            keep: None,
            tilt: (0.0, 0.0),
            adjust: true,
            grade: None,
            curves: None,
            looks: None,
        }
    }

    /// Camera clip `c`'s slot's shadow at `t`, when its layout is one of your own and its slot
    /// has one.
    fn camera_shadow(&self, c: &Clip, t: u64) -> Option<Pic> {
        let (l, custom) = self.yours_at(t)?;
        let cameras = self.seq.cameras();
        let me = cameras.iter().position(|m| *m == c.media)?;
        let (fw, fh) = (self.seq.size.0 as f32, self.seq.size.1 as f32);
        let (by_camera, _) = l.yours_slots(fw / fh.max(1.0), cameras.len(), t, &custom);
        let sl = by_camera.get(me).copied().flatten().filter(|s| s.shadow > 0)?;
        let (r, radius) = self.slot_box(sl);
        // (it fades in and out with its camera)
        let mut p = self.box_shadow(r, radius, sl.shadow);
        p.opacity *= c.transform.opacity.clamp(0.0, 1.0);
        Some(p)
    }

    /// Your own layout's picture slots at `t`: each file covering (or fitted in) its box, its
    /// shape, border and shadow.
    fn slot_pictures(&mut self, t: u64) -> Vec<Pic> {
        let Some((l, custom)) = self.yours_at(t) else { return Vec::new() };
        let (fw, fh) = (self.seq.size.0 as f32, self.seq.size.1 as f32);
        let cameras = self.seq.cameras().len();
        let (_, pictures) = l.yours_slots(fw / fh.max(1.0), cameras, t, &custom);
        let pictures: Vec<crate::edit::CustomSlot> = pictures.into_iter().cloned().collect();
        let k = l.arrived(t);
        let mut out = Vec::new();
        for sl in &pictures {
            let crate::edit::SlotShows::Picture(file) = &sl.shows else { continue };
            if !self.slot_images.contains_key(file) {
                // (a picture's size as a medium reads it)
                let read = crate::sequence::Media::from_file(std::path::Path::new(file)).ok().and_then(|p| {
                    let s = (2048.0 / p.width.max(p.height).max(1) as f32).min(1.0);
                    let size = (even(p.width as f32 * s), even(p.height as f32 * s));
                    media::frame_at(std::path::Path::new(file), 0, size).ok().map(|f| (f, size))
                });
                self.slot_images.insert(file.clone(), read);
            }
            let Some(Some((rgba, (iw, ih)))) = self.slot_images.get(file).cloned() else { continue };
            let (r, radius) = self.slot_box(sl);
            if sl.shadow > 0 {
                let mut sh = self.box_shadow(r, radius, sl.shadow);
                sh.opacity *= k;
                out.push(sh);
            }
            let (iwf, ihf) = (iw as f32, ih as f32);
            let s = if sl.fit { (r.2 / iwf).min(r.3 / ihf) } else { (r.2 / iwf).max(r.3 / ihf) };
            let shown = if sl.fit { (iwf / 2.0, ihf / 2.0) } else { (r.2 / 2.0 / s, r.3 / 2.0 / s) };
            let oh = self.out.1 as f32;
            let border = sl.border.map(|(rgb, f)| {
                let c = |v: u32| ((v & 0xFF) as f32) / 255.0;
                ((f * oh) / s, [c(rgb >> 16), c(rgb >> 8), c(rgb), 1.0])
            });
            out.push(Pic {
                picture: Picture::Rgba(rgba),
                size: (iw, ih),
                center: (r.0 + r.2 / 2.0, r.1 + r.3 / 2.0),
                draw: (iwf * s, ihf * s),
                rotation: 0.0,
                opacity: k,
                premultiplied: false,
                filter: Default::default(),
                masks: Vec::new(),
                effects: Vec::new(),
                time: 0.0,
                uv: (0.0, 0.0, 1.0, 1.0),
                turn: 0.0,
                cut: Some(crate::compose::Cut {
                    centre: (iwf / 2.0, ihf / 2.0),
                    half: shown,
                    radius: radius / s,
                    feather: 1.0 / s,
                    border: border.map_or(0.0, |b| b.0),
                    border_color: border.map_or([0.0; 4], |b| b.1),
                }),
                blend: Default::default(),
                key: None,
                mask: None,
                matte: None,
                unpremultiply: Unpremultiply::No,
                linear: false,
                keep: None,
                tilt: (0.0, 0.0),
                adjust: false,
                grade: None,
                curves: None,
                looks: None,
            });
        }
        out
    }

    /// The loupe on the zoom track at `t`: its soft shadow (a picture over the frame) and where
    /// its lens is. It grows out of where it looks at its start and shrinks back into it at its
    /// end. `view` is the canvas camera at `t` (the loupe's place is carried through it).
    fn loupe_at(&mut self, t: u64, view: Option<crate::zoom::View>) -> Option<(Pic, Lens)> {
        if self.seq.zooms_hidden || !self.seq.zooms.iter().any(|z| z.loupe.is_some()) {
            return None;
        }
        let z = self.seq.zooms.iter().find(|z| z.loupe.is_some() && z.start_ms <= t && t < z.end_ms).cloned()?;
        let loupe = z.loupe.unwrap_or_default();
        // where it looks, as fractions of the frame
        let (fx, fy) = match z.focus {
            crate::edit::Focus::Point { x, y } => Some((x, y)),
            crate::edit::Focus::Pointer => self.loupe_pointer(t),
        }?;
        let (ow, oh) = (self.out.0 as f32, self.out.1 as f32);
        let (cx, cy) = match view.filter(|v| v.scale > 1.0001) {
            Some(v) => {
                let (rx, ry, _, _) = v.rect();
                ((fx - rx) * v.scale * ow, (fy - ry) * v.scale * oh)
            }
            None => (fx * ow, fy * oh),
        };
        let grow = crate::zoom::loupe_grow(&z, t);
        if grow <= 0.001 {
            return None;
        }
        let full = loupe.size.clamp(0.1, 0.5) * oh;
        let half_of = |h: f32| if loupe.circle { (h / 2.0, h / 2.0) } else { (h * 0.675, h / 2.0) };
        let (hw, hh) = half_of(full * grow);
        let radius = if loupe.circle { hw } else { hh * 0.45 };
        // its soft shadow: the frame darkened under a larger, feathered shape, a little below
        let spread = (oh * 0.014).max(3.0);
        let (sx, sy) = (cx, cy + oh * 0.01);
        let (shw, shh) = (hw + spread, hh + spread);
        let shadow = Pic {
            picture: Picture::Rgba(Vec::new()),
            size: self.out,
            center: (sx, sy),
            draw: (2.0 * shw, 2.0 * shh),
            rotation: 0.0,
            opacity: 0.6 * grow.min(1.0),
            premultiplied: false,
            filter: crate::sequence::Filter { brightness: -0.6, ..Default::default() },
            masks: Vec::new(),
            effects: Vec::new(),
            time: 0.0,
            uv: ((sx - shw) / ow, (sy - shh) / oh, 2.0 * shw / ow, 2.0 * shh / oh),
            turn: 0.0,
            cut: Some(crate::compose::Cut {
                centre: (sx, sy),
                half: (shw, shh),
                radius: radius + spread,
                feather: spread * 1.8,
                border: 0.0,
                border_color: [0.0; 4],
            }),
            blend: Default::default(),
            key: None,
            mask: None,
            matte: None,
            unpremultiply: Unpremultiply::Encoded,
            linear: false,
            keep: None,
            tilt: (0.0, 0.0),
            adjust: true,
            grade: None,
            curves: None,
            looks: None,
        };
        Some((
            shadow,
            Lens {
                centre: (cx, cy),
                half: (hw, hh),
                window: half_of(full),
                radius,
                m: z.scale.max(1.0),
                circle: loupe.circle,
            },
        ))
    }

    /// The loupe's lens as a picture: `frame` (what's under it drawn again through its m×
    /// camera, at the window's size: every layer from its own pixels, so text stays sharp)
    /// through glass: the picture bends in at the rim with a touch of colour fringe.
    fn lens_pic(&self, lens: &Lens, frame: &[u8], window: (u32, u32)) -> Pic {
        let (w, h) = ((lens.half.0 * 2.0).ceil().max(2.0) as u32, (lens.half.1 * 2.0).ceil().max(2.0) as u32);
        let glass = crate::loupe_glass::glass(frame, window, (w, h), lens.radius / lens.half.0.max(1.0), lens.circle);
        Pic {
            picture: Picture::Rgba(glass),
            size: (w, h),
            center: lens.centre,
            draw: (w as f32, h as f32),
            rotation: 0.0,
            opacity: 1.0,
            premultiplied: false,
            filter: Default::default(),
            masks: Vec::new(),
            effects: Vec::new(),
            time: 0.0,
            uv: (0.0, 0.0, 1.0, 1.0),
            turn: 0.0,
            cut: Some(crate::compose::Cut {
                centre: (w as f32 / 2.0, h as f32 / 2.0),
                half: (w as f32 / 2.0, h as f32 / 2.0),
                radius: if lens.circle { w as f32 / 2.0 } else { lens.radius },
                feather: 1.2,
                border: 1.5 * (self.out.1 as f32 / 1080.0).max(0.5),
                border_color: [1.0, 1.0, 1.0, 0.7],
            }),
            blend: Default::default(),
            key: None,
            mask: None,
            matte: None,
            unpremultiply: Unpremultiply::No,
            linear: false,
            keep: None,
            tilt: (0.0, 0.0),
            adjust: false,
            grade: None,
            curves: None,
            looks: None,
        }
    }

    /// Where the take under `t` has its pointer, as fractions of the frame (before the zoom
    /// camera): the pointers are made once for the clips that are there.
    fn loupe_pointer(&mut self, t: u64) -> Option<(f32, f32)> {
        self.forget_moved_pointers();
        let key: Vec<LoupeKey> = self
            .seq
            .pictured()
            .flat_map(|(_, tr)| &tr.clips)
            .filter(|c| c.content.is_none() && media_of(&self.media, c.media).is_some_and(|m| m.studio_take.is_some()))
            .map(|c| (c.media, c.start_ms, c.in_ms, c.out_ms, c.speed.to_bits()))
            .collect();
        if self.loupe_pointers.as_ref().is_none_or(|(k, _)| *k != key) {
            let made = self.take_pointers();
            self.loupe_pointers = Some((key, made));
        }
        self.loupe_pointers.as_ref()?.1.at(t)
    }

    /// The takes' screens' clips, as far as where their pointers are on the frame goes by them.
    fn screens_hash(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        for c in self.seq.tracks.iter().flat_map(|t| &t.clips) {
            if let Some(s) = media_of(&self.media, c.media).and_then(|m| m.screen.as_ref()) {
                (c.id, c.start_ms, c.in_ms, c.out_ms, c.speed.to_bits()).hash(&mut h);
                format!("{:?}{:?}{:?}{:?}{:?}", c.transform, c.keyframes, c.anim, c.zooms, s).hash(&mut h);
            }
        }
        h.finish()
    }

    /// The layouts changed since the takes' pointers were placed: placed again when next wanted
    /// (the zoom track's camera follows them, and the loupes).
    fn forget_moved_pointers(&mut self) {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        format!("{:?}", self.seq.layouts).hash(&mut h);
        let now = h.finish();
        if std::mem::replace(&mut self.pointers_for, now) != now {
            self.canvas = None;
            self.loupe_pointers = None;
        }
    }

    /// The takes on the picture tracks (the main track first), each with its pointer and where
    /// its screen is in the frame (and where the layouts move it).
    fn take_pointers(&mut self) -> Pointers {
        let screens: Vec<(Clip, Media)> = self
            .seq
            .pictured()
            .flat_map(|(_, tr)| &tr.clips)
            .filter(|c| c.content.is_none())
            .filter_map(|c| Some((c.clone(), media_of(&self.media, c.media).filter(|m| m.screen.is_some())?.clone())))
            .collect();
        let screens = screens
            .into_iter()
            .map(|(c, m)| ScreenPointer { from: c.start_ms, to: c.end_ms(), at: self.screen_pointers(&c, &m) })
            .filter(|p| !p.at.is_empty())
            .collect();
        Pointers { takes: self.old_take_pointers(), screens }
    }

    /// Those of takes drawn across the frame.
    fn old_take_pointers(&self) -> Vec<TakePointer> {
        let main = self.seq.main_track();
        let order: Vec<usize> =
            main.into_iter().chain((0..self.seq.tracks.len()).filter(|i| Some(*i) != main)).collect();
        let (fw, fh) = (self.seq.size.0 as f32, self.seq.size.1 as f32);
        let mut out = Vec::new();
        let drawn: std::collections::HashSet<usize> = self.seq.pictured().map(|(i, _)| i).collect();
        for i in order.into_iter().filter(|i| drawn.contains(i)) {
            let tr = &self.seq.tracks[i];
            for c in tr.clips.iter().filter(|c| c.content.is_none()) {
                let Some(m) = media_of(&self.media, c.media).filter(|m| m.fills_frame()) else { continue };
                let Some(folder) = &m.studio_take else { continue };
                let Ok(log) = lightair_store::input_log::Log::read(&folder.join("input.bin")) else { continue };
                let look = m.look.clone().unwrap_or_else(|| folder.join("edit.json"));
                let edit = Edit::load(&look).unwrap_or_else(|_| Edit::new(m.duration_ms.max(1)));
                let track = crate::pointer::Track::build_with(&log, m.duration_ms, &edit.pointer);
                // the screen inside the take's picture (its look's padding), then the picture's box
                let pad = (edit.look.padding + edit.look.inset) * fh;
                let aspect = m.width.max(1) as f32 / m.height.max(1) as f32;
                let sb = crate::compose::fit(aspect, pad, pad, fw - 2.0 * pad, fh - 2.0 * pad);
                // the take's picture placed by its clip (a crop cuts it, it doesn't move it), its
                // screen inside
                let screen_of = |clip: &Clip, t: u64| {
                    let (center, draw) = self.placement(clip, Some(m), None, t);
                    let (bx, by) = (center.0 - draw.0 / 2.0, center.1 - draw.1 / 2.0);
                    let (kx, ky) = (draw.0 / fw, draw.1 / fh);
                    ((bx + sb.0 * kx) / fw, (by + sb.1 * ky) / fh, sb.2 * kx / fw, sb.3 * ky / fh)
                };
                // the layouts move it: where, every two frames at 30 fps
                let mut moves = Vec::new();
                if !self.seq.layouts.is_empty() {
                    let mut t = c.start_ms;
                    while t < c.end_ms() {
                        if let Some(laid) = self.laid_out(c, t) {
                            moves.push((t, screen_of(&laid, t)));
                        } else {
                            moves.push((t, screen_of(c, t)));
                        }
                        t += 66;
                    }
                }
                out.push(TakePointer {
                    from: c.start_ms,
                    to: c.end_ms(),
                    start: c.start_ms,
                    clip: c.clone(),
                    track,
                    screen: screen_of(c, c.start_ms),
                    moves,
                });
            }
        }
        out
    }

    /// Where a clip whose frame follows its subject is drawn at `t` (`placed`: its centre and
    /// size as its transform puts them): the picture covering the frame, moved under it so the
    /// subject is in view ([`crate::reframe`]). Its transform's scale, when larger, stays. A
    /// take follows its pointer, its screen filling the frame.
    fn reframed(
        &self,
        clip: &Clip,
        media: Option<&Media>,
        placed: ((f32, f32), (f32, f32)),
        t: u64,
    ) -> ((f32, f32), (f32, f32)) {
        let (center, mut draw) = placed;
        let (Some(r), Some(m)) = (clip.reframe.as_ref(), media) else { return placed };
        let Some((at, screen)) = crate::reframe::follow_at(clip, m, clip.source_held(t)) else { return placed };
        let frame = (self.seq.size.0 as f32, self.seq.size.1 as f32);
        if m.screen.is_some() {
            return followed(frame, clip, m, placed, at, self.shown_view(clip).unwrap_or(lightair_store::views::WHOLE));
        }
        if screen && m.fills_frame() {
            // the pointer is on the take's screen: its card in the take's picture
            let ((l, top, right, bottom), _) = self.take_card(m).unwrap_or_else(|| {
                let aspect =
                    if m.width > 0 && m.height > 0 { m.width as f32 / m.height as f32 } else { frame.0 / frame.1 };
                let (x, y, bw, bh) = fit(aspect, 0.0, 0.0, frame.0, frame.1);
                ((x / frame.0, y / frame.1, (frame.0 - x - bw) / frame.0, (frame.1 - y - bh) / frame.1), 0.0)
            });
            let (cw, ch) = ((1.0 - l - right).max(0.05), (1.0 - top - bottom).max(0.05));
            let k = (1.0 / cw).max(1.0 / ch);
            draw = (frame.0 * clip.transform.scale.max(k), frame.1 * clip.transform.scale.max(k));
            // the screen's card is what must cover the frame, and the pointer's place is on it
            let card_c = (center.0 + (l - right) / 2.0 * draw.0, center.1 + (top - bottom) / 2.0 * draw.1);
            let card = (draw.0 * cw, draw.1 * ch);
            let o = crate::reframe::offset(at, card_c, card, frame, 0.5);
            return ((center.0 + o.0, center.1 + o.1), draw);
        } else if m.width > 0 && m.height > 0 {
            let aspect = m.width as f32 / m.height as f32;
            let (_, _, bw, bh) = crate::compose::fit(aspect, 0.0, 0.0, frame.0, frame.1);
            let k = clip.transform.scale.max(crate::reframe::cover(aspect, frame));
            draw = (bw * k, bh * k);
        }
        let o = crate::reframe::offset(at, center, draw, frame, r.headroom);
        ((center.0 + o.0, center.1 + o.1), draw)
    }

    /// One clip as a layer at `t`, with its animations, shifted by a transition; and shrunk with a
    /// screen's zoom, when it's a camera one names.
    fn layer_of(&mut self, clip: &Clip, t: u64, sh: &Shift, out: &mut Vec<Pic>) {
        let (from, placed) = (out.len(), self.placed.len());
        self.layer_as_placed(clip, t, sh, out);
        let Some(p) = self.placed.get(placed).copied() else { return };
        if let Some(by) = self.shrunk(clip, p.center, t) {
            screens::shrink_pics(&mut out[from..], by, self.k());
            for p in &mut self.placed[placed..] {
                p.center = by.point(p.center);
                p.size = (p.size.0 * by.by, p.size.1 * by.by);
            }
        }
    }

    /// One clip as a layer at `t`, where it's placed.
    fn layer_as_placed(&mut self, clip: &Clip, t: u64, sh: &Shift, out: &mut Vec<Pic>) {
        let track = self.seq.find(clip.id).map(|(i, _)| self.seq.tracks[i].clone());
        if clip.adjustment {
            return self.adjustment_of(clip, track.as_ref(), t, sh, out);
        }
        // a privacy cut's cover: over solid black, whatever becomes of its own picture
        if clip.cover.is_some() {
            let floor = crate::covers::floor(clip, self.seq.size);
            self.layer_of(&floor, t, sh, out);
        }
        let Some((picture, size, premultiplied)) = self.picture(clip, t) else { return };
        let media = match clip.compound.and_then(|id| self.compounds.iter().find(|c| c.id == id)) {
            Some(c) => Some(Media::sized(c.sequence.size)),
            None => media_of(&self.media, clip.media).cloned(),
        };
        let made = clip.content.as_ref().map(|_| size);
        let (center, draw) = self.placement(clip, media.as_ref(), made, t);
        let (center, draw) = self.reframed(clip, media.as_ref(), (center, draw), t);
        // its animation and the transition's move, on top of where it is
        let (fw, fh) = (self.seq.size.0 as f32, self.seq.size.1 as f32);
        let m = clip.motion_at(t);
        let center = (center.0 + (m.dx + sh.dx) * fw, center.1 + (m.dy + sh.dy) * fh);
        let grow = m.scale * sh.grow;
        // cropped: what's left stays where it was, its box smaller
        let (l, top, r, b) = clip.crop_at(t);
        let (l, top) = (l.clamp(0.0, 0.95), top.clamp(0.0, 0.95));
        let (r, b) = (r.clamp(0.0, 0.95 - l), b.clamp(0.0, 0.95 - top));
        let center = (center.0 + (l - r) / 2.0 * draw.0, center.1 + (top - b) / 2.0 * draw.1);
        let draw = (draw.0 * (1.0 - l - r) * sh.stretch.0, draw.1 * (1.0 - top - b) * sh.stretch.1);
        let mut uv = (l, top, 1.0 - l - r, 1.0 - top - b);
        // stabilised: the window into the picture moved, narrowed and turned against the shake
        let mut turn = 0.0;
        if clip.stabilise.is_some()
            && clip.angle.is_none()
            && let Some(m) = media.as_ref()
            && let Some(w) = crate::stabilise::warp_at(clip, m, clip.source_held(t), self.fps)
        {
            (uv, turn) = w.apply(uv, size);
        }
        if clip.flip_h {
            uv = (uv.0 + uv.2, uv.1, -uv.2, uv.3);
        }
        if clip.flip_v {
            uv = (uv.0, uv.1 + uv.3, uv.2, -uv.3);
        }
        // rounded corners and a ring, in the picture's own pixels (its crop window); the edge
        // soft over about one pixel on screen
        let cut = (clip.frame.is_none() && (clip.radius > 0.0 || clip.border.is_some())).then(|| {
            let (pw, ph) = (size.0 as f32, size.1 as f32);
            let (tw, th) = (uv.2.abs() * pw, uv.3.abs() * ph);
            let per_px = tw / (draw.0 * grow * self.k()).max(1.0);
            let (colour, width) = clip.border.unwrap_or((0, 0.0));
            let ch = |shift: u32| ((colour >> shift) & 255) as f32 / 255.0;
            crate::compose::Cut {
                centre: ((uv.0 + uv.2 / 2.0) * pw, (uv.1 + uv.3 / 2.0) * ph),
                half: (tw / 2.0, th / 2.0),
                radius: clip.radius.clamp(0.0, 0.5) * tw.min(th),
                feather: per_px,
                border: width.max(0.0) * tw / draw.0.max(1.0),
                border_color: [ch(16), ch(8), ch(0), if width > 0.0 { 1.0 } else { 0.0 }],
            }
        });
        // a wipe: only its left part, up to where the edge has got to
        let (center, draw) = if sh.reveal < 1.0 && clip.frame.is_none() {
            let r = sh.reveal.clamp(0.0, 1.0);
            let left = center.0 - draw.0 * grow / 2.0;
            uv = (uv.0, uv.1, uv.2 * r, uv.3);
            ((left + draw.0 * grow * r / 2.0, center.1), (draw.0 * r, draw.1))
        } else {
            (center, draw)
        };
        let tr = clip.transform_at(t);
        let rotation = tr.rotation + m.rotation + sh.spin;
        let k = self.k();
        // in a frame: the framed whole fits where the picture would be, the picture fills its
        // screen (covering it, its corners the screen's), the frame's body under it and its
        // parts over the screen above it, all turned about the same centre
        let opacity = tr.opacity * sh.opacity * m.opacity * clip.fade_at(t);
        let tilt = clip.tilt_at(t);
        let tilt = (tilt.0 + sh.tilt.0, tilt.1 + sh.tilt.1);
        let mut frame_over: Vec<Pic> = Vec::new();
        let (center_pic, draw_pic, cut, placed_size) =
            match clip.frame.as_ref().filter(|_| draw.0.abs() > 1.0 && draw.1.abs() > 1.0) {
                None => (center, (draw.0 * grow, draw.1 * grow), cut, (draw.0 * grow, draw.1 * grow)),
                Some(frame) => {
                    let aspect = (draw.0 / draw.1).abs();
                    let l = crate::frames::layout(frame, aspect);
                    let bx = ((draw.0 * grow).abs(), (draw.1 * grow).abs());
                    let u = (bx.0 / l.outer.0).min(bx.1 / l.outer.1).max(1e-3);
                    let (sx, sy, sw, sh_) = l.screen;
                    let a = rotation.to_radians();
                    let turn = |dx: f32, dy: f32| {
                        (center.0 + dx * a.cos() - dy * a.sin(), center.1 + dx * a.sin() + dy * a.cos())
                    };
                    let screen_c = turn((sx + sw / 2.0 - l.outer.0 / 2.0) * u, (sy + sh_ / 2.0 - l.outer.1 / 2.0) * u);
                    // the picture covering the screen: what's left of its crop window, centred
                    let sa = sw / sh_;
                    if aspect > sa {
                        let nw = uv.2 * sa / aspect;
                        uv.0 += (uv.2 - nw) / 2.0;
                        uv.2 = nw;
                    } else {
                        let nh = uv.3 * aspect / sa;
                        uv.1 += (uv.3 - nh) / 2.0;
                        uv.3 = nh;
                    }
                    let (pw, ph) = (size.0 as f32, size.1 as f32);
                    let (tw, th) = (uv.2.abs() * pw, uv.3.abs() * ph);
                    let screen_px = (sw * u, sh_ * u);
                    let cut = Some(crate::compose::Cut {
                        centre: ((uv.0 + uv.2 / 2.0) * pw, (uv.1 + uv.3 / 2.0) * ph),
                        half: (tw / 2.0, th / 2.0),
                        radius: l.screen_radius / sw * tw,
                        feather: tw / (screen_px.0 * k).max(1.0),
                        border: 0.0,
                        border_color: [0.0; 4],
                    });
                    if let Some(d) = self.frame_drawn(frame, aspect, u * k) {
                        let whole = ((l.outer.0 + 2.0 * l.pad) * u * k, (l.outer.1 + 2.0 * l.pad) * u * k);
                        let part = |px: Vec<u8>| Pic {
                            picture: Picture::Rgba(px),
                            size: d.size,
                            center: (center.0 * k, center.1 * k),
                            draw: whole,
                            rotation,
                            opacity,
                            premultiplied: true,
                            filter: Default::default(),
                            masks: Vec::new(),
                            effects: Vec::new(),
                            time: 0.0,
                            uv: (0.0, 0.0, 1.0, 1.0),
                            turn: 0.0,
                            cut: None,
                            blend: Default::default(),
                            key: None,
                            mask: None,
                            matte: None,
                            unpremultiply: Unpremultiply::No,
                            linear: false,
                            keep: None,
                            tilt,
                            adjust: false,
                            grade: None,
                            curves: None,
                            looks: None,
                        };
                        out.push(part(d.under.clone()));
                        if let Some(over) = &d.over {
                            frame_over.push(part(over.clone()));
                        }
                    }
                    // the browser's address, in its bar
                    if let (Some((fx, fy, fw, fh)), false) = (l.address, frame.address.trim().is_empty()) {
                        let size_px = ((fh * u * 0.5) / 2.0).round().max(4.0) * 2.0;
                        let content = crate::sequence::Content::Text(crate::sequence::TextStyle {
                            text: frame.address.trim().to_string(),
                            size: size_px,
                            color: if frame.dark { 0xC8C8CC } else { 0x55555C },
                            bold: false,
                            align: 1,
                            background: None,
                            outline: None,
                            width: (fw * u * 0.9).max(16.0),
                            font: None,
                        });
                        let r = self.made.get(&content);
                        let c = turn((fx + fw / 2.0 - l.outer.0 / 2.0) * u, (fy + fh / 2.0 - l.outer.1 / 2.0) * u);
                        let fit = ((fw * u * 0.9) / r.size.0.max(1) as f32).min(1.0);
                        frame_over.push(Pic {
                            picture: Picture::Rgba(r.rgba),
                            size: r.size,
                            center: (c.0 * k, c.1 * k),
                            draw: (r.size.0 as f32 * fit * k, r.size.1 as f32 * fit * k),
                            rotation,
                            opacity,
                            premultiplied: true,
                            filter: Default::default(),
                            masks: Vec::new(),
                            effects: Vec::new(),
                            time: 0.0,
                            uv: (0.0, 0.0, 1.0, 1.0),
                            turn: 0.0,
                            cut: None,
                            blend: Default::default(),
                            key: None,
                            mask: None,
                            matte: None,
                            unpremultiply: Unpremultiply::No,
                            linear: false,
                            keep: None,
                            tilt,
                            adjust: false,
                            grade: None,
                            curves: None,
                            looks: None,
                        });
                    }
                    (screen_c, screen_px, cut, (l.outer.0 * u, l.outer.1 * u))
                }
            };
        self.placed.push(Placed { clip: clip.id, center, size: placed_size, rotation, tilt });
        // the clip's filter and effects, then its track's
        let mut filter = clip.filter_at(t);
        let mut effects = clip.effects_at(t);
        if let Some(tr) = &track {
            filter = filter.then(&tr.filter);
            effects.extend(tr.effects.iter().cloned());
        }
        filter.blur = (filter.blur + m.blur + sh.blur).min(1.0);
        filter.brightness = (filter.brightness + sh.brightness).clamp(-1.0, 1.0);
        effects.extend(sh.effects.iter().cloned());
        let mut grade = clip.grade_at(t);
        let mut masks = clip.masks_at(t);
        // a transition's shape: only what it shows of the picture (with the clip's own masks)
        if !sh.masks.is_empty() {
            let mode =
                if masks.is_empty() { crate::sequence::MaskMode::Add } else { crate::sequence::MaskMode::Intersect };
            let mut first = true;
            for m in &sh.masks {
                masks.push(crate::sequence::Mask {
                    mode: if first { mode } else { crate::sequence::MaskMode::Add },
                    ..m.clone()
                });
                first = false;
            }
        }
        // a mask that limits the grade is its matte, not a cut in the picture
        let mut limit_mask = None;
        if let Some(crate::grade::Limit::Mask { mask: lid, invert, .. }) = grade.as_ref().map(|g| g.limit.clone())
            && let Some(i) = masks.iter().position(|m| m.id == lid)
        {
            limit_mask = Some((masks.remove(i), invert));
        }
        if !self.show_views
            && let Some(g) = grade.as_mut()
        {
            g.limit = g.limit.without_view();
        }
        // its masks, drawn once while they stay as they are (a transition's moving shape alone:
        // drawn small, as it changes every frame and has only soft edges to keep)
        let msize = if !sh.masks.is_empty() && clip.masks_at(t).is_empty() {
            ((size.0 / 6).max(1), (size.1 / 6).max(1))
        } else {
            size
        };
        let mask = (!masks.is_empty()).then(|| crate::mask::id_of(&masks, msize));
        if let Some(id) = mask
            && !self.mask_images.contains_key(&id)
            && let Some(img) = crate::mask::draw(&masks, msize)
        {
            self.mask_images.insert(id, img);
        }
        // a camera's background blurred, removed or replaced behind the person (the compositor
        // does it from the person's matte)
        let mut matte = None;
        if let Some(bg) = clip.background.as_ref().filter(|b| b.look.on())
            && !premultiplied
            && let Some(found) = self.person_matte(clip, &picture, size, t)
        {
            matte = Some((self.matte_image(found), bg.look.clone()));
        }
        // (a take's screen on a card with nothing behind it)
        let see_through = media
            .as_ref()
            .and_then(|m| m.screen.as_ref())
            .is_some_and(|s| s.framed() && s.backdrop.is_none() && clip.content.is_none());
        // its Studio looks (beauty, relight), from its camera's study
        let looks = self.looks_input(clip, &effects, t);
        let mut pic = Pic {
            picture,
            size,
            center: (center_pic.0 * k, center_pic.1 * k),
            draw: (draw_pic.0 * k, draw_pic.1 * k),
            rotation,
            // faded in and out, with its sound; its track's opacity over it
            opacity: opacity * track.as_ref().and_then(|t| t.opacity).unwrap_or(1.0).clamp(0.0, 1.0),
            premultiplied,
            filter,
            masks: self.hidden_areas(clip, t),
            effects,
            time: t.saturating_sub(clip.start_ms) as f32 / 1000.0,
            uv,
            turn,
            cut,
            blend: sh.blend.unwrap_or(if clip.blend.is_normal() {
                track.as_ref().map_or(clip.blend, |t| t.blend)
            } else {
                clip.blend
            }),
            key: self.viewed_key(clip.key_at(t)),
            mask,
            matte,
            unpremultiply: if clip.compound.is_some() || see_through {
                Unpremultiply::Encoded
            } else if media.as_ref().is_some_and(|m| m.premultiplied()) {
                Unpremultiply::Light
            } else {
                Unpremultiply::No
            },
            keep: sh.keep.map(|(x, y, d)| (x, y, d * k)),
            // (what a raw take has see-through, or half there, is laid over the rest as it was on air)
            linear: sh.linear
                || (sh.blend.is_none()
                    && clip.blend.is_normal()
                    && (media.as_ref().is_some_and(|m| m.laid_as_light()) || (clip.was.is_some() && opacity < 0.999))),
            tilt,
            adjust: false,
            curves: self.curves_of(grade.as_ref()),
            looks,
            grade,
        };
        // graded inside a mask: the picture as it was, then the graded picture over it through
        // the mask (its matte on its own while the matte is shown)
        if let Some((mut lm, invert)) = limit_mask {
            let shown = pic.grade.as_ref().is_some_and(|g| g.limit.shown());
            let mut list = if shown { Vec::new() } else { masks.clone() };
            lm.invert ^= invert;
            lm.mode =
                if list.is_empty() { crate::sequence::MaskMode::Add } else { crate::sequence::MaskMode::Intersect };
            list.push(lm);
            let id = crate::mask::id_of(&list, size);
            if !self.mask_images.contains_key(&id)
                && let Some(img) = crate::mask::draw(&list, size)
            {
                self.mask_images.insert(id, img);
            }
            if !shown {
                let mut under = pic.clone();
                under.grade = None;
                under.curves = None;
                out.push(under);
            }
            pic.mask = Some(id);
        }
        // the Editor's compare: this clip without its sharpen and denoise, on the left of a line
        // or all over (a viewing aid, drawn by the preview only)
        if self.show_views
            && let Some(cmp) = compare()
            && cmp.clip == clip.id
        {
            let plain = |p: &Pic| -> Vec<crate::sequence::ClipEffect> {
                p.effects.iter().filter(|e| !matches!(e.kind.as_str(), "fx.sharpen" | "fx.denoise")).cloned().collect()
            };
            if cmp.whole {
                pic.effects = plain(&pic);
            } else {
                let mut before = pic.clone();
                before.effects = plain(&pic);
                before.mask = Some(self.half_mask(size, cmp.split, true, before.mask));
                pic.mask = Some(self.half_mask(size, cmp.split, false, pic.mask));
                out.push(before);
            }
        }
        out.push(pic);
        out.extend(frame_over);
    }

    /// Where the person is in a camera clip's `picture` at `t`: the clip's studied matte for
    /// the frame shown (crate::matte), else one found in this picture now (kept while the frame
    /// stays as it is). Its bytes, size and id; `None` where nothing can segment.
    fn person_matte(
        &mut self,
        clip: &Clip,
        picture: &Picture,
        size: (u32, u32),
        t: u64,
    ) -> Option<crate::matte::Found> {
        use std::hash::{Hash, Hasher};
        let source = self.shown_ms(clip, t);
        if let Some(media) = media_of(&self.media, clip.media)
            && let Some(found) = crate::matte::cached(clip, media, source)
        {
            return Some(found);
        }
        // not studied yet: found in this frame (careful for an export)
        let careful = self.preview.is_none();
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (clip.media, source, size, careful, clip.background.as_ref().map(|b| (b.look.refine, b.look.quality)))
            .hash(&mut h);
        let key = h.finish();
        if let Some((k, found)) = self.mattes.get(&clip.id)
            && *k == key
        {
            return Some(found.clone());
        }
        let rgba = picture.rgba();
        let mode = clip.background.as_ref().map_or(crate::matte::Mode::Live(1), |b| crate::matte::Mode::of(&b.look));
        let (bytes, msize) = crate::matte::person(&rgba, size, careful, mode)?;
        let found = (std::sync::Arc::new(bytes), msize, key);
        self.mattes.insert(clip.id, (key, found.clone()));
        Some(found)
    }

    /// Clip `clip`'s Studio looks at `t` (among `effects`, its own and its track's), from its
    /// camera's study, kept for the compositor (in `look_inputs`): their id. None without a
    /// look on, or before its camera is studied.
    fn looks_input(&mut self, clip: &Clip, effects: &[crate::sequence::ClipEffect], t: u64) -> Option<u64> {
        let on: Vec<&crate::sequence::ClipEffect> =
            effects.iter().filter(|e| e.on && crate::looks::FACE_LOOKS.contains(&e.kind.as_str())).collect();
        if on.is_empty() {
            return None;
        }
        let media = media_of(&self.media, clip.media)?;
        let study = crate::looks::study::of(media)?;
        let i = study.index_at(self.shown_ms(clip, t) as f64)?;
        let key = {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            (clip.id, i).hash(&mut h);
            for e in &on {
                (e.kind.as_str(), serde_json::Value::Object(e.settings.clone()).to_string()).hash(&mut h);
            }
            h.finish()
        };
        if let std::collections::hash_map::Entry::Vacant(slot) = self.look_inputs.entry(key) {
            let mut source = lightair_model::Source::new("Clip", "lightair_camera", serde_json::json!({}));
            for e in &on {
                source.effects.push(lightair_model::Effect::new(
                    e.kind.as_str(),
                    e.kind.as_str(),
                    serde_json::Value::Object(e.settings.clone()),
                ));
            }
            let settings = crate::looks::render::Settings::from_source(&source)?;
            slot.insert(crate::looks::LayerLooks::from_study(&study, i, clip.id, settings));
        }
        Some(key)
    }

    /// A person's matte kept for the compositor (in `mask_images`, by its id).
    fn matte_image(&mut self, (bytes, size, id): crate::matte::Found) -> u64 {
        self.mask_images.entry(id).or_insert_with(|| crate::mask::MaskImage { alpha: bytes.to_vec(), size, id });
        id
    }

    /// `frame` drawn for a picture of `aspect` at about `px_per_unit` frame pixels a unit (in
    /// steps, kept while it's shown).
    fn frame_drawn(
        &mut self,
        frame: &crate::sequence::Frame,
        aspect: f32,
        px_per_unit: f32,
    ) -> Option<std::sync::Arc<crate::frames::Drawn>> {
        use std::hash::{Hash, Hasher};
        let k = crate::frames::step(px_per_unit);
        let mut h = std::collections::hash_map::DefaultHasher::new();
        frame.kind.hash(&mut h);
        frame.colour.hash(&mut h);
        frame.shadow.hash(&mut h);
        frame.dark.hash(&mut h);
        ((aspect * 1000.0).round() as i64).hash(&mut h);
        k.to_bits().hash(&mut h);
        let key = h.finish();
        if let Some(d) = self.frames.get(&key) {
            return Some(d.clone());
        }
        let d = std::sync::Arc::new(crate::frames::raster(frame, aspect, k)?);
        if self.frames.len() >= 12 {
            self.frames.clear();
        }
        self.frames.insert(key, d.clone());
        Some(d)
    }

    /// An adjustment layer at `t`: the whole frame drawn so far, through its filter, effects,
    /// masks, blend mode and opacity (faded in and out, and by a transition, as clips are).
    fn adjustment_of(
        &mut self,
        clip: &Clip,
        track: Option<&crate::sequence::Track>,
        t: u64,
        sh: &Shift,
        out: &mut Vec<Pic>,
    ) {
        let (ow, oh) = (self.out.0 as f32, self.out.1 as f32);
        let mut filter = clip.filter_at(t);
        let mut effects = clip.effects_at(t);
        if let Some(tr) = track {
            filter = filter.then(&tr.filter);
            effects.extend(tr.effects.iter().cloned());
        }
        let mut grade = clip.grade_at(t);
        if !self.show_views
            && let Some(g) = grade.as_mut()
        {
            g.limit = g.limit.without_view();
        }
        let masks = clip.masks_at(t);
        let mask = (!masks.is_empty()).then(|| crate::mask::id_of(&masks, self.out));
        if let Some(id) = mask
            && !self.mask_images.contains_key(&id)
            && let Some(img) = crate::mask::draw(&masks, self.out)
        {
            self.mask_images.insert(id, img);
        }
        let m = clip.motion_at(t);
        out.push(Pic {
            picture: Picture::Rgba(Vec::new()),
            size: self.out,
            center: (ow / 2.0, oh / 2.0),
            draw: (ow, oh),
            rotation: 0.0,
            opacity: clip.transform_at(t).opacity
                * sh.opacity
                * m.opacity
                * clip.fade_at(t)
                * track.and_then(|t| t.opacity).unwrap_or(1.0).clamp(0.0, 1.0),
            premultiplied: false,
            filter,
            masks: Vec::new(),
            effects,
            time: t.saturating_sub(clip.start_ms) as f32 / 1000.0,
            uv: (0.0, 0.0, 1.0, 1.0),
            turn: 0.0,
            cut: None,
            blend: sh.blend.unwrap_or(if clip.blend.is_normal() {
                track.map_or(clip.blend, |t| t.blend)
            } else {
                clip.blend
            }),
            key: None,
            mask,
            matte: None,
            // what's under it comes premultiplied
            unpremultiply: Unpremultiply::Encoded,
            linear: false,
            keep: None,
            tilt: (0.0, 0.0),
            adjust: true,
            curves: self.curves_of(grade.as_ref()),
            looks: None,
            grade,
        });
    }

    /// A compound clip's picture at `t`: its compound drawn by a renderer of its own (at the size
    /// this one's previews are scaled to), on see-through, kept on the GPU (premultiplied).
    fn compound_picture(&mut self, clip: &Clip, id: Id, t: u64) -> Option<(Picture, (u32, u32), bool)> {
        // a compound inside itself, however deep: drawn no further
        if self.depth >= 8 {
            return None;
        }
        let k = self.k();
        let (use_proxies, depth) = (self.use_proxies, self.depth);
        let comp = self.compounds.iter().find(|c| c.id == id)?;
        let preview = self.preview.map(|_| {
            let (w, h) = comp.sequence.size;
            (((w as f32 * k).ceil() as u32).max(2), ((h as f32 * k).ceil() as u32).max(2))
        });
        let seq = SeqRef {
            media: &self.media,
            seq: &comp.sequence,
            compounds: &self.compounds,
            multicams: &self.multicams,
            variables: &self.variables,
            values: &self.values,
        };
        // its compositions at the exact time too, during an export
        let exact = self.exact_s.map(|_| self.source_time_s(clip, t));
        let (source, exporting) = (self.frame_source.clone(), self.exporting);
        let child = match self.nested.entry(clip.id) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(v) => {
                let mut r = SequenceRenderer::new_with(seq, preview).ok()?;
                r.depth = depth + 1;
                r.compositor.keep_on_gpu(true);
                r.compositor.set_transparent(true);
                v.insert(r)
            }
        };
        child.frame_source = source;
        (child.exact_s, child.exporting) = (exact, exporting);
        if child.seq != comp.sequence || child.media != self.media || child.compounds != self.compounds {
            child.set(seq).ok()?;
        }
        child.set_proxies(use_proxies);
        if child.preview != preview {
            child.set_preview(preview);
            child.compositor.keep_on_gpu(true);
            child.compositor.set_transparent(true);
        }
        child.draw_frame(clip.source_held(t));
        child.exact_s = None;
        Some((Picture::Texture(child.compositor.target().clone()), child.out, false))
    }

    /// A grade's curves baked once while they stay the same; their id.
    fn curves_of(&mut self, grade: Option<&crate::grade::Grade>) -> Option<u64> {
        let table = crate::grade::table(&grade?.curves)?;
        let id = table.id;
        self.curve_tables.entry(id).or_insert(table);
        Some(id)
    }

    /// Where each clip's picture landed in the last frame.
    pub fn placed(&self) -> &[Placed] {
        &self.placed
    }

    /// The frame at timeline time `t`: RGBA at the sequence's size (nothing when presented into
    /// a layer). A presented frame the layer had no drawable for is drawn once more, so the
    /// screen doesn't keep the frame before (a clip's first effect, its passes built while the
    /// layer waited, showed only once the playhead moved).
    pub fn frame(&mut self, t: u64) -> Vec<u8> {
        let out = self.draw_frame(t);
        if self.compositor.missed() {
            return self.draw_frame(t);
        }
        out
    }

    /// Whether the last frame couldn't be presented into the layer even when drawn again (the
    /// screen shows the one before): draw it again later.
    pub fn missed(&self) -> bool {
        self.compositor.missed()
    }

    /// The shape (w/h) of the take's screen under timeline time `t`: a studio_take's picture is
    /// the whole frame (its look around it); another screen, its file's.
    fn screen_aspect_at(&self, t: u64) -> f32 {
        let frame = self.seq.size.0 as f32 / self.seq.size.1.max(1) as f32;
        let screen = self.seq.pictured_at(t).find_map(|c| {
            let m = media_of(&self.media, c.media)?;
            let screen = c.role == Some(TakeRole::Screen) || (c.role.is_none() && m.studio_take.is_some());
            screen.then_some(m)
        });
        match screen {
            Some(m) if !m.fills_frame() && m.width > 0 && m.height > 0 => m.width as f32 / m.height as f32,
            // a take: its card's shape
            Some(m) => match self.take_card(m) {
                Some(((l, t, r, b), _)) => frame * (1.0 - l - r) / (1.0 - t - b).max(1e-3),
                None => frame,
            },
            None => frame,
        }
    }

    /// A take's camera or screen as the layouts track arranges it at `t`, gliding in from the
    /// stretch before; `None`: where its clip puts it.
    fn laid_out(&self, clip: &Clip, t: u64) -> Option<Clip> {
        let layouts = &self.seq.layouts;
        if layouts.is_empty() || clip.content.is_some() {
            return None;
        }
        let media = media_of(&self.media, clip.media)?;
        let camera = clip.role == Some(TakeRole::Camera);
        let screen = clip.role == Some(TakeRole::Screen) || (clip.role.is_none() && media.studio_take.is_some());
        if !(camera || screen) {
            return None;
        }
        // the layout over `t`; between layouts the one before holds (before the first: the first),
        // so the camera always has its place from a layout
        let i = layouts
            .iter()
            .position(|l| l.start_ms <= t && t < l.end_ms)
            .or_else(|| layouts.iter().rposition(|l| l.end_ms <= t))
            .unwrap_or(0);
        let l = &layouts[i];
        let (fw, fh) = (self.seq.size.0 as f32, self.seq.size.1 as f32);
        let aspect = self.screen_aspect_at(t);
        // where the screen is as its clip puts it
        let (oc, od) = self.placement(clip, Some(media), None, t);
        let own = (oc.0 - od.0 / 2.0, oc.1 - od.1 / 2.0, od.0, od.1);
        // the bubble's corners are the camera clip's own (Compose tab; none set: a circle)
        let round = if clip.radius > 0.0 { clip.radius } else { 0.5 };
        // which camera it is (A first), of how many
        let cameras = self.seq.cameras();
        let me = cameras.iter().position(|m| *m == clip.media).unwrap_or(0);
        let n = cameras.len().max(1);
        let arrange = |l: &crate::edit::CamLayout, at: u64| {
            let custom = l.custom.and_then(|id| self.seq.custom_layout(id));
            l.arrange_at((fw, fh), aspect, round, n, at, custom)
        };
        let mut arr = arrange(l, t);
        let k = l.arrived(t);
        if k < 1.0
            && let Some(prev) = i.checked_sub(1).map(|p| &layouts[p]).filter(|p| p.end_ms == l.start_ms)
        {
            arr = crate::edit::mix_arranged(&arrange(prev, l.start_ms.saturating_sub(1)), &arr, k, own);
        }
        // following the speaker: a change of who's talking glides too
        if let Some(f) = &l.follow
            && let Some(cut) = f.cuts.iter().rev().find(|c| c.0 <= t && c.0 > l.start_ms)
        {
            let k = crate::edit::ease(((t - cut.0) as f32 / l.move_ms.max(1) as f32).clamp(0.0, 1.0), l.ease);
            if k < 1.0 {
                arr = crate::edit::mix_arranged(&arrange(l, cut.0.saturating_sub(1)), &arr, k, own);
            }
        }
        let place = arr.camera(me);
        let mut tr = clip.transform_at(t);
        // (a raw take's camera is where the show had it: its place there isn't a move from the layout's)
        if camera && clip.object.is_some() {
            tr = crate::sequence::Transform { opacity: tr.opacity, ..Default::default() };
        }
        let mut c = clip.clone();
        // its own moves and crop give way to the layout's
        c.keyframes.clear();
        for p in crate::keys::TRANSFORM.iter().copied().chain(["crop.l", "crop.t", "crop.r", "crop.b"]) {
            c.anim.remove(p);
        }
        let centre = |(x, y, w, h): crate::edit::Rect| (x + w / 2.0 - fw / 2.0, y + h / 2.0 - fh / 2.0);
        if camera {
            let (_, _, w, h) = place.rect;
            // its picture covers the box: cut to the box's shape, as large as it needs
            let a = media.width.max(1) as f32 / media.height.max(1) as f32;
            let (_, _, bw, bh) = fit(a, 0.0, 0.0, fw, fh);
            let ta = w / h.max(1e-3);
            let (crop, scale) = if a > ta {
                let f = ta / a;
                (((1.0 - f) / 2.0, 0.0, (1.0 - f) / 2.0, 0.0), w / (bw * f).max(1e-3))
            } else {
                let f = a / ta;
                ((0.0, (1.0 - f) / 2.0, 0.0, (1.0 - f) / 2.0), h / (bh * f).max(1e-3))
            };
            let (x, y) = centre(place.rect);
            c.crop = crop;
            // the layout places it; the clip's own transform (Compose tab, its keys) goes on top,
            // as a move, a scale and a turn from there
            c.transform = crate::sequence::Transform {
                x: x + tr.x,
                y: y + tr.y,
                scale: scale * tr.scale,
                rotation: tr.rotation,
                opacity: tr.opacity * place.opacity,
            };
            c.radius = place.radius;
            c.frame = None;
            if place.border.is_some() {
                c.border = place.border;
            }
        } else {
            // a layout of cameras alone: the screen stays where it is, fading out
            let Some(b) = arr.screen else {
                if arr.screen_shown >= 0.999 {
                    return None;
                }
                let mut c = clip.clone();
                c.transform.opacity *= arr.screen_shown;
                return Some(c);
            };
            // a take's screen in a box: cut to its card, its corners the card's
            let ((cl, ct, cr, cb), radius) = self.take_card(media).unwrap_or(((0.0, 0.0, 0.0, 0.0), 0.0));
            let k = arr.boxed;
            let crop = (cl * k, ct * k, cr * k, cb * k);
            let drawn = (od.0 * (1.0 - crop.0 - crop.2), od.1 * (1.0 - crop.1 - crop.3));
            // its picture fitted inside the box, keeping its shape
            let (_, _, w, _) = fit(drawn.0 / drawn.1.max(1e-3), b.0, b.1, b.2, b.3);
            let (x, y) = centre(b);
            c.transform = crate::sequence::Transform {
                x,
                y,
                scale: tr.scale * w / drawn.0.max(1e-3),
                opacity: tr.opacity * arr.screen_shown,
                ..tr
            };
            if k > 0.0 {
                c.crop = crop;
                c.radius = c.radius.max(radius * k);
            }
        }
        Some(c)
    }

    /// How large camera `media` is shown by the layouts track at `t` (its box's area; 0 unseen).
    fn camera_area(&self, media: Id, t: u64) -> Option<f32> {
        let layouts = &self.seq.layouts;
        let i = layouts
            .iter()
            .position(|l| l.start_ms <= t && t < l.end_ms)
            .or_else(|| layouts.iter().rposition(|l| l.end_ms <= t))?;
        let l = &layouts[i];
        let cameras = self.seq.cameras();
        let me = cameras.iter().position(|m| *m == media)?;
        let custom = l.custom.and_then(|id| self.seq.custom_layout(id));
        let size = (self.seq.size.0 as f32, self.seq.size.1 as f32);
        let a = l.arrange_at(size, self.screen_aspect_at(t), 0.5, cameras.len().max(1), t, custom);
        let s = a.camera(me);
        Some(if s.opacity > 0.001 { s.rect.2 * s.rect.3 } else { 0.0 })
    }

    /// Whether the take's camera gets smaller while the zoom track zooms in at `t` (the look of
    /// the studio_take under it says; without one, it does).
    fn camera_shrinks(&self, t: u64) -> bool {
        self.seq
            .pictured_at(t)
            .find_map(|c| self.takes.get(&c.media).map(|(r, _)| r.edit().zoom_feel.camera_shrink))
            .unwrap_or(true)
    }

    /// The shutter's window around `t` when the canvas has motion blur on (the look of the
    /// studio_take under it says, as for the camera; at 180° without one), `None` when off.
    fn blur_window(&self, t: u64) -> Option<(f64, f64)> {
        if self.fps <= 0.0 || self.blur_samples < 2 {
            return None;
        }
        let look = self
            .seq
            .pictured_at(t)
            .find_map(|c| self.takes.get(&c.media).map(|(r, _)| (r.edit().look, r.edit().zoom_feel.instant)));
        let (on, degrees) = self
            .canvas_blur(t)
            .or_else(|| look.map(|(l, instant)| (l.motion_blur && !instant, l.shutter)))
            .unwrap_or((true, 180.0));
        crate::motion_blur::window(crate::motion_blur::Shutter { on, degrees }, self.fps, t as f64)
    }

    /// A clip's centre, drawn size and turn at `t`, with its animations (what moves its picture).
    fn clip_geom(&self, clip: &Clip, t: u64) -> crate::compose::Place {
        let media = media_of(&self.media, clip.media);
        let (c, d) = self.placement(clip, media, None, t);
        let (fw, fh) = (self.seq.size.0 as f32, self.seq.size.1 as f32);
        let m = clip.motion_at(t);
        ((c.0 + m.dx * fw, c.1 + m.dy * fh), (d.0 * m.scale, d.1 * m.scale), clip.transform_at(t).rotation + m.rotation)
    }

    /// [`Self::clip_geom`] at a fraction of a millisecond (the samples across a shutter are less
    /// than a millisecond apart: a fast move would otherwise step, its samples bunched).
    fn clip_geom_f(&self, clip: &Clip, t: f64) -> crate::compose::Place {
        let t = t.max(0.0);
        let (lo, k) = (t.floor() as u64, (t - t.floor()) as f32);
        let a = self.clip_geom(clip, lo);
        if k <= 0.0 {
            return a;
        }
        let b = self.clip_geom(clip, lo + 1);
        let mix = |x: f32, y: f32| x + (y - x) * k;
        ((mix(a.0.0, b.0.0), mix(a.0.1, b.0.1)), (mix(a.1.0, b.1.0), mix(a.1.1, b.1.1)), mix(a.2, b.2))
    }

    /// The frame's pictures as they are at moments across the shutter, when the zoom track or a
    /// clip's keyframes move them enough to show: `before` their places at `t` without the zoom
    /// track's move. `None` while nothing moves (a frame at rest is drawn once, as ever).
    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    fn blur_samples(
        &self,
        t: u64,
        (a, b): (f64, f64),
        pics: &[Pic],
        before: &[((f32, f32), (f32, f32))],
        cameras: &[(Id, std::ops::Range<usize>)],
        filled: usize,
        animated: &[(Clip, std::ops::Range<usize>)],
    ) -> Option<Vec<Vec<crate::compose::Place>>> {
        let (ow, oh) = (self.out.0 as f32, self.out.1 as f32);
        let k = self.k();
        let shrinks = self.camera_shrinks(t);
        let rest: Vec<crate::compose::Place> = animated.iter().map(|(c, _)| self.clip_geom(c, t)).collect();
        let at = |ti: f64| -> Vec<crate::compose::Place> {
            let mut g: Vec<crate::compose::Place> =
                before.iter().zip(pics).map(|(p, q)| (p.0, p.1, q.rotation)).collect();
            for ((clip, r), z) in animated.iter().zip(&rest) {
                let n = self.clip_geom_f(clip, ti);
                for i in r.clone().map(|i| i + filled) {
                    let Some(p) = g.get_mut(i) else { continue };
                    p.0 = (p.0.0 + (n.0.0 - z.0.0) * k, p.0.1 + (n.0.1 - z.0.1) * k);
                    let ratio = (n.1.0 / z.1.0, n.1.1 / z.1.1);
                    if ratio.0.is_finite() && ratio.1.is_finite() {
                        p.1 = (p.1.0 * ratio.0, p.1.1 * ratio.1);
                    }
                    p.2 += n.2 - z.2;
                }
            }
            let camera_at = |i: usize| cameras.iter().any(|(_, r)| r.contains(&(i.wrapping_sub(filled))));
            if let Some(v) = self.canvas_at(ti).filter(|v| v.scale > 1.0001) {
                let (rx, ry, _, _) = v.rect();
                if self.zooms_move_all() {
                    self.zoom_all(&mut g, pics, v, cameras, filled, ti);
                    return g;
                }
                for (i, p) in g.iter_mut().enumerate().filter(|(i, _)| !pics[*i].adjust && !camera_at(*i)) {
                    let _ = i;
                    p.0 = ((p.0.0 - rx * ow) * v.scale, (p.0.1 - ry * oh) * v.scale);
                    p.1 = (p.1.0 * v.scale, p.1.1 * v.scale);
                }
                let shrink = if shrinks { 1.0 - 0.35 * (v.scale - 1.0).clamp(0.0, 1.0) } else { 1.0 };
                for (_, r) in cameras.iter().filter(|_| shrink < 0.999) {
                    let Some(first) = g.get(r.start + filled).copied() else { continue };
                    if first.1.0.abs() > ow * 0.8 {
                        continue;
                    }
                    let corner =
                        (if first.0.0 < ow / 2.0 { 0.0 } else { ow }, if first.0.1 < oh / 2.0 { 0.0 } else { oh });
                    for p in g.iter_mut().skip(r.start + filled).take(r.len()) {
                        p.0 = (corner.0 + (p.0.0 - corner.0) * shrink, corner.1 + (p.0.1 - corner.1) * shrink);
                        p.1 = (p.1.0 * shrink, p.1.1 * shrink);
                    }
                }
            }
            g
        };
        // how far the furthest corner of any picture goes across the shutter
        let (ga, gb) = (at(a), at(b));
        let d = ga
            .iter()
            .zip(&gb)
            .zip(pics)
            .filter(|(_, p)| !p.adjust)
            .map(|((p, q), _)| {
                [(-0.5f32, -0.5f32), (0.5, -0.5), (-0.5, 0.5), (0.5, 0.5)]
                    .into_iter()
                    .map(|(cx, cy)| {
                        let pa = (p.0.0 + cx * p.1.0, p.0.1 + cy * p.1.1);
                        let pb = (q.0.0 + cx * q.1.0, q.0.1 + cy * q.1.1);
                        ((pa.0 - pb.0).powi(2) + (pa.1 - pb.1).powi(2)).sqrt()
                    })
                    .fold(0.0f32, f32::max)
            })
            .fold(0.0f32, f32::max);
        let n = crate::motion_blur::sample_count(d, BLUR_STEP_PX, self.blur_samples)?;
        Some((0..n).map(|i| at(a + (b - a) * (i as f64 + 0.5) / n as f64)).collect())
    }

    /// The canvas's zoom `v` at `t`, on the frame's pictures (`g`, their places): everything moves,
    /// but the cameras that stay put.
    fn zoom_all(
        &self,
        g: &mut [crate::compose::Place],
        pics: &[Pic],
        v: crate::zoom::View,
        cameras: &[(Id, std::ops::Range<usize>)],
        filled: usize,
        t: f64,
    ) {
        let (rx, ry, _, _) = v.rect();
        let out = (self.out.0 as f32, self.out.1 as f32);
        let staying: Vec<_> = self
            .staying(cameras, t)
            .into_iter()
            .filter_map(|(r, w, k)| {
                Some((r.start + filled..r.end + filled, w, k, screens::nearest_corner(g.get(r.start + filled)?.0, out)))
            })
            .collect();
        for (i, p) in g.iter_mut().enumerate().filter(|(i, _)| !pics[*i].adjust) {
            let stay = staying.iter().find(|s| s.0.contains(&i)).map(|(_, w, k, corner)| (*w, *k, *corner));
            *p = screens::through(*p, (rx, ry, v.scale), out, stay);
        }
    }

    /// The canvas camera at timeline time `t` to a fraction of a millisecond, once made.
    fn canvas_at(&self, t: f64) -> Option<crate::zoom::View> {
        if self.seq.zooms.is_empty() || self.seq.zooms_hidden {
            return None;
        }
        self.canvas.as_ref().map(|(_, c)| c.at_f(t))
    }

    /// The transition `tn` from clip `a` to `b`, `k` (0..1) of the way through at `t`, onto `pics`
    /// (`live`: moving as Live's do).
    fn across(
        &mut self,
        a: &Clip,
        b: &Clip,
        (k, live): (f32, bool),
        tn: &crate::sequence::Transition,
        t: u64,
        pics: &mut Vec<Pic>,
    ) {
        let kind = tn.kind;
        let k = k.clamp(0.0, 1.0);
        // its ease (the kind's own: straight for a dissolve, smooth for a move)
        let (k, e) = match tn.ease.apply(k) {
            Some(x) => (x, x),
            None if live => (k, switches::eased(k)),
            None => (k, k * k * (3.0 - 2.0 * k)),
        };
        let (w, h) = (self.seq.size.0.max(1) as f32, self.seq.size.1.max(1) as f32);
        let mut look = crate::transitions::look(kind, k, e, w / h, tn.colour);
        let window = tn.window(b.start_ms);
        let source = tn.source.and_then(|id| media_of(&self.media, id)).cloned();
        match kind {
            // a luma matte: its own softness; with no picture picked, by the next's own
            // brightness
            TransitionKind::LumaMatte => {
                if let Some(l) = look.b.luma.as_mut() {
                    l.soft = tn.soft.unwrap_or(0.1);
                    if source.is_none() {
                        (l.of, l.bright_first) = (crate::transitions::LumaOf::Own, true);
                    }
                }
            }
            // the medium played over it hides the switch: at its cut point (else its
            // middle), the next picture taking over behind it
            TransitionKind::Stinger | TransitionKind::Scene | TransitionKind::Composition if source.is_some() => {
                let played = self.over_length(tn, source.as_ref());
                let cut = if tn.cut_ms > 0 { tn.cut_ms.min(played) } else { played / 2 };
                let at_b = t >= window.0 + cut;
                let shown = Shift::default;
                let hidden = || crate::transitions::Side { opacity: 0.0, ..Shift::default() };
                look.a = if at_b { hidden() } else { shown() };
                look.b = if at_b { shown() } else { hidden() };
            }
            // toward the pointer where it was at the cut (a take's), else the middle
            TransitionKind::SmartZoom => {
                if let Some((fx, fy)) = self
                    .pointer_in_frame(a, b.start_ms.saturating_sub(1))
                    .or_else(|| self.pointer_in_frame(b, b.start_ms))
                {
                    for side in [&mut look.a, &mut look.b] {
                        side.dx += (0.5 - fx) * (side.grow - 1.0);
                        side.dy += (0.5 - fy) * (side.grow - 1.0);
                    }
                }
            }
            _ => {}
        }
        // a morph cut: the frame before flowing into the frame after
        if kind == TransitionKind::MorphCut
            && let Some(m) = self.morph(a, b, window)
        {
            let mut drawn = Vec::new();
            self.layer_of(b, t, &Shift::default(), &mut drawn);
            if let Some(mut p) = drawn.into_iter().next() {
                p.picture = Picture::Rgba(m.frame(k));
                p.size = m.size();
                p.premultiplied = false;
                p.unpremultiply = Unpremultiply::No;
                p.uv = (0.0, 0.0, 1.0, 1.0);
                p.turn = 0.0;
                pics.push(p);
            }
        } else {
            let order = if look.a_on_top { [(&look.b, b), (&look.a, a)] } else { [(&look.a, a), (&look.b, b)] };
            for (side, clip) in order {
                if side.shown() {
                    let from = pics.len();
                    self.layer_of(clip, t, side, pics);
                    if let Some(l) = side.luma {
                        self.luma_reveal(&l, tn, source.as_ref(), window, t, &mut pics[from..]);
                    }
                }
            }
        }
        for o in &look.over {
            pics.push(self.colour_over(o));
        }
        // a medium played over it (a stinger, a composition or scene): its picture
        // over the switch, from its start, at its own pace
        if matches!(kind, TransitionKind::Stinger | TransitionKind::Scene | TransitionKind::Composition)
            && let Some(m) = &source
        {
            let mut over = Clip::new(m.id, window.0, self.over_length(tn, Some(m)).max(1));
            over.id = derived_id(b.id, 1);
            if t < over.end_ms() {
                self.layer_of(&over, t, &Shift::default(), pics);
            }
        }
    }

    fn draw_frame(&mut self, t: u64) -> Vec<u8> {
        self.placed.clear();
        // some of a raw take's privacy cut that nothing covers and the person didn't uncover:
        // black, whatever left it so ([`crate::covers`]; a compound's is its canvas's to cover)
        if self.depth == 0 {
            if self.bare.is_none() {
                self.bare = Some(crate::covers::bare(self.seq()));
            }
            if self.bare.iter().flatten().any(|(a, b)| (*a..*b).contains(&t)) {
                let mut black = self.white(1.0);
                black.picture = Picture::Rgba([0, 0, 0, 255].repeat(4));
                let layer = layer_of(&black, &self.mask_images, &self.curve_tables, &self.look_inputs);
                return self.compositor.layers_blur(&[layer], &[]);
            }
        }
        let main = self.seq.main_track();
        let tracks: Vec<(usize, Vec<Clip>)> = self
            .seq
            .pictured()
            // (a take's scenes make many tracks, few of them with something now)
            .filter(|(i, tr)| Some(*i) == main || tr.clips.iter().any(|c| c.start_ms <= t && t < c.end_ms()))
            .rev()
            .map(|(i, tr)| (i, around(&tr.clips, t)))
            .collect();
        // the layouts track: a camera shown larger is drawn first, so smaller ones sit over it
        // (a bubble over a full frame, whatever the tracks' order)
        let mut tracks = tracks;
        if !self.seq.layouts.is_empty() {
            let area = |clips: &Vec<Clip>| {
                clips
                    .iter()
                    .find(|c| c.start_ms <= t && t < c.end_ms() && c.role == Some(TakeRole::Camera))
                    .and_then(|c| self.camera_area(c.media, t))
            };
            let at: Vec<usize> = (0..tracks.len()).filter(|i| area(&tracks[*i].1).is_some()).collect();
            let mut by: Vec<(f32, (usize, Vec<Clip>))> =
                at.iter().map(|i| (area(&tracks[*i].1).unwrap_or(0.0), tracks[*i].clone())).collect();
            by.sort_by(|a, b| b.0.total_cmp(&a.0));
            for (slot, (_, e)) in at.iter().zip(by) {
                tracks[*slot] = e;
            }
        }
        let mut pics: Vec<Pic> = Vec::new();
        // the main track's first picture (what a blurred background is made of)
        let mut main_pic: Option<usize> = None;
        // the takes' cameras: their clips and pictures (they never zoom with the zoom track)
        let mut cameras: Vec<(Id, std::ops::Range<usize>)> = Vec::new();
        // clips whose keyframes move them (their pictures), for motion blur
        let mut animated: Vec<(Clip, std::ops::Range<usize>)> = Vec::new();
        // the Move transitions under way: their cut, how far through (eased) and their track
        let moving = self.moves_at(t);
        // the switch between two scenes under way
        let mut switch = self.switch_at(t);
        for (track, clips) in tracks {
            // (the scenes are the main track, whichever is on)
            let scene = self.scenes.runs.iter().position(|r| r.tracks.contains(&track));
            if (Some(track) == main || (scene.is_some() && pics.is_empty())) && main_pic.is_none() {
                main_pic = Some(pics.len());
            }
            if let Some(s) = switch.as_mut() {
                let in_it = scene.is_some_and(|r| r == s.a || r == s.b);
                if !in_it && track < s.top {
                    // over all of it, before what's over the scenes
                    self.switch_over(s, t, &mut pics);
                }
                if in_it && !s.objects {
                    // the two scenes, each as a picture
                    self.switch_over(s, t, &mut pics);
                    continue;
                }
            }
            let Some(i) = clips.iter().position(|c| c.start_ms <= t && t < c.end_ms()) else { continue };
            // the layouts track arranges a take's camera and screen
            let clips: Vec<Clip> = clips
                .iter()
                .enumerate()
                .map(|(j, c)| match j.abs_diff(i) <= 1 {
                    true => self.laid_out(c, t).unwrap_or_else(|| c.clone()),
                    false => c.clone(),
                })
                .collect();
            let c = &clips[i];
            let first = pics.len();
            // hidden by its layout: not drawn
            if c.role == Some(TakeRole::Camera)
                && !self.seq.layouts.is_empty()
                && c.transform.opacity <= 0.001
                && c.keyframes.is_empty()
            {
                continue;
            }
            // a transition across a cut, over its stretch there (centred on the cut, or ending or
            // starting at it)
            let through = |tn: &crate::sequence::Transition, cut: u64| {
                let (s, e) = tn.window(cut);
                (t >= s && t < e).then(|| (t - s) as f32 / (e - s).max(1) as f32)
            };
            let across = match (c.transition, i.checked_sub(1).map(|p| &clips[p])) {
                (Some(tn), Some(prev)) if prev.end_ms() == c.start_ms && through(&tn, c.start_ms).is_some() => {
                    through(&tn, c.start_ms).map(|k| (prev.clone(), c.clone(), k, tn))
                }
                _ => clips.get(i + 1).and_then(|n| {
                    let tn = n.transition?;
                    if n.start_ms != c.end_ms() {
                        return None;
                    }
                    through(&tn, n.start_ms).map(|k| (c.clone(), n.clone(), k, tn))
                }),
            };
            // (an object moved live jumped there: nothing glides)
            let moves = across.is_none()
                && (!c.keyframes.is_empty() && c.object.is_none() || !c.anim.is_empty())
                && c.frame.is_none()
                && c.compound.is_none()
                && c.content.is_none()
                && !c.adjustment
                && c.reframe.is_none();
            match across {
                None => {
                    // a clip carried on across a Move's cut on another track: from where it was
                    // to where it goes; an object of a scene, as the switch has it
                    let sh = match (&switch, scene) {
                        (Some(s), Some(r)) if r == s.a || r == s.b => s.side(c, r),
                        _ => self.carried(&clips, i, track, &moving, t).unwrap_or_default(),
                    };
                    if sh.shown() {
                        self.layer_of(c, t, &sh, &mut pics)
                    }
                }
                Some((a, b, k, tn)) => self.across(&a, &b, (k, false), &tn, t, &mut pics),
            }
            if c.role == Some(TakeRole::Camera) {
                // its slot's shadow under it (a layout of your own)
                if let Some(shadow) = self.camera_shadow(c, t) {
                    pics.insert(first, shadow);
                }
                cameras.push((c.id, first..pics.len()));
            }
            if moves {
                animated.push((c.clone(), first..pics.len()));
            }
        }
        if let Some(s) = switch.as_mut() {
            self.switch_over(s, t, &mut pics);
        }
        // a layout of your own's pictures, over the rest
        let slot_pics = self.slot_pictures(t);
        pics.extend(slot_pics);
        let main_pic = main_pic.filter(|i| *i < pics.len()).map(|i| &pics[i]);
        let fill = self.background(main_pic);
        let filled = fill.len();
        pics.splice(0..0, fill);
        let camera_at = |i: usize| cameras.iter().any(|(_, r)| r.contains(&(i.wrapping_sub(filled))));
        // motion blur: where every picture is before the zoom track moves it (only wanted while
        // something could move)
        let window = self.blur_window(t);
        let before: Vec<((f32, f32), (f32, f32))> =
            if window.is_some() { pics.iter().map(|p| (p.center, p.draw)).collect() } else { Vec::new() };
        // the zoom track: the whole canvas magnified around where the zoom looks
        let zoomed = self.canvas_view(t).filter(|v| v.scale > 1.0001);
        if let Some(v) = zoomed.filter(|_| self.zooms_move_all()) {
            let mut g: Vec<crate::compose::Place> = pics.iter().map(|p| (p.center, p.draw, p.rotation)).collect();
            self.zoom_all(&mut g, &pics, v, &cameras, filled, t as f64);
            for (p, g) in pics.iter_mut().zip(&g) {
                (p.center, p.draw) = (g.0, g.1);
            }
            let (rx, ry, _, _) = v.rect();
            let frame = (self.seq.size.0 as f32, self.seq.size.1 as f32);
            let staying = self.staying(&cameras, t as f64);
            let stays = |clip: Id| {
                let (_, r) = cameras.iter().find(|(id, _)| *id == clip)?;
                staying.iter().find(|s| s.0 == *r).map(|s| (s.1, s.2))
            };
            for p in &mut self.placed {
                let stay = stays(p.clip).map(|(w, k)| (w, k, screens::nearest_corner(p.center, frame)));
                let to = screens::through((p.center, p.size, p.rotation), (rx, ry, v.scale), frame, stay);
                (p.center, p.size) = (to.0, to.1);
            }
        } else if let Some(v) = zoomed {
            let (rx, ry, _, _) = v.rect();
            let (ow, oh) = (self.out.0 as f32, self.out.1 as f32);
            for (_, p) in pics.iter_mut().enumerate().filter(|(i, p)| !p.adjust && !camera_at(*i)) {
                p.center = ((p.center.0 - rx * ow) * v.scale, (p.center.1 - ry * oh) * v.scale);
                p.draw = (p.draw.0 * v.scale, p.draw.1 * v.scale);
            }
            // the cameras stay put; smaller the further in it is (to two thirds at 2×), towards
            // the corner they're nearest
            let shrink = if self.camera_shrinks(t) { 1.0 - 0.35 * (v.scale - 1.0).clamp(0.0, 1.0) } else { 1.0 };
            let mut scaled: Vec<(Id, (f32, f32), f32)> = Vec::new();
            for (id, r) in cameras.iter().filter(|_| shrink < 0.999) {
                let Some(first) = pics.get(r.start + filled) else { continue };
                // (a camera across the frame stays as it is)
                if first.draw.0.abs() > ow * 0.8 {
                    continue;
                }
                let corner = (
                    if first.center.0 < ow / 2.0 { 0.0 } else { ow },
                    if first.center.1 < oh / 2.0 { 0.0 } else { oh },
                );
                for p in &mut pics[r.start + filled..r.end + filled] {
                    p.center =
                        (corner.0 + (p.center.0 - corner.0) * shrink, corner.1 + (p.center.1 - corner.1) * shrink);
                    p.draw = (p.draw.0 * shrink, p.draw.1 * shrink);
                }
                scaled.push((*id, (corner.0 / ow, corner.1 / oh), shrink));
            }
            let (fw, fh) = (self.seq.size.0 as f32, self.seq.size.1 as f32);
            for p in &mut self.placed {
                if let Some((_, c, k)) = scaled.iter().find(|s| s.0 == p.clip) {
                    let c = (c.0 * fw, c.1 * fh);
                    p.center = (c.0 + (p.center.0 - c.0) * k, c.1 + (p.center.1 - c.1) * k);
                    p.size = (p.size.0 * k, p.size.1 * k);
                    continue;
                }
                if cameras.iter().any(|(id, _)| *id == p.clip) {
                    continue;
                }
                p.center = ((p.center.0 - rx * fw) * v.scale, (p.center.1 - ry * fh) * v.scale);
                p.size = (p.size.0 * v.scale, p.size.1 * v.scale);
            }
        }
        if let Some(v) = zoomed {
            // (a wipe's edge goes with what it's across)
            let (rx, ry, _, _) = v.rect();
            let (ow, oh) = (self.out.0 as f32, self.out.1 as f32);
            for (nx, ny, d) in pics.iter_mut().filter_map(|p| p.keep.as_mut()) {
                *d = (*d - *nx * rx * ow - *ny * ry * oh) * v.scale;
            }
        }
        // the loupe: its shadow over the frame, then its lens (the frame drawn again through its
        // camera, never through the shadow)
        let view = self.canvas_view(t);
        let loupe = self.loupe_at(t, view);
        let lens = match &loupe {
            Some((_, lens)) => {
                // the window drawn: the lens at its full size, with room for the rim's bend
                let window = ((lens.window.0 * 2.8).ceil() as u32, (lens.window.1 * 2.8).ceil() as u32);
                let mut comp = self.lens.take().filter(|(_, size)| *size == window);
                if comp.is_none() {
                    comp = Compositor::new(window, Look::default()).ok().map(|c| (c, window));
                }
                let ((cx, cy), m) = (lens.centre, lens.m);
                let (ox, oy) = (cx - window.0 as f32 / 2.0, cy - window.1 as f32 / 2.0);
                let frame = comp.as_mut().map(|(c, _)| {
                    let moved: Vec<Layer> = pics
                        .iter()
                        .map(|p| {
                            let mut l = layer_of(p, &self.mask_images, &self.curve_tables, &self.look_inputs);
                            l.center = (cx + (l.center.0 - cx) * m - ox, cy + (l.center.1 - cy) * m - oy);
                            l.draw = (l.draw.0 * m, l.draw.1 * m);
                            l
                        })
                        .collect();
                    c.layers(&moved)
                });
                self.lens = comp;
                frame.filter(|f| f.len() >= (window.0 * window.1 * 4) as usize).map(|f| self.lens_pic(lens, &f, window))
            }
            None => None,
        };
        pics.extend(loupe.map(|(shadow, _)| shadow));
        pics.extend(lens);
        let layers: Vec<Layer> =
            pics.iter().map(|p| layer_of(p, &self.mask_images, &self.curve_tables, &self.look_inputs)).collect();
        let samples = window
            .and_then(|w| self.blur_samples(t, w, &pics, &before, &cameras, filled, &animated))
            .unwrap_or_default();
        let out = self.compositor.layers_blur(&layers, &samples);
        let used: Vec<u64> =
            pics.iter().flat_map(|p| p.mask.into_iter().chain(p.matte.as_ref().map(|m| m.0))).collect();
        self.mask_images.retain(|id, _| used.contains(id));
        let looked: Vec<u64> = pics.iter().filter_map(|p| p.looks).collect();
        self.look_inputs.retain(|id, _| looked.contains(id));
        let used: Vec<u64> = pics.iter().filter_map(|p| p.curves).collect();
        self.curve_tables.retain(|id, _| used.contains(id));
        out
    }

    /// Frames from `from` to the end at the sequence's rate: `each(t, rgba)` until it says stop.
    pub fn play(&mut self, from: u64, mut each: impl FnMut(u64, Vec<u8>) -> bool) {
        let end = self.seq.duration_ms();
        // frames on the canvas's grid (exact at 29.97: crate::timecode)
        let rate = crate::timecode::Rate::of_fps(self.fps);
        let mut i = rate.frame_from(from);
        loop {
            let t = rate.start_of(i);
            if t >= end {
                break;
            }
            let f = self.frame(t);
            if !each(t, f) {
                break;
            }
            i += 1;
        }
    }
}

impl SequenceRenderer {
    /// Renders `from_ms..to_ms` of the sequence into `out` as `settings` say. `progress(fraction)`
    /// returns false to stop. Where it went (PNG frames: their folder).
    ///
    /// Lightair's own encoders make it ([`crate::export_sink`], with the `export` feature; a build
    /// without it makes none). What they can't make fails with the reason.
    pub fn export_with(
        &mut self,
        out: &Path,
        settings: &crate::exporter::ExportSettings,
        range: (u64, u64),
        progress: impl FnMut(f32) -> bool,
    ) -> Result<std::path::PathBuf, MediaError> {
        self.export_languages(out, settings, range, None, progress)
    }

    /// [`SequenceRenderer::export_with`] with a sound track for each language (MP4, MOV, MKV):
    /// `languages` names the file's own sound (name, ISO 639-2) and each further one (the
    /// language's code, as [`crate::sequence::Sequence::language`] takes it, its name, ISO 639-2).
    #[allow(clippy::type_complexity)]
    pub fn export_languages(
        &mut self,
        out: &Path,
        settings: &crate::exporter::ExportSettings,
        (from_ms, to_ms): (u64, u64),
        languages: Option<((String, String), Vec<(Option<String>, String, String)>)>,
        progress: impl FnMut(f32) -> bool,
    ) -> Result<std::path::PathBuf, MediaError> {
        let end = to_ms.min(self.seq.duration_ms());
        let start = from_ms.min(end);
        crate::sound::prepare(self.seq())?;
        // the faces to hide found first
        let mut progress = progress;
        crate::face_blur::prepare(self.seq(), || progress(0.0)).map_err(|e| match e.is_empty() {
            true => MediaError::Failed("stopped".into()),
            false => MediaError::Failed(format!("{e} Switch Face blur off on it to export its faces as they are.")),
        })?;
        let settings = &settings.migrated();
        let cues =
            if settings.subtitles.is_off() { Vec::new() } else { crate::subtitles::cues(&self.seq, (start, end)) };
        #[cfg(feature = "export")]
        let result = {
            let mut progress = progress;
            crate::export_sink::export_languages(self, out, settings, (start, end), languages, &mut progress)
                .map_err(|f| f.error)
        };
        #[cfg(not(feature = "export"))]
        let result: Result<(), MediaError> = {
            let _ = (progress, languages);
            Err(MediaError::Failed("this build makes no exports".into()))
        };
        let target = settings.target(out);
        let beside = settings.subtitles.file.filter(|_| !cues.is_empty()).map(|f| (target.with_extension(f.ext()), f));
        let written = if settings.container == crate::exporter::Container::Png {
            target.parent().map(Path::to_path_buf).unwrap_or(target)
        } else {
            target
        };
        let result = result.and_then(|()| match &beside {
            Some((path, f)) => std::fs::write(path, crate::subtitles::write(&cues, *f)).map_err(MediaError::from),
            None => Ok(()),
        });
        match result {
            Ok(()) => Ok(written),
            Err(e) => {
                if let Some((path, _)) = &beside {
                    let _ = std::fs::remove_file(path);
                }
                // nothing half made stays
                if written.is_dir() {
                    let _ = std::fs::remove_dir_all(&written);
                } else {
                    let _ = std::fs::remove_file(&written);
                }
                Err(e)
            }
        }
    }

    /// An export starts: frames drawn at the sequence's size into a 16-bit float texture kept
    /// on the GPU (see-through where nothing covers them when `transparent`), at `fps`. The
    /// frame rate it had, for [`SequenceRenderer::export_end`].
    pub fn export_begin(&mut self, fps: f64, transparent: bool) -> Result<f64, MediaError> {
        self.zero_copy = false;
        self.exporting = true;
        self.set_preview(None);
        let mut c = Compositor::new_float(self.out, Look::default()).map_err(MediaError::Failed)?;
        c.set_transparent(transparent);
        self.compositor = c;
        Ok(std::mem::replace(&mut self.fps, fps.max(1.0)))
    }

    /// The frame at `t` drawn for the export (after [`SequenceRenderer::export_begin`]): the
    /// texture it's in, premultiplied R'G'B'A, until the next frame is drawn.
    pub fn export_frame(&mut self, t: u64) -> wgpu::Texture {
        self.draw_frame(t);
        self.compositor.target().clone()
    }

    /// The export's frame `i` from `start_ms` at `fps` (numerator, denominator), as
    /// [`SequenceRenderer::export_frame`] draws it: on the frame grid of that rate
    /// ([`crate::timecode`]), frame `i` after `start_ms`'s (a start off the grid: `i` frames'
    /// length after it); web compositions at its exact time (`frame * den / num` seconds,
    /// worked out in f64 from the integers, never rounded to milliseconds), other clips at its
    /// first millisecond.
    pub fn export_frame_index(&mut self, start_ms: u64, i: u64, fps: (u32, u32)) -> wgpu::Texture {
        let rate = crate::timecode::Rate::new(fps.0, fps.1);
        let first = rate.frame_from(start_ms);
        let per = rate.den as f64 / rate.num as f64;
        let (t, exact) = if rate.start_of(first) == start_ms {
            (rate.start_of(first + i), (first + i) as f64 * per)
        } else {
            // a start off the grid (marks from before frame time): the frames from it, as the
            // sound is
            (start_ms + rate.start_of(i), start_ms as f64 / 1000.0 + i as f64 * per)
        };
        self.exact_s = Some(exact);
        self.draw_frame(t);
        self.exact_s = None;
        self.compositor.target().clone()
    }

    /// The export is over: frames are read back again, at `fps`.
    pub fn export_end(&mut self, fps: f64) {
        self.exporting = false;
        self.fps = fps;
        if let Ok(c) = Compositor::new_with(self.out, Look::default(), self.preview.is_some()) {
            self.compositor = c;
            self.attach();
        }
    }
}

pub use crate::sound::sound_to;

/// The clip of `clips` showing at `t` with the ones beside it, which is all a frame draws of a track
/// (empty: none shows). Copied for each frame: never the whole track's.
fn around(clips: &[Clip], t: u64) -> Vec<Clip> {
    match clips.iter().position(|c| c.start_ms <= t && t < c.end_ms()) {
        Some(i) => clips[i.saturating_sub(1)..(i + 2).min(clips.len())].to_vec(),
        None => Vec::new(),
    }
}

/// A picture as the compositor draws it (its mask and curves from the renderer's tables).
/// An id made from another (the picture a transition plays over its cut, kept apart from the
/// clip's own decoding).
fn derived_id(of: Id, n: u128) -> Id {
    Id(uuid::Uuid::from_u128(of.0.as_u128() ^ (0x7a3c_91e5_0000_0000_0000_0000_0000_0000 + n)))
}

/// A number for a transition's matte read (its kind, length and medium).
fn uuid_of(tn: &crate::sequence::Transition, m: Id) -> uuid::Uuid {
    uuid::Uuid::from_u128(m.0.as_u128() ^ ((tn.duration_ms as u128) << 64))
}

/// RGBA resized (nearest) from `from` to `to`.
fn resized(px: &[u8], from: (u32, u32), to: (u32, u32)) -> Vec<u8> {
    let (fw, fh, tw, th) = (from.0.max(1) as usize, from.1.max(1) as usize, to.0 as usize, to.1 as usize);
    let mut out = vec![0u8; tw * th * 4];
    for y in 0..th {
        for x in 0..tw {
            let i = ((y * fh / th.max(1)) * fw + x * fw / tw.max(1)) * 4;
            let o = (y * tw + x) * 4;
            if i + 4 <= px.len() {
                out[o..o + 4].copy_from_slice(&px[i..i + 4]);
            }
        }
    }
    out
}

fn layer_of<'a>(
    p: &'a Pic,
    masks: &'a HashMap<u64, crate::mask::MaskImage>,
    curves: &'a HashMap<u64, crate::grade::CurveTable>,
    looks: &'a HashMap<u64, crate::looks::LayerLooks>,
) -> Layer<'a> {
    Layer {
        pixels: match &p.picture {
            _ if p.adjust => Pixels::Backdrop,
            Picture::Rgba(b) => Pixels::Rgba(b),
            #[cfg(any(target_os = "macos", target_os = "ios"))]
            Picture::Buffer(b) => Pixels::Buffer(b),
            Picture::Texture(t) => Pixels::Texture(t),
        },
        size: p.size,
        center: p.center,
        draw: p.draw,
        rotation: p.rotation,
        opacity: p.opacity,
        premultiplied: p.premultiplied,
        filter: p.filter,
        masks: &p.masks,
        effects: &p.effects,
        time: p.time,
        uv: p.uv,
        uv_turn: p.turn,
        cut: p.cut,
        tilt: p.tilt,
        keep: p.keep,
        bounds: None,
        blend: p.blend,
        key: p.key,
        mask: p.mask.and_then(|id| masks.get(&id)),
        cam_bg: p.matte.as_ref().and_then(|(id, look)| masks.get(id).map(|m| (m, look))),
        unpremultiply: p.unpremultiply,
        linear: p.linear,
        grade: p.grade.as_ref(),
        curves: p.curves.and_then(|id| curves.get(&id)),
        looks: p.looks.and_then(|id| looks.get(&id)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[allow(unused_imports)]
    use crate::sequence::Project;
    use crate::sequence::{Content, ShapeKind, ShapeStyle};

    /// Made content (no media) comes back drawn: what runs on any GPU, a phone's
    /// OpenGL ES or Vulkan too.
    #[test]
    fn made_content_is_drawn() {
        let mut seq_project = Project::new("", (320, 180), 30);
        let mut seq = seq_project.first_mut();
        let main = seq.main_track();
        seq.place_content_on(
            Content::Shape(ShapeStyle {
                shape: ShapeKind::Rectangle,
                width: 160.0,
                height: 90.0,
                fill: Some((0x0E7C86, 1.0)),
                stroke: None,
                radius: 0.0,
            }),
            0,
            1_000,
            main,
        );
        let mut r = match SequenceRenderer::new(seq.view()) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("no GPU here ({e}); skipping");
                return;
            }
        };
        let f = r.frame(500);
        assert_eq!(f.len(), 320 * 180 * 4);
        let px = |x: usize, y: usize| &f[(y * 320 + x) * 4..(y * 320 + x) * 4 + 4];
        assert_eq!(px(160, 90), &[0x0E, 0x7C, 0x86, 255], "the rectangle");
        assert_eq!(px(5, 5), &[0, 0, 0, 255], "black around it");

        // a preview's frames (BGRA, as a window or a phone's player takes them)
        let mut r = SequenceRenderer::new_with(seq.view(), Some((320, 320))).unwrap();
        let f = r.frame(500);
        let px = |x: usize, y: usize| &f[(y * 320 + x) * 4..(y * 320 + x) * 4 + 4];
        assert_eq!(px(160, 90), &[0x86, 0x7C, 0x0E, 255], "the rectangle, BGRA");
    }
}
