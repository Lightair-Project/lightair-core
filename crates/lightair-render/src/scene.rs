//! A whole `lightair-model` scene drawn per frame: Lightair Live's Studio and the desktop's
//! compositor draw their scenes with it. The objects as the desktop draws them (lightair-live's
//! docs/03 §1):
//!
//! - the hierarchy flattened ([`Scene::flatten`]): each picture at its world layout, a parent's
//!   visibility and opacity passed down;
//! - the box, fitted (fit, fill, stretch, original), cropped, turned, flipped, tilted in 3D with
//!   perspective, and cut out (rounded box, circle, pill, soft edge, border);
//! - the source's effects: the catalog's shader effects (`fx.*`), and the colour filter
//!   (`color_filter_v2`: brightness, contrast, saturation, opacity). The others (keys, LUTs,
//!   sharpening, the Studio effects that need a model) aren't drawn: [`unsupported`] lists them
//!   so an app can mark those objects;
//! - transitions between two scenes: cut, fade, move (matching objects glide), slide, wipe, dip
//!   through black, and a stinger (its video from the caller).
//!
//! The pictures come from the caller ([`Pictures`]): a phone's cameras and media, a test's
//! images. A source it gives none for isn't drawn.

use lightair_model::{
    Direction, Fit, Id, Layout, Object, ShapeKind, Source, TransitionKind, TransitionSettings, Workspace,
};
use serde_json::{Map, Value};

use crate::compose::{Compositor, Cut, Layer, Pixels, Unpremultiply};
use crate::media::Picture;
use crate::sequence::{ClipEffect, Filter};
use crate::shrink::Shrunk;

/// A source's picture now.
#[derive(Clone)]
pub struct Shot {
    pub picture: Picture,
    /// Its size in pixels.
    pub size: (u32, u32),
    /// Its colours already multiplied by its alpha (made pictures: text, shapes).
    pub premultiplied: bool,
}

impl Shot {
    pub fn rgba(rgba: Vec<u8>, size: (u32, u32)) -> Shot {
        Shot { picture: Picture::Rgba(rgba), size, premultiplied: false }
    }
}

/// Where the pictures come from.
pub trait Pictures {
    /// `source`'s picture now; `None`: it isn't drawn (nothing yet, or a kind this app can't
    /// show).
    fn picture(&mut self, source: &Source) -> Option<Shot>;

    /// `object`'s own picture of `source`, where an app draws one source differently in each
    /// object (a screen zoomed in one scene, not in the next).
    fn object_picture(&mut self, object: &Object, source: &Source) -> Option<Shot> {
        let _ = object;
        self.picture(source)
    }

    /// How `object` is drawn smaller than it's placed now, if it is (a camera while the screen
    /// beside it is zoomed in).
    fn shrunk(&mut self, object: &Object) -> Option<Shrunk> {
        let _ = object;
        None
    }

    /// The workspace's stinger (`path`) at `at_ms` into it, for a stinger transition; `None`:
    /// the switch is a cut at its cut point.
    fn stinger(&mut self, path: &str, at_ms: u32) -> Option<Shot> {
        let _ = (path, at_ms);
        None
    }
}

/// Something in a scene the renderer doesn't draw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unsupported {
    pub object: Id,
    pub source: Id,
    /// The effect's kind (`chroma_key_filter_v2`, `studio.bg_remove`, …).
    pub effect: String,
}

/// The effects of the objects in `scene` that [`SceneRenderer`] leaves out (audio effects aren't
/// counted: they aren't pictures).
pub fn unsupported(workspace: &Workspace, scene: Id) -> Vec<Unsupported> {
    let Some(scene) = workspace.scene(scene) else { return vec![] };
    let mut out = vec![];
    for o in &scene.objects {
        let Some(source) = o.source.and_then(|s| workspace.sources.get(&s)) else { continue };
        for e in source.effects.iter().filter(|e| e.enabled) {
            if !drawn(e) && !e.kind.starts_with("audio.") {
                out.push(Unsupported { object: o.id, source: source.id, effect: e.kind.clone() });
            }
        }
    }
    out
}

/// Whether the renderer draws an effect: the shader effects, the colour filter, a LUT from a
/// `.cube` file (`clut_filter`, OBS's LUT filter id; its `.png` strips aren't read), and a custom
/// shader from a `.wgsl` file.
fn drawn(e: &lightair_model::Effect) -> bool {
    e.kind.starts_with("fx.")
        || e.kind == "color_filter_v2"
        || e.kind == "sharpness_filter_v2"
        || cube_of(e).is_some()
        || wgsl_of(e).is_some()
}

/// A custom shader's `.wgsl` file (`.shader` and `.effect` files, in OBS's shader format, aren't
/// drawn here).
pub fn wgsl_of(e: &lightair_model::Effect) -> Option<&str> {
    let path = e.settings.get("path")?.as_str()?;
    (e.kind == lightair_model::catalog::SHADER_KIND && path.to_ascii_lowercase().ends_with(".wgsl")).then_some(path)
}

/// A `clut_filter`'s `.cube` file.
fn cube_of(e: &lightair_model::Effect) -> Option<&str> {
    let path = e.settings.get("image_path")?.as_str()?;
    (e.kind == "clut_filter" && path.to_ascii_lowercase().ends_with(".cube")).then_some(path)
}

/// One picture to draw, owned (the pictures live until the frame is drawn).
struct Draw {
    shot: Shot,
    center: (f32, f32),
    draw: (f32, f32),
    rotation: f32,
    opacity: f32,
    uv: (f32, f32, f32, f32),
    filter: Filter,
    effects: Vec<ClipEffect>,
    cut: Option<Cut>,
    tilt: (f32, f32),
    keep: Option<(f32, f32, f32)>,
    /// Half the box a covering picture is cut to (output pixels).
    bounds: Option<(f32, f32)>,
    /// What a Move transition matches it by.
    object: Object,
    layout: Layout,
    /// How much smaller than its layout it's drawn (1: not).
    shrunk: f32,
}

pub struct SceneRenderer {
    compositor: Compositor,
    size: (u32, u32),
    /// Where relative file paths in effects are (the workspace's folder).
    folder: Option<std::path::PathBuf>,
}

impl SceneRenderer {
    /// Frames `size` pixels (a canvas's size, or smaller for a preview: the canvas is scaled to
    /// the width).
    pub fn new(size: (u32, u32)) -> Result<SceneRenderer, String> {
        Ok(SceneRenderer { compositor: Compositor::new_linear(size, false)?, size, folder: None })
    }

    /// A renderer for an HDR canvas: frames in linear light in 16-bit float, 1.0 being SDR
    /// white, kept on the GPU ([`Compositor::new_hdr`]).
    pub fn new_hdr(size: (u32, u32)) -> Result<SceneRenderer, String> {
        Ok(SceneRenderer { compositor: Compositor::new_hdr(size)?, size, folder: None })
    }

    /// The workspace's folder: where relative file paths in effects (a LUT's) are found, as a
    /// portable copy (`project.export`) names its `assets/…`.
    pub fn set_folder(&mut self, folder: Option<std::path::PathBuf>) {
        self.folder = folder;
    }

    /// The compositor, to present into a layer or a surface instead of reading frames back.
    pub fn compositor(&mut self) -> &mut Compositor {
        &mut self.compositor
    }

    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    /// Frames stay on the GPU ([`SceneRenderer::target`]); [`SceneRenderer::frame`] and
    /// [`SceneRenderer::transition`] then return nothing (see [`Compositor::keep_on_gpu`]).
    pub fn keep_on_gpu(&mut self, keep: bool) {
        self.compositor.keep_on_gpu(keep);
    }

    /// The texture the frames are drawn into ([`Compositor::target`]).
    pub fn target(&self) -> &wgpu::Texture {
        self.compositor.target()
    }

    /// `scene` in `canvas`, now (`time_s`: the clock moving effects run on). RGBA, top row
    /// first; nothing when presented into a layer.
    pub fn frame(
        &mut self,
        workspace: &Workspace,
        scene: Id,
        canvas: Id,
        pictures: &mut dyn Pictures,
        time_s: f32,
    ) -> Vec<u8> {
        let draws = self.draws(workspace, scene, canvas, pictures);
        self.draw(&draws, time_s)
    }

    /// The switch from `from` to `to` in `canvas`, `progress` (0..1) through `transition`.
    #[allow(clippy::too_many_arguments)]
    pub fn transition(
        &mut self,
        workspace: &Workspace,
        from: Id,
        to: Id,
        canvas: Id,
        transition: &TransitionSettings,
        progress: f32,
        pictures: &mut dyn Pictures,
        time_s: f32,
    ) -> Vec<u8> {
        let p = progress.clamp(0.0, 1.0);
        let (w, h) = (self.size.0 as f32, self.size.1 as f32);
        let mut a = self.draws(workspace, from, canvas, pictures);
        let mut b = self.draws(workspace, to, canvas, pictures);
        let draws = match transition.kind {
            TransitionKind::Cut => b,
            // the ones the Editor has too: drawn by the shared library (crate::transitions)
            TransitionKind::Fade | TransitionKind::Dip | TransitionKind::Slide => {
                use crate::sequence::TransitionKind as K;
                let kind = match (transition.kind, transition.direction) {
                    (TransitionKind::Fade, _) => K::Crossfade,
                    (TransitionKind::Dip, _) => K::DipToBlack,
                    (_, Direction::Left) => K::Slide,
                    (_, Direction::Right) => K::SlideRight,
                    (_, Direction::Up) => K::SlideUp,
                    (_, Direction::Down) => K::SlideDown,
                };
                let look = crate::transitions::look(kind, p, ease_in_out(p), w / h.max(1.0), None);
                let side = |draws: &mut Vec<Draw>, s: &crate::transitions::Side| {
                    draws.retain(|_| s.shown());
                    for d in draws.iter_mut() {
                        d.opacity *= s.opacity;
                        d.center = (d.center.0 + s.dx * w, d.center.1 + s.dy * h);
                    }
                };
                side(&mut a, &look.a);
                side(&mut b, &look.b);
                let mut out = if look.a_on_top {
                    b.extend(a);
                    b
                } else {
                    a.extend(b);
                    a
                };
                for o in &look.over {
                    out.push(self.colour(o.colour, o.opacity));
                }
                out
            }
            TransitionKind::Wipe => {
                // the new scene across the old one, coming in from the side `direction` points
                // away from (Left: from the right, its edge moving left)
                let keep = match transition.direction {
                    Direction::Left => (1.0, 0.0, w * (1.0 - p)),
                    Direction::Right => (-1.0, 0.0, -w * p),
                    Direction::Up => (0.0, 1.0, h * (1.0 - p)),
                    Direction::Down => (0.0, -1.0, -h * p),
                };
                for d in &mut b {
                    d.keep = Some(keep);
                }
                a.extend(b);
                a
            }
            TransitionKind::Move => moved(a, b, ease_in_out(p)),
            TransitionKind::Stinger => {
                let Some(stinger) = workspace.stinger.clone() else {
                    return self.draw(&if p < 0.5 { a } else { b }, time_s);
                };
                let at = (p * transition.duration_ms as f32) as u32;
                let mut out = if at < stinger.cut_ms { a } else { b };
                if let Some(shot) = pictures.stinger(&stinger.path, at) {
                    out.push(self.cover(shot));
                }
                out
            }
            // one of the shared catalogue's: both scenes drawn, then put together as it says
            TransitionKind::Look(kind) => {
                let look = crate::transitions::look(kind, p, ease_in_out(p), w / h.max(1.0), None);
                // (a reveal by brightness reads the two frames; the rest only draw them)
                let read = look.a.luma.is_some() || look.b.luma.is_some();
                let mut frame = |draws: &[Draw]| {
                    let bytes = self.draw(draws, time_s);
                    match self.compositor.kept() {
                        Some(t) => {
                            let bytes = if read {
                                self.compositor.keep_on_gpu(false);
                                let bytes = self.draw(draws, time_s);
                                self.compositor.keep_on_gpu(true);
                                bytes
                            } else {
                                Vec::new()
                            };
                            Whole { bytes, texture: Some(t) }
                        }
                        None => Whole { bytes, texture: None },
                    }
                };
                let (fa, fb) = (frame(&a), frame(&b));
                return self.look_of(&fa, &fb, &look, time_s);
            }
            TransitionKind::Scene => {
                // the transition scene over the switch, the scenes swapping halfway
                let over = workspace.scene(to).and_then(|s| s.transition_scene).or(workspace.show.transition_scene);
                let mut out = if p < 0.5 { a } else { b };
                if let Some(over) = over.filter(|o| *o != from && *o != to) {
                    out.extend(self.draws(workspace, over, canvas, pictures));
                }
                out
            }
        };
        self.draw(&draws, time_s)
    }

    /// Two frames (the scene before, `fa`, and after, `fb`) put together as a transition's
    /// `look` has them: each faded, moved, grown, turned, tilted, blurred, brightened, run
    /// through effects, cut to its shape or revealed by its brightness, mixed its way; then its
    /// colours over both.
    fn look_of(&mut self, fa: &Whole, fb: &Whole, look: &crate::transitions::Look, time_s: f32) -> Vec<u8> {
        use crate::mask::MaskImage;
        use crate::transitions::Side;
        let (w, h) = (self.size.0 as f32, self.size.1 as f32);
        let small = ((self.size.0 / 6).max(1), (self.size.1 / 6).max(1));
        // a side's shape and brightness reveal, drawn small (their edges are soft)
        let mask_of = |side: &Side, frame: &[u8]| -> Option<MaskImage> {
            let all: Vec<crate::sequence::Mask> = side
                .masks
                .iter()
                .map(|m| crate::sequence::Mask { mode: crate::sequence::MaskMode::Add, ..m.clone() })
                .collect();
            let shape = (!all.is_empty()).then(|| crate::mask::draw(&all, small)).flatten();
            let luma = side.luma.and_then(|l| l.mask(frame, self.size, small.0, false));
            match (shape, luma) {
                (None, None) => None,
                (Some(m), None) => Some(m),
                (None, Some((alpha, size))) => Some(MaskImage { alpha, size, id: 1 }),
                (Some(mut m), Some((alpha, size))) => {
                    let (lw, lh, mw, mh) = (size.0 as usize, size.1 as usize, m.size.0 as usize, m.size.1 as usize);
                    for y in 0..mh {
                        for x in 0..mw {
                            let l = alpha[(y * lh / mh.max(1)) * lw + x * lw / mw.max(1)] as u32;
                            m.alpha[y * mw + x] = (m.alpha[y * mw + x] as u32 * l / 255) as u8;
                        }
                    }
                    Some(m)
                }
            }
        };
        let (ma, mb) = (mask_of(&look.a, &fa.bytes), mask_of(&look.b, &fb.bytes));
        let overs: Vec<([u8; 16], Option<MaskImage>)> = look
            .over
            .iter()
            .map(|o| {
                let px = [(o.colour >> 16) as u8, (o.colour >> 8) as u8, o.colour as u8, 255];
                let size = (64, ((64.0 * h / w.max(1.0)).round() as u32).max(1));
                let mask = o.mask.as_ref().and_then(|m| crate::mask::draw(std::slice::from_ref(m), size));
                ([px, px, px, px].concat().try_into().unwrap_or([255; 16]), mask)
            })
            .collect();
        let a = side_layer(fa, self.size, &look.a, ma.as_ref(), time_s);
        let b = side_layer(fb, self.size, &look.b, mb.as_ref(), time_s);
        let mut layers: Vec<Layer> =
            if look.a_on_top { [b, a].into_iter().flatten().collect() } else { [a, b].into_iter().flatten().collect() };
        for ((px, mask), o) in overs.iter().zip(&look.over) {
            layers.push(Layer {
                pixels: Pixels::Rgba(px),
                size: (2, 2),
                center: (w / 2.0, h / 2.0),
                draw: (w, h),
                rotation: 0.0,
                opacity: o.opacity.clamp(0.0, 1.0),
                premultiplied: false,
                unpremultiply: Default::default(),
                linear: false,
                filter: Filter::default(),
                masks: &[],
                effects: &[],
                time: time_s,
                uv: (0.0, 0.0, 1.0, 1.0),
                uv_turn: 0.0,
                cut: None,
                tilt: (0.0, 0.0),
                keep: None,
                bounds: None,
                blend: o.blend,
                key: None,
                mask: mask.as_ref(),
                cam_bg: None,
                grade: None,
                curves: None,
                looks: None,
            });
        }
        self.compositor.layers(&layers)
    }

    fn draws(&self, workspace: &Workspace, scene: Id, canvas: Id, pictures: &mut dyn Pictures) -> Vec<Draw> {
        let Some(scene) = workspace.scene(scene) else { return vec![] };
        let Some(c) = workspace.canvases.iter().find(|c| c.id == canvas) else { return vec![] };
        let k = self.size.0 as f32 / c.width.max(1) as f32;
        scene
            .flatten()
            .objects
            .into_iter()
            .filter_map(|o| {
                let layout = *o.layouts.get(&canvas)?;
                if !layout.visible || layout.opacity <= 0.0 {
                    return None;
                }
                let source = workspace.sources.get(&o.source?)?;
                let shot = pictures.object_picture(&o, source)?;
                let shrunk = pictures.shrunk(&o);
                let draw = placed(o, layout, source, shot, k, self.folder.as_deref());
                Some(match shrunk {
                    Some(s) => draw.shrunk(s, k),
                    None => draw,
                })
            })
            .collect()
    }

    /// A colour over the whole frame.
    fn colour(&self, rgb: u32, opacity: f32) -> Draw {
        let px = [(rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8, 255];
        self.cover(Shot::rgba(px.repeat(4), (2, 2))).with_opacity(opacity)
    }

    /// `shot` stretched over the whole frame.
    fn cover(&self, shot: Shot) -> Draw {
        let (w, h) = (self.size.0 as f32, self.size.1 as f32);
        Draw {
            shot,
            center: (w / 2.0, h / 2.0),
            draw: (w, h),
            rotation: 0.0,
            opacity: 1.0,
            uv: (0.0, 0.0, 1.0, 1.0),
            filter: Filter::default(),
            effects: vec![],
            cut: None,
            tilt: (0.0, 0.0),
            keep: None,
            bounds: None,
            object: Object::new("", Id::new(), []),
            layout: Layout::boxed(0.0, 0.0, w, h),
            shrunk: 1.0,
        }
    }

    fn draw(&mut self, draws: &[Draw], time_s: f32) -> Vec<u8> {
        let layers: Vec<Layer> = draws
            .iter()
            .map(|d| Layer {
                pixels: match &d.shot.picture {
                    Picture::Rgba(b) => Pixels::Rgba(b),
                    #[cfg(any(target_os = "macos", target_os = "ios"))]
                    Picture::Buffer(b) => Pixels::Buffer(b),
                    Picture::Texture(t) => Pixels::Texture(t),
                },
                size: d.shot.size,
                center: d.center,
                draw: d.draw,
                rotation: d.rotation,
                opacity: d.opacity,
                // a premultiplied picture (a capture's, a provider's, text) made straight as it's
                // drawn, so it goes through what every picture layer gets: its shape, filter, the
                // box a covering picture is cut to, a tilt's edges and a wipe
                premultiplied: false,
                unpremultiply: if d.shot.premultiplied { Unpremultiply::Encoded } else { Unpremultiply::No },
                linear: false,
                filter: d.filter,
                masks: &[],
                effects: &d.effects,
                time: time_s,
                uv: d.uv,
                uv_turn: 0.0,
                cut: d.cut,
                tilt: d.tilt,
                keep: d.keep,
                bounds: d.bounds,
                blend: Default::default(),
                key: None,
                mask: None,
                cam_bg: None,
                grade: None,
                curves: None,
                looks: None,
            })
            .collect();
        self.compositor.layers(&layers)
    }
}

impl Draw {
    fn with_opacity(mut self, opacity: f32) -> Draw {
        self.opacity = opacity;
        self
    }

    /// Drawn smaller, `k` output pixels per canvas pixel; its shape and border with it (they're
    /// the picture's).
    fn shrunk(mut self, s: Shrunk, k: f32) -> Draw {
        let at = s.point((self.center.0 / k, self.center.1 / k));
        self.center = (at.0 * k, at.1 * k);
        self.draw = (self.draw.0 * s.by, self.draw.1 * s.by);
        self.bounds = self.bounds.map(|b| (b.0 * s.by, b.1 * s.by));
        self.shrunk = s.by;
        self
    }
}

/// One object's picture where its layout puts it, `k` output pixels per canvas pixel.
fn placed(object: Object, l: Layout, source: &Source, shot: Shot, k: f32, folder: Option<&std::path::Path>) -> Draw {
    let (w, h) = (shot.size.0.max(1) as f32, shot.size.1.max(1) as f32);
    let c = l.crop;
    let (cl, ct) = ((c.left as f32).min(w - 1.0), (c.top as f32).min(h - 1.0));
    let vw = (w - c.left as f32 - c.right as f32).max(1.0);
    let vh = (h - c.top as f32 - c.bottom as f32).max(1.0);
    // the crop window (fractions)
    let mut uv = (cl / w, ct / h, vw / w, vh / h);
    let (bw, bh) = (l.width.abs(), l.height.abs());
    let draw = match l.fit {
        Fit::Fit => {
            let s = (bw / vw).min(bh / vh);
            (vw * s, vh * s)
        }
        Fit::Fill => {
            // covers the box, the overflow cut off (after a tilt too: cropped to the bounds)
            let s = (bw / vw).max(bh / vh);
            (vw * s, vh * s)
        }
        Fit::Stretch => (bw, bh),
        Fit::Original => (vw, vh),
    };
    if l.flip_h {
        uv = (uv.0 + uv.2, uv.1, -uv.2, uv.3);
    }
    if l.flip_v {
        uv = (uv.0, uv.1 + uv.3, uv.2, -uv.3);
    }
    // the part of the crop window the box shows (a covering picture's overflow is cut off), in
    // the picture's pixels: what the shape is cut from
    let (sw, sh) = match l.fit {
        Fit::Fill => {
            let s = (draw.0 / vw).max(f32::MIN_POSITIVE);
            ((bw / s).min(vw), (bh / s).min(vh))
        }
        _ => (vw, vh),
    };
    let cut = l.shape.map(|s| {
        let short = sw.min(sh) / 2.0;
        let (half, radius) = match s.kind {
            ShapeKind::Circle => ((short, short), short),
            ShapeKind::Pill => ((sw / 2.0, sh / 2.0), short),
            ShapeKind::Rounded => ((sw / 2.0, sh / 2.0), s.radius.clamp(0.0, 1.0) * short),
        };
        Cut {
            centre: (cl + vw / 2.0, ct + vh / 2.0),
            half,
            radius,
            feather: s.feather,
            border: s.border,
            border_color: s.border_color.unit(),
        }
    });
    let (filter, opacity, effects) = effects_of(source, folder);
    Draw {
        shot,
        center: ((l.x + l.width / 2.0) * k, (l.y + l.height / 2.0) * k),
        draw: (draw.0 * k, draw.1 * k),
        rotation: l.rotation,
        opacity: l.opacity.clamp(0.0, 1.0) * opacity,
        uv,
        filter,
        effects,
        cut,
        tilt: (l.tilt_x, l.tilt_y),
        keep: None,
        bounds: (l.fit == Fit::Fill).then_some((bw * k / 2.0, bh * k / 2.0)),
        object,
        layout: l,
        shrunk: 1.0,
    }
}

/// A source's effects as the compositor draws them: the colour filter, its opacity, and the
/// shader effects (each with the catalog's defaults under its own settings).
fn effects_of(source: &Source, folder: Option<&std::path::Path>) -> (Filter, f32, Vec<ClipEffect>) {
    let mut filter = Filter::default();
    let mut opacity = 1.0;
    let mut effects = vec![];
    for e in source.effects.iter().filter(|e| e.enabled) {
        let num = |k: &str, d: f64| e.settings.get(k).and_then(Value::as_f64).unwrap_or(d) as f32;
        if e.kind == "color_filter_v2" {
            // colour correction: brightness added, contrast and saturation around 1
            filter.brightness = (filter.brightness + num("brightness", 0.0)).clamp(-1.0, 1.0);
            filter.contrast *= (num("contrast", 0.0) + 1.0).max(0.0);
            filter.saturation *= (num("saturation", 0.0) + 1.0).max(0.0);
            opacity *= num("opacity", 1.0).clamp(0.0, 1.0);
        } else if e.kind.starts_with("fx.") {
            let mut settings: Map<String, Value> =
                lightair_model::catalog::def(&e.kind).map(|d| d.defaults()).unwrap_or_default();
            if let Value::Object(own) = &e.settings {
                settings.extend(own.iter().map(|(k, v)| (k.clone(), v.clone())));
            }
            effects.push(ClipEffect::new(e.kind.clone(), settings));
        } else if e.kind == "sharpness_filter_v2" {
            // sharpen: lightair-render's own (the old filter's Laplacian is about four times
            // an unsharp mask a pixel wide)
            let mut settings = Map::new();
            settings
                .insert("amount".into(), Value::from((num("sharpness", 0.08).clamp(0.0, 1.0) * 4.0).min(2.0) as f64));
            settings.insert("radius".into(), Value::from(1.0));
            settings.insert("only_edges".into(), Value::from(0.0));
            effects.push(ClipEffect::new("fx.sharpen", settings));
        } else if let Some(cube) = cube_of(e) {
            // the LUT filter: lightair-render's own (a relative path: in the workspace's
            // folder, as a portable copy names its assets)
            let path = std::path::Path::new(cube);
            let file = match folder {
                Some(f) if path.is_relative() => f.join(path),
                _ => path.to_path_buf(),
            };
            let mut settings = Map::new();
            settings.insert("file".into(), Value::from(file.to_string_lossy().into_owned()));
            settings.insert("amount".into(), Value::from(num("clut_amount", 1.0).clamp(0.0, 1.0) as f64));
            effects.push(ClipEffect::new("fx.lut", settings));
        } else if let Some(wgsl) = wgsl_of(e) {
            // a custom shader (a relative path: in the workspace's folder)
            let path = std::path::Path::new(wgsl);
            let file = match folder {
                Some(f) if path.is_relative() => f.join(path),
                _ => path.to_path_buf(),
            };
            let mut settings = Map::new();
            settings.insert("file".into(), Value::from(file.to_string_lossy().into_owned()));
            settings.insert("amount".into(), Value::from(num("amount", 1.0).clamp(0.0, 1.0) as f64));
            effects.push(ClipEffect::new("fx.custom", settings));
        }
    }
    (filter, opacity, effects)
}

/// Whether two pictures are the same thing in two scenes (one of Move's rules).
type Match = dyn Fn(&Draw, &Draw) -> bool;

/// The Move transition at `e` (eased): objects in both scenes (by link, then source, then
/// name) glide from A's layout to B's; the rest of A fades out, the rest of B fades in.
fn moved(a: Vec<Draw>, b: Vec<Draw>, e: f32) -> Vec<Draw> {
    let mut taken = vec![false; a.len()];
    let mut partner = vec![None; b.len()];
    let rules: [&Match; 3] = [
        &|x, y| x.object.link.is_some() && x.object.link == y.object.link,
        &|x, y| x.object.source.is_some() && x.object.source == y.object.source,
        &|x, y| !x.object.name.is_empty() && x.object.name == y.object.name,
    ];
    for rule in rules {
        for (j, y) in b.iter().enumerate() {
            if partner[j].is_some() {
                continue;
            }
            if let Some(i) = (0..a.len()).find(|&i| !taken[i] && rule(&a[i], y)) {
                taken[i] = true;
                partner[j] = Some(i);
            }
        }
    }
    let lerp = |x: f32, y: f32| x + (y - x) * e;
    let mut out: Vec<Draw> = vec![];
    let mut a: Vec<Option<Draw>> = a.into_iter().map(Some).collect();
    // A's own, fading out, behind
    for (i, d) in a.iter_mut().enumerate() {
        if !taken[i]
            && let Some(mut d) = d.take()
        {
            d.opacity *= 1.0 - e;
            out.push(d);
        }
    }
    for (j, mut d) in b.into_iter().enumerate() {
        match partner[j].and_then(|i| a[i].take()) {
            Some(from) => {
                // B's picture, gliding from where A had it (its size by A's box to B's)
                let (fl, tl) = (from.layout, d.layout);
                let scale =
                    (lerp(fl.width, tl.width) / tl.width.max(1e-3), lerp(fl.height, tl.height) / tl.height.max(1e-3));
                d.center = (lerp(from.center.0, d.center.0), lerp(from.center.1, d.center.1));
                // (one drawn smaller on either side glides between how small they are)
                let small = lerp(from.shrunk, d.shrunk) / d.shrunk.max(1e-3);
                let scale = (scale.0 * small, scale.1 * small);
                d.draw = (d.draw.0 * scale.0, d.draw.1 * scale.1);
                // (the box a covering picture is cut to, with it)
                d.bounds = d.bounds.map(|b| (b.0 * scale.0, b.1 * scale.1));
                d.rotation = lerp(fl.rotation, tl.rotation);
                d.tilt = (lerp(fl.tilt_x, tl.tilt_x), lerp(fl.tilt_y, tl.tilt_y));
                d.opacity = lerp(from.opacity, d.opacity);
            }
            None => d.opacity *= e,
        }
        out.push(d);
    }
    out
}

/// The desktop's Move easing (cubic in and out).
/// A whole scene drawn: read back, or a texture where frames stay on the GPU.
struct Whole {
    bytes: Vec<u8>,
    texture: Option<wgpu::Texture>,
}

/// One side of a transition (a whole frame, `size`) as a layer, as its [`crate::transitions::Side`] has it.
fn side_layer<'a>(
    frame: &'a Whole,
    size: (u32, u32),
    side: &'a crate::transitions::Side,
    mask: Option<&'a crate::mask::MaskImage>,
    time_s: f32,
) -> Option<Layer<'a>> {
    let (w, h) = (size.0 as f32, size.1 as f32);
    if !side.shown() {
        return None;
    }
    let (gw, gh) = (w * side.grow, h * side.grow);
    let (mut cx, cy) = (w / 2.0 + side.dx * w, h / 2.0 + side.dy * h);
    // a wipe: only its left part, up to where the edge has got to
    let r = side.reveal.clamp(0.0, 1.0);
    let (draw, uv) = if r < 1.0 {
        cx = cx - gw / 2.0 + gw * r / 2.0;
        ((gw * r, gh), (0.0, 0.0, r, 1.0))
    } else {
        ((gw, gh), (0.0, 0.0, 1.0, 1.0))
    };
    Some(Layer {
        pixels: match &frame.texture {
            Some(t) => Pixels::Texture(t),
            None => Pixels::Rgba(&frame.bytes),
        },
        size,
        center: (cx, cy),
        draw,
        rotation: side.spin,
        opacity: side.opacity.clamp(0.0, 1.0),
        premultiplied: false,
        // (a frame drawn by the compositor: premultiplied)
        unpremultiply: Unpremultiply::Encoded,
        linear: false,
        filter: Filter {
            blur: side.blur.clamp(0.0, 1.0),
            brightness: side.brightness.clamp(-1.0, 1.0),
            ..Filter::default()
        },
        masks: &[],
        effects: &side.effects,
        time: time_s,
        uv,
        uv_turn: 0.0,
        cut: None,
        tilt: side.tilt,
        keep: None,
        bounds: None,
        blend: side.blend.unwrap_or_default(),
        key: None,
        mask,
        cam_bg: None,
        grade: None,
        curves: None,
        looks: None,
    })
}

fn ease_in_out(t: f32) -> f32 {
    if t < 0.5 { 4.0 * t * t * t } else { 1.0 - (-2.0 * t + 2.0).powi(3) / 2.0 }
}
