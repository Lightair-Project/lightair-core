//! The edit document (`edit.json`): what the Editor changes about a take or recording. Times are
//! in milliseconds of the source (the take), not of the result: cuts and speed decide the result
//! (`timeline`).

use serde::{Deserialize, Serialize};

/// A kept stretch of the source, played at `speed`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Clip {
    pub start_ms: u64,
    pub end_ms: u64,
    #[serde(default = "one")]
    pub speed: f32,
}

fn one() -> f32 {
    1.0
}

/// Where a zoom looks.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Focus {
    /// Follows the pointer.
    Pointer,
    /// A fixed point, as fractions of the screen (0..1).
    Point { x: f32, y: f32 },
}

/// A zoom: from `start_ms` to `end_ms` (source time) the screen is magnified `scale` times
/// around `focus`; easing in and out is the zoom engine's.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Zoom {
    pub start_ms: u64,
    pub end_ms: u64,
    pub scale: f32,
    pub focus: Focus,
    /// Made by the automatic zoom (re-made when it runs again); `false` once the user edits it.
    #[serde(default)]
    pub auto: bool,
    /// A loupe: magnifies a shape around where it looks (`scale` is the magnification) instead
    /// of zooming the whole frame.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loupe: Option<Loupe>,
}

/// A loupe's shape and size.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Loupe {
    /// A circle; else a rounded box.
    pub circle: bool,
    /// Its height as a share of the frame's (0.1–0.5).
    pub size: f32,
}

impl Default for Loupe {
    fn default() -> Self {
        Loupe { circle: true, size: 0.28 }
    }
}

impl Zoom {
    /// A new zoom of the whole frame.
    pub fn new(start_ms: u64, end_ms: u64, scale: f32, focus: Focus) -> Zoom {
        Zoom { start_ms, end_ms, scale, focus, auto: false, loupe: None }
    }
}

/// An area hidden for a while (passwords, keys, messages): `x`, `y`, `w`, `h` as fractions of
/// the screen, so it stays on the same spot through zooms.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Mask {
    pub start_ms: u64,
    pub end_ms: u64,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

/// How the pointer is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Pointer {
    /// 0 pointer, 1 dot, 2 ring (as the live effect).
    pub style: i64,
    pub size: f32,
    /// 0 exact .. 1 a slow glide.
    pub smoothing: f32,
    pub hidden: bool,
    /// Clicks: 0 none, 1 circle, 2 ripple.
    pub clicks: i64,
    /// Fade the pointer out after it has been still for a while.
    #[serde(default)]
    pub idle_hide: bool,
    /// Fade the pointer out while keys are pressed.
    #[serde(default)]
    pub hide_typing: bool,
}

impl Default for Pointer {
    fn default() -> Self {
        Pointer { style: 0, size: 1.5, smoothing: 0.5, hidden: false, clicks: 2, idle_hide: false, hide_typing: false }
    }
}

/// The frame around the screen. By default there's none: no backdrop, no space around the
/// screen, so a take looks as it was recorded until a backdrop and padding are chosen.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Look {
    /// Older takes' backdrop: one of [`crate::sequence::Background::SCREEN`] by number, or none
    /// (-1). Read into [`Edit::backdrop`] ([`Edit::backdrop_now`]); new takes leave it at -1.
    pub backdrop: i64,
    /// Space around the screen, as a fraction of the result's height.
    pub padding: f32,
    /// Corner radius, as a fraction of the screen's short side (with padding only).
    pub radius: f32,
    /// The shadow under the screen (with a backdrop only).
    pub shadow: f32,
    /// Space between the take's rounded, shadowed edge and its picture, as a fraction of the
    /// result's height: the backdrop shows through it.
    #[serde(default)]
    pub inset: f32,
    /// Motion blur on the zoom camera, pans and the pointer (docs/plans/screen-studio.md, 4.3).
    #[serde(default = "yes")]
    pub motion_blur: bool,
    /// How long the blur's shutter is open, in degrees of a frame: 180 is the film standard,
    /// 360 the whole frame time (a longer streak), 0 none.
    #[serde(default = "shutter_degrees")]
    pub shutter: f32,
}

fn shutter_degrees() -> f32 {
    180.0
}

impl Default for Look {
    fn default() -> Self {
        Look { backdrop: -1, padding: 0.0, radius: 0.015, shadow: 0.5, inset: 0.0, motion_blur: true, shutter: 180.0 }
    }
}

/// How the zoom camera moves between views.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ZoomFeel {
    /// 1 is the default pace; 0.4 slower .. 2.5 faster.
    pub speed: f32,
    /// 0 a smooth glide, 1 a small overshoot that settles.
    pub ease: i64,
    /// Zooms cut straight to their view (no move).
    pub instant: bool,
    /// The take's camera (a clip with [`crate::sequence::TakeRole::Camera`]) gets smaller while
    /// the zoom track zooms in, so it covers less of the zoomed picture. The camera never zooms
    /// with the picture either way.
    #[serde(default = "yes")]
    pub camera_shrink: bool,
}

fn yes() -> bool {
    true
}

impl Default for ZoomFeel {
    fn default() -> Self {
        ZoomFeel { speed: 1.0, ease: 0, instant: false, camera_shrink: true }
    }
}

/// What a stretch of the layouts track shows (`Sequence::layouts`): the layouts Live's screen
/// recording scenes have (`lightair_model::screen_layouts`), and the camera standing in a corner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LayoutKind {
    /// The screen alone (the camera hidden).
    Screen,
    /// The camera in a bubble in a corner, over the screen.
    Bubble,
    /// The screen and the camera side by side.
    SideBySide,
    /// The camera across the whole frame.
    Camera,
    /// The camera standing in a corner, its background keyed out (its clip's key).
    Cutout,
}

impl LayoutKind {
    pub const ALL: [LayoutKind; 5] =
        [LayoutKind::Screen, LayoutKind::Bubble, LayoutKind::SideBySide, LayoutKind::Camera, LayoutKind::Cutout];

    pub fn name(self) -> &'static str {
        match self {
            LayoutKind::Screen => "Screen",
            LayoutKind::Bubble => "Bubble",
            LayoutKind::SideBySide => "Side by side",
            LayoutKind::Camera => "Camera",
            LayoutKind::Cutout => "Cutout",
        }
    }
}

/// A corner of the frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Corner {
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

/// How a layout places the camera and the screen. Fractions are of the frame's height.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CamStyle {
    /// The bubble's (and the cutout's) corner.
    pub corner: Corner,
    /// The bubble's size (its height).
    pub size: f32,
    /// Space between the bubble and the frame's edges.
    pub margin: f32,
    /// Side by side: the camera on the left of the screen.
    pub camera_left: bool,
    /// Side by side: the screen's share of the width.
    pub split: f32,
    /// Side by side: the space around the two and between them.
    pub gap: f32,
}

impl Default for CamStyle {
    fn default() -> Self {
        CamStyle {
            corner: Corner::BottomRight,
            size: 0.22,
            margin: 0.04,
            camera_left: false,
            split: 0.62,
            gap: 0.03,
        }
    }
}

/// One stretch of the layouts track (timeline time): from `start_ms` to `end_ms` the take's
/// camera and screen are arranged as `kind`. Arriving from a stretch that ends where it starts,
/// they glide from that arrangement over `move_ms`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CamLayout {
    pub start_ms: u64,
    pub end_ms: u64,
    pub kind: LayoutKind,
    #[serde(default)]
    pub style: CamStyle,
    /// How long the glide in takes (0 cuts).
    #[serde(default = "move_in")]
    pub move_ms: u64,
    /// 0 a smooth glide, 1 a small overshoot that settles.
    #[serde(default)]
    pub ease: i64,
}

fn move_in() -> u64 {
    400
}

/// A box on the frame (x, y, w, h), in the frame's pixels.
pub type Rect = (f32, f32, f32, f32);

/// Where a layout puts the camera and the screen on a frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Arranged {
    /// The camera's box (its picture covers it, cut to its shape).
    pub camera: Rect,
    /// Its corners' radius, as a fraction of the box's short side (0.5: a circle on a square).
    pub radius: f32,
    pub camera_opacity: f32,
    /// The screen's box (its picture fitted inside, keeping its shape); `None`: where its clip
    /// puts it.
    pub screen: Option<Rect>,
    /// How far the screen is in a box of its own (0..1): a take's screen is then cut to its
    /// card (the backdrop around it left out).
    pub boxed: f32,
}

impl CamLayout {
    /// A new stretch of `kind` with the default style and move.
    pub fn new(start_ms: u64, end_ms: u64, kind: LayoutKind) -> CamLayout {
        CamLayout { start_ms, end_ms, kind, style: CamStyle::default(), move_ms: move_in(), ease: 0 }
    }

    /// Where it puts the camera and the screen on a `frame` (w, h) for a screen of `aspect`
    /// (w/h), a bubble round (its corners the camera clip's own: [`CamLayout::arrange_with`]).
    pub fn arrange(&self, frame: (f32, f32), aspect: f32) -> Arranged {
        self.arrange_with(frame, aspect, 0.5)
    }

    /// As [`CamLayout::arrange`], the bubble's corners `bubble_radius` (a fraction of its side:
    /// 0.5 a circle), the camera clip's own.
    pub fn arrange_with(&self, frame: (f32, f32), aspect: f32, bubble_radius: f32) -> Arranged {
        let (w, h) = frame;
        let s = &self.style;
        let fit = |aspect: f32, (x, y, bw, bh): Rect| -> Rect {
            let (fw, fh) = if bw / bh.max(1e-3) > aspect { (bh * aspect, bh) } else { (bw, bw / aspect.max(1e-3)) };
            (x + (bw - fw) / 2.0, y + (bh - fh) / 2.0, fw, fh)
        };
        let corner = |bw: f32, bh: f32, margin: f32| -> Rect {
            let left = matches!(s.corner, Corner::TopLeft | Corner::BottomLeft);
            let top = matches!(s.corner, Corner::TopLeft | Corner::TopRight);
            (if left { margin } else { w - margin - bw }, if top { margin } else { h - margin - bh }, bw, bh)
        };
        let d = (s.size.clamp(0.05, 0.6) * h).max(1.0);
        let bubble = corner(d, d, s.margin.clamp(0.0, 0.3) * h);
        let bubble_radius = bubble_radius.clamp(0.0, 0.5);
        let (camera, radius, camera_opacity, screen) = match self.kind {
            LayoutKind::Screen => (bubble, bubble_radius, 0.0, None),
            LayoutKind::Bubble => (bubble, bubble_radius, 1.0, None),
            LayoutKind::SideBySide => {
                let g = s.gap.clamp(0.0, 0.2) * h;
                let inner = (w - 3.0 * g).max(2.0);
                let sw = inner * s.split.clamp(0.2, 0.85);
                let cw = inner - sw;
                let (sx, cx) = if s.camera_left { (2.0 * g + cw, g) } else { (g, 2.0 * g + sw) };
                let screen = fit(aspect, (sx, g, sw, h - 2.0 * g));
                // the camera as tall as the screen, beside it
                ((cx, screen.1, cw, screen.3), 0.06, 1.0, Some(screen))
            }
            LayoutKind::Camera => ((0.0, 0.0, w, h), 0.0, 1.0, None),
            LayoutKind::Cutout => {
                let ch = h * (s.size.clamp(0.05, 0.6) * 2.6).clamp(0.3, 0.9);
                let cw = ch * 0.75;
                let left = matches!(s.corner, Corner::TopLeft | Corner::BottomLeft);
                let m = s.margin.clamp(0.0, 0.3) * h;
                ((if left { m } else { w - m - cw }, h - ch, cw, ch), 0.0, 1.0, None)
            }
        };
        let boxed = if screen.is_some() { 1.0 } else { 0.0 };
        Arranged { camera, radius, camera_opacity, screen, boxed }
    }

    /// How far into its glide in it is at `t` (timeline ms), eased: 1 once it's arrived.
    pub fn arrived(&self, t: u64) -> f32 {
        if self.move_ms == 0 || t >= self.start_ms + self.move_ms {
            return 1.0;
        }
        let k = (t.saturating_sub(self.start_ms) as f32 / self.move_ms as f32).clamp(0.0, 1.0);
        match self.ease {
            // a small overshoot that settles
            1 => {
                let (c1, c3) = (1.2_f32, 2.2_f32);
                1.0 + c3 * (k - 1.0).powi(3) + c1 * (k - 1.0).powi(2)
            }
            _ => k * k * (3.0 - 2.0 * k),
        }
    }
}

/// `a` at 0 to `b` at 1 (`screen` boxes: `None` is `own`, the screen where its clip puts it).
pub fn mix_arranged(a: &Arranged, b: &Arranged, k: f32, own: Rect) -> Arranged {
    let r =
        |p: Rect, q: Rect| (p.0 + (q.0 - p.0) * k, p.1 + (q.1 - p.1) * k, p.2 + (q.2 - p.2) * k, p.3 + (q.3 - p.3) * k);
    let screen = match (a.screen, b.screen) {
        (None, None) => None,
        (p, q) => Some(r(p.unwrap_or(own), q.unwrap_or(own))),
    };
    Arranged {
        camera: r(a.camera, b.camera),
        radius: a.radius + (b.radius - a.radius) * k.clamp(0.0, 1.0),
        camera_opacity: (a.camera_opacity + (b.camera_opacity - a.camera_opacity) * k).clamp(0.0, 1.0),
        screen,
        boxed: a.boxed + (b.boxed - a.boxed) * k.clamp(0.0, 1.0),
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Edit {
    pub version: u32,
    /// The kept stretches, in order. Empty: the whole source.
    #[serde(default)]
    pub clips: Vec<Clip>,
    #[serde(default)]
    pub zooms: Vec<Zoom>,
    #[serde(default)]
    pub masks: Vec<Mask>,
    #[serde(default)]
    pub pointer: Pointer,
    #[serde(default)]
    pub look: Look,
    #[serde(default)]
    pub zoom_feel: ZoomFeel,
    /// Older takes' picture behind the screen (its file's path): read into [`Edit::backdrop`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub picture: Option<String>,
    /// What's behind the screen: a colour, a gradient or a picture, as a canvas's background is
    /// (one model and one set of gradients for both); `None`: nothing (what's under the take
    /// shows, else black).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backdrop: Option<crate::sequence::Background>,
    /// The keys pressed, drawn over the screen (docs/plans/keycaps.md), and the stretches of the
    /// take (source ms) where none are shown.
    #[serde(default)]
    pub keys: lightair_model::Keycaps,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keys_hidden: Vec<(u64, u64)>,
    /// The stretches of the take (source ms) where the pointer, its clicks and click sounds are
    /// hidden (the pointer is still followed by zooms).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pointer_hidden: Vec<(u64, u64)>,
    /// A sound at each click, mixed from the take's click log when it plays or exports.
    #[serde(default)]
    pub click_sound: lightair_model::ClickSound,
    /// The result's size (width, height).
    pub size: (u32, u32),
}

impl Edit {
    /// A new edit of a source `duration_ms` long: all of it, at 1080p, automatic zooms to come.
    pub fn new(duration_ms: u64) -> Edit {
        Edit {
            version: 1,
            clips: vec![Clip { start_ms: 0, end_ms: duration_ms, speed: 1.0 }],
            zooms: Vec::new(),
            masks: Vec::new(),
            pointer: Pointer::default(),
            look: Look::default(),
            zoom_feel: ZoomFeel::default(),
            picture: None,
            backdrop: None,
            keys: Default::default(),
            keys_hidden: Vec::new(),
            pointer_hidden: Vec::new(),
            click_sound: Default::default(),
            size: (1920, 1080),
        }
    }

    /// What's behind the screen: its backdrop, or an older take's picture or numbered backdrop.
    pub fn backdrop_now(&self) -> Option<crate::sequence::Background> {
        if let Some(b) = &self.backdrop {
            return Some(b.clone());
        }
        if let Some(p) = &self.picture {
            return Some(crate::sequence::Background::Picture { path: p.clone() });
        }
        crate::sequence::Background::of_screen_backdrop(self.look.backdrop)
    }

    /// The backdrop set (the older fields cleared, so they never come back).
    pub fn set_backdrop(&mut self, backdrop: Option<crate::sequence::Background>) {
        self.backdrop = backdrop;
        self.picture = None;
        self.look.backdrop = -1;
    }

    pub fn load(path: &std::path::Path) -> std::io::Result<Edit> {
        let bytes = std::fs::read(path)?;
        serde_json::from_slice(&bytes).map_err(std::io::Error::other)
    }

    pub fn save(&self, path: &std::path::Path) -> std::io::Result<()> {
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?)?;
        std::fs::rename(tmp, path)
    }

    /// Cuts the source at `at_ms` (source time): the clip there becomes two.
    pub fn split(&mut self, at_ms: u64) {
        if let Some(i) = self.clips.iter().position(|c| c.start_ms < at_ms && at_ms < c.end_ms) {
            let c = self.clips[i];
            self.clips[i].end_ms = at_ms;
            self.clips.insert(i + 1, Clip { start_ms: at_ms, ..c });
        }
    }

    /// Removes the clip holding `at_ms` (source time).
    pub fn remove_clip_at(&mut self, at_ms: u64) {
        self.clips.retain(|c| !(c.start_ms <= at_ms && at_ms < c.end_ms));
    }
}
