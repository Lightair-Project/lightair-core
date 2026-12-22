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
/// around `focus`; easing in and out is the zoom engine's. On a take's screen it moves only the
/// picture inside its box ([`crate::screen_zoom`]); on a canvas's zoom track, everything.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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
    /// On a take's screen: how it was live, when it's one the screen did then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live: Option<LiveZoom>,
    /// It plays just as it was live (its recorded movement), not by its own numbers.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub as_live: bool,
    /// On a take's screen: how it moves, 0 focused (quick) .. 1 smooth (`None`: as the screen's look
    /// says).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub motion: Option<f32>,
    /// On the canvas: the cameras (their media) that stay put while it's in, and get smaller.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stay: Vec<lightair_model::Id>,
    /// How small those get with it all the way in (a share of their size).
    #[serde(default = "stay_to", skip_serializing_if = "is_stay_to")]
    pub stay_to: f32,
    /// On the canvas: how it moves and blurs, when that isn't the usual.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feel: Option<CanvasFeel>,
}

fn stay_to() -> f32 {
    0.65
}

fn is_stay_to(v: &f32) -> bool {
    *v == stay_to()
}

/// How a zoom on a take's screen was live (the medium's time): when it went in, when it began to
/// go out, when it was out, how far in, and where it looked.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LiveZoom {
    pub start_ms: u64,
    pub end_ms: u64,
    pub to_ms: u64,
    pub scale: f32,
    pub focus: Focus,
}

/// How a zoom of the whole canvas moves: its pace (1 the usual; 0.4 slower .. 2.5 faster), whether it
/// overshoots a little and settles, or cuts straight over; and its motion blur, with how long the
/// shutter is open (degrees of a frame).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CanvasFeel {
    pub speed: f32,
    pub springy: bool,
    pub instant: bool,
    pub motion_blur: bool,
    pub shutter: f32,
}

impl Default for CanvasFeel {
    fn default() -> Self {
        CanvasFeel { speed: 1.0, springy: false, instant: false, motion_blur: true, shutter: 180.0 }
    }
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
        Zoom {
            start_ms,
            end_ms,
            scale,
            focus,
            auto: false,
            loupe: None,
            live: None,
            as_live: false,
            motion: None,
            stay: Vec::new(),
            stay_to: stay_to(),
            feel: None,
        }
    }

    /// One a take's screen did live, playing as it was.
    pub fn as_live(live: LiveZoom) -> Zoom {
        Zoom {
            auto: true,
            live: Some(live),
            as_live: true,
            ..Zoom::new(live.start_ms, live.end_ms, live.scale, live.focus)
        }
    }

    /// Changed by the person: it's theirs from here on, and moves by its own numbers.
    pub fn edited(&mut self) {
        self.auto = false;
        self.as_live = false;
    }

    /// Back to how it was live, when it was one.
    pub fn back_to_live(&mut self) {
        if let Some(live) = self.live {
            *self = Zoom::as_live(live);
        }
    }

    /// How it moves over the canvas.
    pub fn canvas_feel(&self) -> CanvasFeel {
        self.feel.unwrap_or_default()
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
    /// How long it has to have been still to fade (s; 0: the usual, two).
    #[serde(default)]
    pub idle_s: f32,
    /// Turned a little by its speed as it moves.
    #[serde(default = "yes")]
    pub tilt: bool,
}

impl Default for Pointer {
    fn default() -> Self {
        Pointer {
            style: 0,
            size: 1.5,
            smoothing: 0.5,
            hidden: false,
            clicks: 2,
            idle_hide: false,
            hide_typing: false,
            idle_s: 0.0,
            tilt: true,
        }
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
/// recording scenes have (`lightair_model::screen_layouts`), the camera standing in a corner, the
/// layouts made for several cameras (docs/plans/camera-layouts-track.md, multi-camera), and one
/// of the project's own ([`CustomLayout`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LayoutKind {
    /// The screen alone (the cameras hidden).
    Screen,
    /// A camera in a bubble in a corner, over the screen.
    Bubble,
    /// The screen and a camera side by side.
    SideBySide,
    /// A camera across the whole frame.
    Camera,
    /// A camera standing in a corner, its background keyed out (its clip's key).
    Cutout,
    /// Two cameras in bubbles, one in each bottom corner, over the screen.
    TwoBubbles,
    /// Two cameras side by side, no screen.
    Duo,
    /// The screen large, two cameras stacked beside it.
    DuoScreen,
    /// A camera across the frame, another in a bubble over it.
    Pip,
    /// Three or four cameras in a grid (three: the screen in the fourth cell).
    Grid,
    /// Every camera in one line.
    Row,
    /// One of the project's own layouts ([`CamLayout::custom`]).
    Yours,
}

impl LayoutKind {
    pub const ALL: [LayoutKind; 12] = [
        LayoutKind::Screen,
        LayoutKind::Bubble,
        LayoutKind::TwoBubbles,
        LayoutKind::SideBySide,
        LayoutKind::Duo,
        LayoutKind::DuoScreen,
        LayoutKind::Camera,
        LayoutKind::Pip,
        LayoutKind::Grid,
        LayoutKind::Row,
        LayoutKind::Cutout,
        LayoutKind::Yours,
    ];

    pub fn name(self) -> &'static str {
        match self {
            LayoutKind::Screen => "Screen",
            LayoutKind::Bubble => "Bubble",
            LayoutKind::SideBySide => "Side by side",
            LayoutKind::Camera => "Camera",
            LayoutKind::Cutout => "Cutout",
            LayoutKind::TwoBubbles => "Two bubbles",
            LayoutKind::Duo => "Duo",
            LayoutKind::DuoScreen => "Duo + screen",
            LayoutKind::Pip => "Picture in picture",
            LayoutKind::Grid => "Grid",
            LayoutKind::Row => "Row",
            LayoutKind::Yours => "Yours",
        }
    }

    /// How many cameras it needs before it's offered.
    pub fn needs(self) -> usize {
        match self {
            LayoutKind::Screen | LayoutKind::Yours => 0,
            LayoutKind::Bubble | LayoutKind::SideBySide | LayoutKind::Camera | LayoutKind::Cutout => 1,
            LayoutKind::TwoBubbles | LayoutKind::Duo | LayoutKind::DuoScreen | LayoutKind::Pip | LayoutKind::Row => 2,
            LayoutKind::Grid => 3,
        }
    }

    /// Its places for cameras, by name, with `cameras` cameras in the canvas (a custom layout's
    /// are its own: [`CustomLayout::places`]).
    pub fn places(self, cameras: usize) -> Vec<String> {
        let named = |n: &[&str]| n.iter().map(|s| s.to_string()).collect();
        match self {
            LayoutKind::Screen | LayoutKind::Yours => Vec::new(),
            LayoutKind::Bubble => named(&["Bubble"]),
            LayoutKind::SideBySide => named(&["Beside"]),
            LayoutKind::Camera => named(&["Full"]),
            LayoutKind::Cutout => named(&["Corner"]),
            LayoutKind::TwoBubbles | LayoutKind::Duo => named(&["Left", "Right"]),
            LayoutKind::DuoScreen => named(&["Top", "Bottom"]),
            LayoutKind::Pip => named(&["Full", "Bubble"]),
            LayoutKind::Grid => (1..=cameras.clamp(3, 4)).map(|i| i.to_string()).collect(),
            LayoutKind::Row => (1..=cameras.max(2)).map(|i| i.to_string()).collect(),
        }
    }
}

/// A camera's letter: A for the first, B for the second…
pub fn camera_letter(i: usize) -> char {
    (b'A' + (i.min(25)) as u8) as char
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

/// How a layout places the cameras and the screen. Fractions are of the frame's height.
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
        CamStyle { corner: Corner::BottomRight, size: 0.22, margin: 0.04, camera_left: false, split: 0.62, gap: 0.03 }
    }
}

/// Follow the speaker on a stretch: its first place shows whoever is talking, worked out from
/// each camera's own sound track ([`crate::speaker::follow`]), as cuts made when it's turned on.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Follow {
    /// Each camera's sound track (by camera, A first): the track whose level says it talks.
    #[serde(default)]
    pub mics: Vec<lightair_model::Id>,
    /// Who's on from when (timeline ms, camera), in order; before the first, the first.
    #[serde(default)]
    pub cuts: Vec<(u64, u8)>,
}

impl Follow {
    /// The camera talking at `t`.
    pub fn at(&self, t: u64) -> Option<u8> {
        let i = self.cuts.partition_point(|c| c.0 <= t);
        self.cuts.get(i.saturating_sub(1)).map(|c| c.1)
    }
}

/// One stretch of the layouts track (timeline time): from `start_ms` to `end_ms` the canvas's
/// cameras and screen are arranged as `kind`. Arriving from a stretch that ends where it starts,
/// they glide from that arrangement over `move_ms`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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
    /// Which camera each place shows (A is 0); places past its end show the cameras in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cams: Vec<u8>,
    /// Its first place follows whoever talks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub follow: Option<Follow>,
    /// [`LayoutKind::Yours`]: which of the project's layouts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom: Option<lightair_model::Id>,
}

fn move_in() -> u64 {
    400
}

/// A box on the frame (x, y, w, h), in the frame's pixels.
pub type Rect = (f32, f32, f32, f32);

/// One camera's place on the frame: its box (its picture covers it, cut to its shape), its
/// corners' radius (a fraction of the box's short side: 0.5 a circle on a square), how much it
/// shows, and a border (colour, width in px).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Slot {
    pub rect: Rect,
    pub radius: f32,
    pub opacity: f32,
    pub border: Option<(u32, f32)>,
}

/// Where a layout puts the cameras and the screen on a frame.
#[derive(Debug, Clone, PartialEq)]
pub struct Arranged {
    /// By camera (A first): where each is; a camera the layout doesn't show is in its `rest`
    /// box, unseen.
    pub cameras: Vec<Slot>,
    /// The screen's box (its picture fitted inside, keeping its shape); `None`: where its clip
    /// puts it.
    pub screen: Option<Rect>,
    /// How far the screen is in a box of its own (0..1): a take's screen is then cut to its
    /// card (the backdrop around it left out).
    pub boxed: f32,
    /// How much of the screen shows (0: a layout of cameras alone, the screen faded out).
    pub screen_shown: f32,
}

impl Arranged {
    /// Camera `i`'s place (unseen, in a corner, when there's none).
    pub fn camera(&self, i: usize) -> Slot {
        self.cameras.get(i).copied().unwrap_or(Slot {
            rect: (0.0, 0.0, 1.0, 1.0),
            radius: 0.5,
            opacity: 0.0,
            border: None,
        })
    }
}

/// A slot of a layout of your own: what it shows and where (fractions of the frame).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CustomSlot {
    pub shows: SlotShows,
    /// x, y, width, height as fractions of the frame.
    pub rect: (f32, f32, f32, f32),
    #[serde(default)]
    pub shape: SlotShape,
    /// A border (colour 0xRRGGBB, width as a fraction of the frame's height).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub border: Option<(u32, f32)>,
    /// 0 none, 1 soft, 2 strong.
    #[serde(default)]
    pub shadow: u8,
    /// The picture fitted inside the slot (true) or covering it (false).
    #[serde(default)]
    pub fit: bool,
}

/// What a slot of your own layout shows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SlotShows {
    Screen,
    /// Camera A is 0.
    Camera(u8),
    /// Whoever Follow the speaker picks (else camera A).
    Speaker,
    /// A picture file.
    Picture(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SlotShape {
    Square,
    #[default]
    Rounded,
    Circle,
}

/// A layout of your own, made in the Layout maker: its slots for each shape of frame it has
/// been set out for ("16:9", "9:16", "1:1"); a frame of another shape uses the nearest.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CustomLayout {
    pub id: lightair_model::Id,
    pub name: String,
    pub ratios: Vec<(String, Vec<CustomSlot>)>,
}

impl CustomLayout {
    /// The slots for a frame of `aspect` (w/h): the set out for the nearest shape.
    pub fn slots(&self, aspect: f32) -> &[CustomSlot] {
        let ratio = |r: &str| {
            let mut p = r.split(':').filter_map(|n| n.trim().parse::<f32>().ok());
            match (p.next(), p.next()) {
                (Some(a), Some(b)) if b > 0.0 => a / b,
                _ => 16.0 / 9.0,
            }
        };
        self.ratios
            .iter()
            .min_by(|a, b| (ratio(&a.0).ln() - aspect.ln()).abs().total_cmp(&(ratio(&b.0).ln() - aspect.ln()).abs()))
            .map_or(&[][..], |r| &r.1[..])
    }

    /// Its places for cameras (its Camera and Speaker slots), by name.
    pub fn places(&self, aspect: f32) -> Vec<String> {
        self.slots(aspect)
            .iter()
            .filter_map(|s| match &s.shows {
                SlotShows::Camera(i) => Some(format!("Camera {}", camera_letter(*i as usize))),
                SlotShows::Speaker => Some("Speaker".to_string()),
                _ => None,
            })
            .collect()
    }
}

impl CamLayout {
    /// A new stretch of `kind` with the default style and move.
    pub fn new(start_ms: u64, end_ms: u64, kind: LayoutKind) -> CamLayout {
        CamLayout {
            start_ms,
            end_ms,
            kind,
            style: CamStyle::default(),
            move_ms: move_in(),
            ease: 0,
            cams: Vec::new(),
            follow: None,
            custom: None,
        }
    }

    /// Which camera each place shows at `t`, with `cameras` cameras and `places` places: the
    /// chosen ones (one camera in one place only), the first place the speaker's when it
    /// follows, the rest in order.
    pub fn assignment(&self, t: u64, cameras: usize, places: usize) -> Vec<usize> {
        let mut out: Vec<usize> = Vec::with_capacity(places);
        let speaker = self.follow.as_ref().and_then(|f| f.at(t)).map(|c| c as usize).filter(|c| *c < cameras);
        for p in 0..places {
            let want = if p == 0 && speaker.is_some() { speaker } else { self.cams.get(p).map(|c| *c as usize) };
            let pick =
                want.filter(|c| *c < cameras && !out.contains(c)).or_else(|| (0..cameras).find(|c| !out.contains(c)));
            match pick {
                Some(c) => out.push(c),
                None => break,
            }
        }
        out
    }

    /// Where it puts the cameras and the screen on a `frame` (w, h) for a screen of `aspect`
    /// (w/h), with one camera, a bubble round.
    pub fn arrange(&self, frame: (f32, f32), aspect: f32) -> Arranged {
        self.arrange_at(frame, aspect, 0.5, 1, self.start_ms, None)
    }

    /// Where it puts `cameras` cameras and the screen on a `frame` (w, h) at `t` (whoever's
    /// talking when it follows), for a screen of `aspect` (w/h); a bubble's corners
    /// `bubble_radius` (a fraction of its side: 0.5 a circle); `custom`: the layout of your own
    /// it names.
    pub fn arrange_at(
        &self,
        frame: (f32, f32),
        aspect: f32,
        bubble_radius: f32,
        cameras: usize,
        t: u64,
        custom: Option<&CustomLayout>,
    ) -> Arranged {
        let (w, h) = frame;
        let s = &self.style;
        let fit = |aspect: f32, (x, y, bw, bh): Rect| -> Rect {
            let (fw, fh) = if bw / bh.max(1e-3) > aspect { (bh * aspect, bh) } else { (bw, bw / aspect.max(1e-3)) };
            (x + (bw - fw) / 2.0, y + (bh - fh) / 2.0, fw, fh)
        };
        let in_corner = |corner: Corner, bw: f32, bh: f32, margin: f32| -> Rect {
            let left = matches!(corner, Corner::TopLeft | Corner::BottomLeft);
            let top = matches!(corner, Corner::TopLeft | Corner::TopRight);
            (if left { margin } else { w - margin - bw }, if top { margin } else { h - margin - bh }, bw, bh)
        };
        let mirror = |c: Corner| match c {
            Corner::TopLeft => Corner::TopRight,
            Corner::TopRight => Corner::TopLeft,
            Corner::BottomLeft => Corner::BottomRight,
            Corner::BottomRight => Corner::BottomLeft,
        };
        let d = (s.size.clamp(0.05, 0.6) * h).max(1.0);
        let m = s.margin.clamp(0.0, 0.3) * h;
        let g = s.gap.clamp(0.0, 0.2) * h;
        let br = bubble_radius.clamp(0.0, 0.5);
        let bubble = in_corner(s.corner, d, d, m);
        let slot = |rect: Rect, radius: f32| Slot { rect, radius, opacity: 1.0, border: None };
        // the places (in order) and the screen
        let (places, screen): (Vec<Slot>, Option<Rect>) = match self.kind {
            LayoutKind::Screen => (Vec::new(), None),
            LayoutKind::Bubble => (vec![slot(bubble, br)], None),
            LayoutKind::SideBySide => {
                let inner = (w - 3.0 * g).max(2.0);
                let sw = inner * s.split.clamp(0.2, 0.85);
                let cw = inner - sw;
                let (sx, cx) = if s.camera_left { (2.0 * g + cw, g) } else { (g, 2.0 * g + sw) };
                let screen = fit(aspect, (sx, g, sw, h - 2.0 * g));
                (vec![slot((cx, screen.1, cw, screen.3), 0.06)], Some(screen))
            }
            LayoutKind::Camera => (vec![slot((0.0, 0.0, w, h), 0.0)], None),
            LayoutKind::Cutout => {
                let ch = h * (s.size.clamp(0.05, 0.6) * 2.6).clamp(0.3, 0.9);
                let cw = ch * 0.75;
                let left = matches!(s.corner, Corner::TopLeft | Corner::BottomLeft);
                (vec![slot((if left { m } else { w - m - cw }, h - ch, cw, ch), 0.0)], None)
            }
            LayoutKind::TwoBubbles => {
                let c = if matches!(s.corner, Corner::TopLeft | Corner::TopRight) {
                    Corner::TopLeft
                } else {
                    Corner::BottomLeft
                };
                (vec![slot(in_corner(c, d, d, m), br), slot(in_corner(mirror(c), d, d, m), br)], None)
            }
            LayoutKind::Duo => {
                let cw = (w - 3.0 * g) / 2.0;
                (vec![slot((g, g, cw, h - 2.0 * g), 0.04), slot((2.0 * g + cw, g, cw, h - 2.0 * g), 0.04)], None)
            }
            LayoutKind::DuoScreen => {
                let inner = (w - 3.0 * g).max(2.0);
                let sw = inner * s.split.clamp(0.2, 0.85);
                let cw = inner - sw;
                let (sx, cx) = if s.camera_left { (2.0 * g + cw, g) } else { (g, 2.0 * g + sw) };
                let screen = fit(aspect, (sx, g, sw, h - 2.0 * g));
                let ch = (h - 3.0 * g) / 2.0;
                (vec![slot((cx, g, cw, ch), 0.06), slot((cx, 2.0 * g + ch, cw, ch), 0.06)], Some(screen))
            }
            LayoutKind::Pip => {
                let bw = d * 16.0 / 9.0;
                (vec![slot((0.0, 0.0, w, h), 0.0), slot(in_corner(s.corner, bw, d, m), 0.12)], None)
            }
            LayoutKind::Grid => {
                let (cw, ch) = ((w - 3.0 * g) / 2.0, (h - 3.0 * g) / 2.0);
                let cell = |i: usize| (g + (i % 2) as f32 * (cw + g), g + (i / 2) as f32 * (ch + g), cw, ch);
                let n = cameras.clamp(3, 4);
                let places = (0..n).map(|i| slot(cell(i), 0.04)).collect();
                // three cameras: the screen in the fourth cell
                (places, (n == 3).then(|| fit(aspect, cell(3))))
            }
            LayoutKind::Row => {
                let n = cameras.max(1);
                let tw = (w - (n as f32 + 1.0) * g) / n as f32;
                let th = (tw * 1.3).min(h - 2.0 * g);
                let y = (h - th) / 2.0;
                ((0..n).map(|i| slot((g + i as f32 * (tw + g), y, tw, th), 0.06)).collect(), None)
            }
            LayoutKind::Yours => {
                let Some(c) = custom else { return self.rest(frame, cameras, bubble, br) };
                let mut places = Vec::new();
                let mut screen = None;
                for sl in c.slots(w / h.max(1.0)) {
                    let r = (sl.rect.0 * w, sl.rect.1 * h, sl.rect.2 * w, sl.rect.3 * h);
                    match sl.shows {
                        SlotShows::Screen => screen = Some(if sl.fit { fit(aspect, r) } else { r }),
                        SlotShows::Camera(_) | SlotShows::Speaker => {
                            let radius = match sl.shape {
                                SlotShape::Square => 0.0,
                                SlotShape::Rounded => 0.12,
                                SlotShape::Circle => 0.5,
                            };
                            let border = sl.border.map(|(rgb, f)| (rgb, f * h));
                            places.push(Slot { rect: r, radius, opacity: 1.0, border });
                        }
                        SlotShows::Picture(_) => {}
                    }
                }
                (places, screen)
            }
        };
        // a layout of your own: its Camera slots ask for their camera, its Speaker slot follows
        let assignment = match (self.kind, custom) {
            (LayoutKind::Yours, Some(c)) => {
                let mut taken: Vec<usize> = Vec::new();
                let speaker = self.follow.as_ref().and_then(|f| f.at(t)).map(|c| c as usize);
                let wanted: Vec<Option<usize>> = c
                    .slots(w / h.max(1.0))
                    .iter()
                    .filter_map(|sl| match sl.shows {
                        SlotShows::Camera(i) => Some(Some(i as usize)),
                        SlotShows::Speaker => Some(speaker.or(Some(0))),
                        _ => None,
                    })
                    .collect();
                wanted
                    .into_iter()
                    .filter_map(|want| {
                        let pick = want
                            .filter(|c| *c < cameras && !taken.contains(c))
                            .or_else(|| (0..cameras).find(|c| !taken.contains(c)))?;
                        taken.push(pick);
                        Some(pick)
                    })
                    .collect()
            }
            _ => self.assignment(t, cameras, places.len()),
        };
        let mut arr = self.rest(frame, cameras, bubble, br);
        for (p, cam) in assignment.into_iter().enumerate() {
            if let (Some(slot), Some(c)) = (places.get(p), arr.cameras.get_mut(cam)) {
                *c = *slot;
            }
        }
        arr.boxed = if screen.is_some() { 1.0 } else { 0.0 };
        arr.screen = screen;
        // cameras alone: the screen fades out behind them
        let alone = match self.kind {
            LayoutKind::Duo | LayoutKind::Row => true,
            LayoutKind::Grid => cameras >= 4,
            LayoutKind::Yours => {
                custom.is_some_and(|c| !c.slots(w / h.max(1.0)).iter().any(|s| s.shows == SlotShows::Screen))
            }
            _ => false,
        };
        arr.screen_shown = if alone { 0.0 } else { 1.0 };
        arr
    }

    /// Your own layout's slots at `t` with `cameras` cameras on a frame of `aspect` (w/h): each
    /// camera's slot (by camera, A first; none: not shown), as [`CamLayout::arrange_at`] assigns
    /// them, and its picture slots.
    pub fn yours_slots<'a>(
        &self,
        aspect: f32,
        cameras: usize,
        t: u64,
        custom: &'a CustomLayout,
    ) -> (Vec<Option<&'a CustomSlot>>, Vec<&'a CustomSlot>) {
        let speaker = self.follow.as_ref().and_then(|f| f.at(t)).map(|c| c as usize);
        let mut by_camera: Vec<Option<&CustomSlot>> = vec![None; cameras.max(1)];
        let mut taken: Vec<usize> = Vec::new();
        let mut pictures = Vec::new();
        for sl in custom.slots(aspect) {
            let want = match sl.shows {
                SlotShows::Camera(i) => Some(i as usize),
                SlotShows::Speaker => speaker.or(Some(0)),
                SlotShows::Picture(_) => {
                    pictures.push(sl);
                    continue;
                }
                SlotShows::Screen => continue,
            };
            let pick = want
                .filter(|c| *c < cameras && !taken.contains(c))
                .or_else(|| (0..cameras).find(|c| !taken.contains(c)));
            if let Some(c) = pick {
                taken.push(c);
                if let Some(b) = by_camera.get_mut(c) {
                    *b = Some(sl);
                }
            }
        }
        (by_camera, pictures)
    }

    /// Every camera unseen in the bubble's place (where one that isn't shown waits), the screen
    /// where its clip puts it.
    fn rest(&self, _frame: (f32, f32), cameras: usize, bubble: Rect, radius: f32) -> Arranged {
        Arranged {
            cameras: vec![Slot { rect: bubble, radius, opacity: 0.0, border: None }; cameras.max(1)],
            screen: None,
            boxed: 0.0,
            screen_shown: 1.0,
        }
    }

    /// How far into its glide in it is at `t` (timeline ms), eased: 1 once it's arrived.
    pub fn arrived(&self, t: u64) -> f32 {
        if self.move_ms == 0 || t >= self.start_ms + self.move_ms {
            return 1.0;
        }
        let k = (t.saturating_sub(self.start_ms) as f32 / self.move_ms as f32).clamp(0.0, 1.0);
        ease(k, self.ease)
    }
}

/// An eased 0..1: smooth (0), or a small overshoot that settles (1).
pub fn ease(k: f32, how: i64) -> f32 {
    match how {
        1 => {
            let (c1, c3) = (1.2_f32, 2.2_f32);
            1.0 + c3 * (k - 1.0).powi(3) + c1 * (k - 1.0).powi(2)
        }
        _ => k * k * (3.0 - 2.0 * k),
    }
}

/// `a` at 0 to `b` at 1 (`screen` boxes: `None` is `own`, the screen where its clip puts it). A
/// camera arriving where none was seen grows in its new place; one leaving fades where it was.
pub fn mix_arranged(a: &Arranged, b: &Arranged, k: f32, own: Rect) -> Arranged {
    let r =
        |p: Rect, q: Rect| (p.0 + (q.0 - p.0) * k, p.1 + (q.1 - p.1) * k, p.2 + (q.2 - p.2) * k, p.3 + (q.3 - p.3) * k);
    let kc = k.clamp(0.0, 1.0);
    let screen = match (a.screen, b.screen) {
        (None, None) => None,
        (p, q) => Some(r(p.unwrap_or(own), q.unwrap_or(own))),
    };
    let n = a.cameras.len().max(b.cameras.len());
    let cameras = (0..n)
        .map(|i| {
            let (p, q) = (a.camera(i), b.camera(i));
            // seen in only one: it stays in that place and fades in or out there
            let (from, to) = match (p.opacity > 0.001, q.opacity > 0.001) {
                (false, true) => (q.rect, q.rect),
                (true, false) => (p.rect, p.rect),
                _ => (p.rect, q.rect),
            };
            Slot {
                rect: r(from, to),
                radius: p.radius + (q.radius - p.radius) * kc,
                opacity: (p.opacity + (q.opacity - p.opacity) * kc).clamp(0.0, 1.0),
                border: if kc < 0.5 { p.border } else { q.border },
            }
        })
        .collect();
    Arranged {
        cameras,
        screen,
        boxed: a.boxed + (b.boxed - a.boxed) * kc,
        screen_shown: a.screen_shown + (b.screen_shown - a.screen_shown) * kc,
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
