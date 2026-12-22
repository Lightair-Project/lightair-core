//! Transitions (lightair-docs/lightair/docs/plans/transitions.md): what each one does to the two
//! pictures either side of it, in one place for the Editor's cuts and Live's scene changes. A
//! transition is a [`Look`] at a point through it: how the outgoing side (`a`) and the incoming
//! side (`b`) are faded, moved, grown, turned, tilted, blurred, masked, brightened or run through
//! effects, which of them is drawn on top, and any colour laid over both. Each renderer applies a
//! [`Side`] to what it draws (the Editor to a clip's layer, Live to a scene's objects); what a
//! renderer can't apply it doesn't offer.

use serde_json::json;

use crate::sequence::{BlendMode, ClipEffect, Mask, MaskMode, MaskShape, TransitionKind};

/// What a transition does to one of its two pictures.
#[derive(Debug, Clone, PartialEq)]
pub struct Side {
    pub opacity: f32,
    /// Moved by fractions of the frame's width and height.
    pub dx: f32,
    pub dy: f32,
    /// Grown about its centre.
    pub grow: f32,
    /// Turned (degrees).
    pub spin: f32,
    /// Blurred (0..1).
    pub blur: f32,
    /// Wider and higher than it is, each way on its own.
    pub stretch: (f32, f32),
    /// Only what's on one side of a line across the frame: (nx, ny, d), where nx·x + ny·y ≥ d (the
    /// frame's pixels).
    pub keep: Option<(f32, f32, f32)>,
    /// Shown only from its left edge to this far across (0..1).
    pub reveal: f32,
    /// Tilted in 3D (degrees about the horizontal and vertical axes).
    pub tilt: (f32, f32),
    /// Shown only through these (fractions of the picture, as a clip's masks).
    pub masks: Vec<Mask>,
    /// Run through these as well (the catalog's effects).
    pub effects: Vec<ClipEffect>,
    /// Lightened (+) or darkened (−), −1..1.
    pub brightness: f32,
    /// Mixed with what's under it this way (`None`: as it is).
    pub blend: Option<BlendMode>,
    /// Mixed with what's under it in linear light, as light adds (a film dissolve).
    pub linear: bool,
    /// Shown only where a picture is bright (or dark) enough, the edge moving through its
    /// brightness (a luma fade, a luma matte).
    pub luma: Option<Luma>,
}

/// A reveal through a picture's brightness: at 0 nothing of the side shows, at 1 all of it; in
/// between, the parts past the edge (the brightest first, or the darkest), the edge `soft`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Luma {
    pub of: LumaOf,
    pub at: f32,
    /// The edge's softness, a fraction of the brightness range (0.01..1).
    pub soft: f32,
    pub bright_first: bool,
}

/// Whose brightness a [`Luma`] reveal goes by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LumaOf {
    /// The side's own picture.
    Own,
    /// The transition's own picture or video (a luma matte's, picked in the Inspector).
    Matte,
}

impl Luma {
    /// How much of `rgba` (`size`) shows, drawn `width` wide at most: by its brightness, or, for
    /// a video matte (`direct`), its brightness is how much shows (white shows it), the edge
    /// softened. Its alpha and size.
    pub fn mask(&self, rgba: &[u8], size: (u32, u32), width: u32, direct: bool) -> Option<(Vec<u8>, (u32, u32))> {
        let (sw, sh) = (size.0.max(1) as usize, size.1.max(1) as usize);
        if rgba.len() < sw * sh * 4 {
            return None;
        }
        let mw = (width as usize).min(sw).max(1);
        let mh = ((mw * sh) / sw).max(1);
        let s = self.soft.clamp(0.01, 1.0);
        let mut alpha = vec![0u8; mw * mh];
        for y in 0..mh {
            for x in 0..mw {
                let i = ((y * sh / mh) * sw + x * sw / mw) * 4;
                let v = (0.2126 * rgba[i] as f32 + 0.7152 * rgba[i + 1] as f32 + 0.0722 * rgba[i + 2] as f32) / 255.0;
                let a = if direct { ((v - 0.5 + s / 2.0) / s).clamp(0.0, 1.0) } else { self.alpha(v) };
                alpha[y * mw + x] = (a * 255.0).round() as u8;
            }
        }
        Some((alpha, (mw as u32, mh as u32)))
    }

    /// How much of a pixel `y` bright (0..1) shows.
    pub fn alpha(&self, y: f32) -> f32 {
        let x = if self.bright_first { y } else { 1.0 - y };
        let s = self.soft.clamp(0.01, 1.0);
        ((x - (1.0 - self.at.clamp(0.0, 1.0) * (1.0 + s))) / s).clamp(0.0, 1.0)
    }
}

impl Default for Side {
    fn default() -> Self {
        Side {
            opacity: 1.0,
            dx: 0.0,
            dy: 0.0,
            grow: 1.0,
            spin: 0.0,
            blur: 0.0,
            stretch: (1.0, 1.0),
            keep: None,
            reveal: 1.0,
            tilt: (0.0, 0.0),
            masks: Vec::new(),
            effects: Vec::new(),
            brightness: 0.0,
            blend: None,
            linear: false,
            luma: None,
        }
    }
}

impl Side {
    fn hidden() -> Side {
        Side { opacity: 0.0, ..Side::default() }
    }

    fn faded(opacity: f32) -> Side {
        Side { opacity, ..Side::default() }
    }

    /// It's drawn at all.
    pub fn shown(&self) -> bool {
        self.opacity > 0.001
    }
}

/// A colour laid over both pictures (a dip's colour, a flash, a light leak).
#[derive(Debug, Clone, PartialEq)]
pub struct Over {
    pub colour: u32,
    pub opacity: f32,
    pub blend: BlendMode,
    /// Only through this (fractions of the frame); `None`: the whole frame.
    pub mask: Option<Mask>,
}

/// A transition at one point through it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Look {
    pub a: Side,
    pub b: Side,
    /// `a` is drawn over `b` (a picture that uncovers, turns or folds away).
    pub a_on_top: bool,
    pub over: Vec<Over>,
}

impl Default for Over {
    fn default() -> Self {
        Over { colour: 0, opacity: 0.0, blend: BlendMode::Normal, mask: None }
    }
}

/// 1 at the middle, 0 at both ends.
fn bell(k: f32) -> f32 {
    1.0 - (2.0 * k - 1.0).abs()
}

fn smooth(k: f32) -> f32 {
    let k = k.clamp(0.0, 1.0);
    k * k * (3.0 - 2.0 * k)
}

fn fx(kind: &str, settings: &[(&str, f32)]) -> ClipEffect {
    let mut map = serde_json::Map::new();
    for (k, v) in settings {
        map.insert((*k).to_string(), json!(*v));
    }
    ClipEffect::new(kind, map)
}

fn mask(shape: MaskShape, x: f32, y: f32, w: f32, h: f32) -> Mask {
    Mask { x, y, w, h, ..Mask::new(shape) }
}

fn rect(x: f32, y: f32, w: f32, h: f32) -> Mask {
    mask(MaskShape::Rectangle { radius: 0.0 }, x, y, w, h)
}

/// A closed path through `points` (fractions of the picture). A path is smoothed between its
/// points, so each straight edge gets points along it: it stays straight.
fn path(points: Vec<(f32, f32)>) -> Mask {
    let mut dense = Vec::with_capacity(points.len() * 8);
    for (i, a) in points.iter().enumerate() {
        let b = points[(i + 1) % points.len()];
        let steps = (((b.0 - a.0).hypot(b.1 - a.1)) / 0.04).ceil().clamp(1.0, 40.0) as usize;
        for j in 0..steps {
            let t = j as f32 / steps as f32;
            dense.push((a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t));
        }
    }
    // (the path's points are in the mask's box: the whole picture)
    mask(MaskShape::Path { points: dense }, 0.5, 0.5, 1.0, 1.0)
}

/// A wedge from the centre, turning clockwise from the top through `turn` (0..1 of a circle),
/// reaching `reach` (fractions of the picture's half-diagonal).
fn wedge(turn: f32, from: f32, reach: f32, aspect: f32) -> Vec<(f32, f32)> {
    let steps = 48;
    let mut pts = vec![(0.5, 0.5)];
    for i in 0..=steps {
        let a = (from + turn * i as f32 / steps as f32) * std::f32::consts::TAU - std::f32::consts::FRAC_PI_2;
        let r = 0.75 * reach;
        pts.push((0.5 + r * a.cos(), 0.5 + r * a.sin() * aspect.max(0.1)));
    }
    pts
}

/// The look of `kind` at `k` (0..1, through its ease) and `e` (its smooth form: what moves use),
/// for pictures `aspect` wide (width ÷ height), with a dip's `colour`.
pub fn look(kind: TransitionKind, k: f32, e: f32, aspect: f32, colour: Option<u32>) -> Look {
    use TransitionKind as K;
    let k = k.clamp(0.0, 1.0);
    let e = e.clamp(0.0, 1.0);
    let d = Side::default;
    let half = k >= 0.5;
    // the picture that shows either side of the middle
    let switch = |a: Side, b: Side| if half { (Side::hidden(), b) } else { (a, Side::hidden()) };
    let both = |a: Side, b: Side| Look { a, b, ..Look::default() };
    match kind {
        // ---- dissolves
        K::Crossfade | K::Move | K::MorphCut => {
            // (Move and Morph cut: a dissolve in the Editor, which can't tell objects or faces
            // apart; Live moves its scenes' objects itself)
            let b = if kind == K::MorphCut { Side { opacity: k, blur: 0.15 * bell(k), ..d() } } else { Side::faded(k) };
            both(d(), b)
        }
        K::DipToBlack | K::DipToWhite | K::DipToColour => {
            let c = match kind {
                K::DipToBlack => 0x000000,
                K::DipToWhite => 0xFFFFFF,
                _ => colour.unwrap_or(0x000000),
            };
            let (a, b) = switch(d(), d());
            Look { a, b, over: vec![Over { colour: c, opacity: bell(k), ..Over::default() }], ..Look::default() }
        }
        // mixed as light mixes (in linear light, not the encoded values): the middle brighter,
        // as film's is
        K::FilmDissolve => both(d(), Side { opacity: k, linear: true, ..d() }),
        K::AdditiveDissolve => both(
            Side::faded((2.0 - 2.0 * k).min(1.0)),
            Side { opacity: (2.0 * k).min(1.0), blend: Some(BlendMode::Add), ..d() },
        ),
        // the next picture appears by its brightness: its brightest parts first, its darkest last
        K::LumaFade => {
            both(d(), Side { luma: Some(Luma { of: LumaOf::Own, at: k, soft: 0.3, bright_first: true }), ..d() })
        }
        // the brighter of the two, pixel by pixel (as a whole colour), each faded in and out at
        // its end: the middle is exactly the brighter of each pixel
        K::BrighterWins => both(
            Side::faded((2.0 - 2.0 * k).min(1.0)),
            Side { opacity: (2.0 * k).min(1.0), blend: Some(BlendMode::LighterColour), ..d() },
        ),
        // ---- slides and pushes
        K::Slide => both(Side { dx: -e, ..d() }, Side { dx: 1.0 - e, ..d() }),
        K::SlideRight => both(Side { dx: e, ..d() }, Side { dx: e - 1.0, ..d() }),
        K::SlideUp => both(Side { dy: -e, ..d() }, Side { dy: 1.0 - e, ..d() }),
        K::SlideDown => both(Side { dy: e, ..d() }, Side { dy: e - 1.0, ..d() }),
        K::Push => {
            let blur = 0.35 * bell(k);
            both(Side { dx: -e, blur, ..d() }, Side { dx: 1.0 - e, blur, ..d() })
        }
        K::Cover => both(d(), Side { dx: 1.0 - e, ..d() }),
        K::Uncover => Look { a: Side { dx: -e, ..d() }, b: d(), a_on_top: true, ..Look::default() },
        K::Split => {
            // the old picture parts from the middle
            let gap = e * 0.5;
            let a = Side {
                masks: vec![
                    rect((0.5 - gap) / 2.0, 0.5, 0.5 - gap, 1.2),
                    Mask { mode: MaskMode::Add, ..rect(1.0 - (0.5 - gap) / 2.0, 0.5, 0.5 - gap, 1.2) },
                ],
                ..d()
            };
            Look { a, b: d(), a_on_top: true, ..Look::default() }
        }
        K::Swap => {
            let b_ = bell(k);
            let a = Side { dx: -0.35 * b_, grow: 1.0 - 0.2 * b_, opacity: if half { 0.0 } else { 1.0 }, ..d() };
            let b = Side { dx: 0.35 * b_, grow: 1.0 - 0.2 * b_, ..d() };
            Look { a, b, a_on_top: !half, ..Look::default() }
        }
        K::WhipPan => {
            let blur = bell(k).powf(0.6);
            both(Side { dx: -e, blur, ..d() }, Side { dx: 1.0 - e, blur, ..d() })
        }
        // ---- wipes (the new picture over the old, through a growing shape)
        K::Wipe => both(d(), Side { reveal: e, ..d() }),
        K::DiagonalWipe => {
            // an edge leaning right, sweeping across from the left
            let p = -0.1 + 1.6 * e;
            both(d(), Side { masks: vec![path(vec![(-0.6, -0.1), (p, -0.1), (p - 0.45, 1.1), (-0.6, 1.1)])], ..d() })
        }
        K::BarnDoor => both(d(), Side { masks: vec![rect(0.5, 0.5, e, 1.2)], ..d() }),
        K::Clock => both(d(), Side { masks: vec![path(wedge(e, 0.0, 2.0, aspect))], ..d() }),
        K::Radial => both(d(), Side { masks: vec![path(wedge(e, -e / 2.0, 2.0, aspect))], ..d() }),
        K::Spiral => both(d(), Side { masks: vec![path(wedge(e, 0.0, 0.3 + 1.7 * e, aspect))], ..d() }),
        K::Iris => {
            let r = 1.6 * e;
            both(
                d(),
                Side {
                    masks: vec![Mask { feather: 0.02, ..mask(MaskShape::Ellipse, 0.5, 0.5, r, r * aspect) }],
                    ..d()
                },
            )
        }
        K::Blinds => {
            let n = 8;
            let masks = (0..n).map(|i| rect((i as f32 + 0.5) / n as f32, 0.5, e / n as f32 + 0.001, 1.2)).collect();
            both(d(), Side { masks, ..d() })
        }
        K::Checkerboard => {
            let (cols, rows) = (8, 5);
            let mut masks = Vec::new();
            for i in 0..cols {
                for j in 0..rows {
                    let late = ((i + j) % 2) as f32 * 0.5;
                    let s = ((k - late) * 2.0).clamp(0.0, 1.0);
                    if s > 0.0 {
                        masks.push(rect(
                            (i as f32 + 0.5) / cols as f32,
                            (j as f32 + 0.5) / rows as f32,
                            s / cols as f32,
                            s / rows as f32,
                        ));
                    }
                }
            }
            both(d(), Side { opacity: if masks.is_empty() { 0.0 } else { 1.0 }, masks, ..d() })
        }
        K::ZigZag => {
            let edge = -0.15 + 1.3 * e;
            let mut pts = vec![(-0.1, -0.1)];
            for i in 0..=12 {
                let y = i as f32 / 12.0;
                pts.push((edge + if i % 2 == 0 { 0.06 } else { -0.06 }, y));
            }
            pts.push((-0.1, 1.1));
            both(d(), Side { masks: vec![path(pts)], ..d() })
        }
        K::GradientWipe => both(
            d(),
            Side { masks: vec![Mask { feather: 0.25, ..rect(-0.35 + 0.85 * e, 0.5, 1.4 * e + 0.3, 1.2) }], ..d() },
        ),
        K::ShapeWipe => {
            // a star growing from the middle
            let r = 1.5 * e;
            let pts = (0..10)
                .map(|i| {
                    let a = i as f32 / 10.0 * std::f32::consts::TAU - std::f32::consts::FRAC_PI_2;
                    let rr = if i % 2 == 0 { r } else { r * 0.45 };
                    (0.5 + rr * a.cos() * 0.5, 0.5 + rr * a.sin() * 0.5 * aspect)
                })
                .collect();
            both(d(), Side { masks: vec![path(pts)], ..d() })
        }
        // ---- zooms and moves
        K::Zoom => both(Side { grow: 1.0 + 0.15 * k, ..d() }, Side { opacity: k, grow: 1.25 - 0.25 * k, ..d() }),
        K::ZoomOut => {
            both(Side { opacity: 1.0 - e, grow: 1.0 - 0.4 * e, ..d() }, Side { grow: 1.0 + 0.3 * (1.0 - e), ..d() })
        }
        K::ZoomThrough | K::SmartZoom => {
            let (a, b) = switch(
                Side { grow: 1.0 + 2.0 * smooth(k * 2.0), blur: 0.6 * smooth(k * 2.0), ..d() },
                Side {
                    grow: 1.0 + 2.0 * (1.0 - smooth(k * 2.0 - 1.0)),
                    blur: 0.6 * (1.0 - smooth(k * 2.0 - 1.0)),
                    ..d()
                },
            );
            both(a, b)
        }
        K::CrossZoom => {
            let blur = 0.8 * bell(k);
            both(
                Side { grow: 1.0 + 1.5 * e, blur, ..d() },
                Side { opacity: smooth((k - 0.3) / 0.4), grow: 2.5 - 1.5 * e, blur, ..d() },
            )
        }
        K::PunchIn => {
            let (a, b) = switch(
                Side { grow: 1.0 + 0.3 * smooth(k * 2.0), ..d() },
                Side { grow: 1.15 - 0.15 * smooth(k * 2.0 - 1.0), ..d() },
            );
            both(a, b)
        }
        // ---- turns and 3D
        K::Spin => both(
            Side { opacity: 1.0 - e, spin: e * 180.0, grow: 1.0 - 0.6 * e, ..d() },
            Side { opacity: e, spin: (e - 1.0) * 180.0, grow: 0.4 + 0.6 * e, ..d() },
        ),
        K::SpinBlur => {
            let blur = 0.7 * bell(k);
            both(
                Side { opacity: 1.0 - e, spin: e * 360.0, blur, ..d() },
                Side { opacity: e, spin: (e - 1.0) * 360.0, blur, ..d() },
            )
        }
        K::Flip => {
            let (a, b) = switch(
                Side { tilt: (0.0, 90.0 * smooth(k * 2.0)), ..d() },
                Side { tilt: (0.0, -90.0 * (1.0 - smooth(k * 2.0 - 1.0))), ..d() },
            );
            both(a, b)
        }
        K::Cube => both(
            Side { tilt: (0.0, -90.0 * e), dx: -0.5 * e, grow: 1.0 - 0.15 * bell(k), ..d() },
            Side { tilt: (0.0, 90.0 * (1.0 - e)), dx: 0.5 * (1.0 - e), grow: 1.0 - 0.15 * bell(k), ..d() },
        ),
        K::PageTurn => Look {
            a: Side {
                tilt: (0.0, -100.0 * e),
                dx: -0.5 * e,
                brightness: -0.3 * e,
                opacity: if e > 0.95 { 0.0 } else { 1.0 },
                ..d()
            },
            b: d(),
            a_on_top: true,
            ..Look::default()
        },
        K::PageCurl => Look {
            a: Side {
                masks: vec![Mask { feather: 0.04, rotation: 12.0, ..rect(0.5 - e * 0.6, 0.5, 1.4 - 1.2 * e, 1.6) }],
                brightness: -0.1 * e,
                ..d()
            },
            b: d(),
            a_on_top: true,
            ..Look::default()
        },
        K::Fold => Look {
            a: Side { tilt: (90.0 * e, 0.0), dy: 0.25 * e, brightness: -0.4 * e, ..d() },
            b: d(),
            a_on_top: true,
            ..Look::default()
        },
        K::Door => Look {
            a: Side { tilt: (0.0, 85.0 * e), dx: -0.35 * e, brightness: -0.3 * e, ..d() },
            b: d(),
            a_on_top: true,
            ..Look::default()
        },
        K::Tumble => Look {
            a: Side { spin: 70.0 * e, dy: 1.3 * e * e, dx: 0.15 * e, grow: 1.0 - 0.2 * e, ..d() },
            b: d(),
            a_on_top: true,
            ..Look::default()
        },
        // ---- light and lens
        K::Blur => {
            let haze = bell(k);
            both(Side { blur: haze * 0.9, ..d() }, Side { opacity: e, blur: haze * 0.9, ..d() })
        }
        K::DirectionalBlur => {
            let haze = bell(k);
            both(
                Side { blur: haze * 0.8, dx: -0.08 * e, ..d() },
                Side { opacity: e, blur: haze * 0.8, dx: 0.08 * (1.0 - e), ..d() },
            )
        }
        K::LightLeak => Look {
            a: d(),
            b: Side::faded(smooth(k)),
            over: vec![Over {
                colour: 0xFF9A3C,
                opacity: 0.85 * bell(k),
                blend: BlendMode::Screen,
                mask: Some(Mask { feather: 0.35, ..mask(MaskShape::Ellipse, 0.2 + 0.6 * k, 0.4, 0.9, 1.4) }),
            }],
            ..Look::default()
        },
        K::Flash => {
            let (a, b) = switch(d(), d());
            Look {
                a,
                b,
                over: vec![Over { colour: 0xFFFFFF, opacity: bell(k).powf(1.5), blend: BlendMode::Add, mask: None }],
                ..Look::default()
            }
        }
        K::FlareSweep => Look {
            a: d(),
            b: Side::faded(smooth(k)),
            over: vec![Over {
                colour: 0xFFF2C8,
                opacity: 0.9 * bell(k),
                blend: BlendMode::Screen,
                mask: Some(Mask {
                    feather: 0.2,
                    rotation: -20.0,
                    ..mask(MaskShape::Ellipse, -0.2 + 1.4 * k, 0.5, 0.18, 1.6)
                }),
            }],
            ..Look::default()
        },
        K::Glow => {
            let g = fx("fx.glow", &[("amount", bell(k)), ("threshold", 0.5), ("glow_size", 1.5)]);
            both(Side { effects: vec![g.clone()], ..d() }, Side { opacity: smooth(k), effects: vec![g], ..d() })
        }
        // ---- glitch
        K::Glitch => {
            let b_ = bell(k);
            let fxs = vec![
                fx("fx.vhs", &[("amount", b_), ("tracking", b_), ("bleed", 0.6 * b_)]),
                fx("fx.chroma", &[("amount", b_), ("angle", 0.0)]),
            ];
            let jitter = if (k * 37.0).fract() > 0.5 { 0.02 * b_ } else { -0.02 * b_ };
            let (a, b) =
                switch(Side { effects: fxs.clone(), dx: jitter, ..d() }, Side { effects: fxs, dx: -jitter, ..d() });
            both(a, b)
        }
        K::DataMosh => {
            let px = fx("fx.pixelate", &[("block_size", 2.0 + 46.0 * bell(k))]);
            both(
                Side { effects: vec![px.clone()], ..d() },
                Side { opacity: smooth((k - 0.25) / 0.5), effects: vec![px], ..d() },
            )
        }
        K::Pixelate => {
            let px = fx("fx.pixelate", &[("block_size", 2.0 + 62.0 * bell(k))]);
            let (a, b) = switch(Side { effects: vec![px.clone()], ..d() }, Side { effects: vec![px], ..d() });
            both(a, b)
        }
        K::RgbSplit => {
            let c = fx("fx.chroma", &[("amount", bell(k)), ("angle", 0.0)]);
            both(Side { effects: vec![c.clone()], ..d() }, Side { opacity: smooth(k), effects: vec![c], ..d() })
        }
        K::TapeStop => {
            let (a, b) = switch(
                Side {
                    effects: vec![fx(
                        "fx.vhs",
                        &[("amount", smooth(k * 2.0)), ("tracking", smooth(k * 2.0)), ("bleed", 0.5)],
                    )],
                    brightness: -0.5 * smooth(k * 2.0),
                    grow: 1.0 + 0.05 * smooth(k * 2.0),
                    ..d()
                },
                Side { brightness: -0.5 * (1.0 - smooth(k * 2.0 - 1.0)), ..d() },
            );
            both(a, b)
        }
        K::Scanlines => {
            let sl = fx("fx.scanlines", &[("amount", bell(k)), ("line_size", 3.0), ("curvature", 0.2 * bell(k))]);
            let (a, b) = switch(Side { effects: vec![sl.clone()], ..d() }, Side { effects: vec![sl], ..d() });
            both(a, b)
        }
        // ---- stylised
        K::InkBleed => {
            let blobs = [(0.3, 0.4, 1.0), (0.65, 0.55, 0.8), (0.5, 0.25, 0.6), (0.45, 0.75, 0.7)];
            let masks = blobs
                .iter()
                .map(|(x, y, s)| Mask {
                    feather: 0.08,
                    ..mask(MaskShape::Ellipse, *x, *y, 2.2 * e * s, 2.2 * e * s * aspect)
                })
                .collect();
            both(d(), Side { masks, ..d() })
        }
        K::Burn => {
            let r = 1.8 * e;
            Look {
                a: d(),
                b: Side {
                    masks: vec![Mask { feather: 0.05, ..mask(MaskShape::Ellipse, 0.55, 0.45, r, r * aspect) }],
                    ..d()
                },
                over: vec![Over {
                    colour: 0xFF5A1A,
                    opacity: 0.7 * bell(k),
                    blend: BlendMode::Add,
                    mask: Some(Mask {
                        feather: 0.12,
                        ..mask(MaskShape::Ellipse, 0.55, 0.45, r + 0.05, (r + 0.05) * aspect)
                    }),
                }],
                ..Look::default()
            }
        }
        K::Ripple => {
            let w = fx("fx.wave", &[("amount", 0.6 * bell(k)), ("frequency", 0.7), ("speed", 0.5)]);
            both(Side { effects: vec![w.clone()], ..d() }, Side { opacity: smooth(k), effects: vec![w], ..d() })
        }
        K::Shatter => Look {
            a: Side {
                effects: vec![fx("fx.pixelate", &[("block_size", 2.0 + 40.0 * e)])],
                tilt: (25.0 * e, -30.0 * e),
                grow: 1.0 + 0.3 * e,
                opacity: 1.0 - smooth((k - 0.4) / 0.6),
                ..d()
            },
            b: d(),
            a_on_top: true,
            ..Look::default()
        },
        K::Halftone => {
            // (none at its very ends, so nothing jumps there)
            let h: Vec<ClipEffect> = if bell(k) > 0.08 {
                vec![fx("fx.halftone", &[("dot_size", 2.0 + 22.0 * bell(k)), ("angle", 0.4), ("colored", 1.0)])]
            } else {
                Vec::new()
            };
            both(Side { effects: h.clone(), ..d() }, Side { opacity: smooth(k), effects: h, ..d() })
        }
        // ---- overlays: the switch under them (the renderer draws the overlay's own picture)
        // a picture's or video's brightness reveals the next (its darkest first); the renderer
        // reads it, and its softness, from the transition (none picked: by the next's own)
        K::LumaMatte => {
            both(d(), Side { luma: Some(Luma { of: LumaOf::Matte, at: k, soft: 0.1, bright_first: false }), ..d() })
        }
        K::Stinger | K::Scene | K::Composition => {
            let (a, b) = switch(d(), d());
            both(a, b)
        }
    }
}
