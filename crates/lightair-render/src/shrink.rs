//! Cameras that shrink while a screen is zoomed in: how far, and towards where. One rule for the
//! live picture and for a take played back.
//!
//! A camera goes with the zoom's own movement: untouched while the screen is out, at its smallest
//! once the zoom is all the way in. It's scaled about a corner of the canvas, the one its middle is
//! nearest, so it keeps its place there.

use lightair_model::Layout;

/// How far in a zoom is, 0 (out) to 1 (all the way): `scale` now of the `full` it goes to.
pub fn progress(scale: f32, full: f32) -> f32 {
    // (nearer to out than this, the zoom draws nothing either)
    if scale <= 1.001 || full <= 1.001 { 0.0 } else { ((scale - 1.0) / (full - 1.0)).clamp(0.0, 1.0) }
}

/// A camera's size, a share of its own, with the zoom `progress` in and `to` its smallest.
pub fn factor(progress: f32, to: f32) -> f32 {
    1.0 - (1.0 - to.clamp(0.05, 1.0)) * progress.clamp(0.0, 1.0)
}

/// The corner of `area` (the canvas, or the picture of a scene shown inside another) that
/// `middle` is nearest, each way 0 or 1.
pub fn corner(area: &Layout, middle: (f32, f32)) -> (f32, f32) {
    let (dx, dy) = (middle.0 - area.x - area.width / 2.0, middle.1 - area.y - area.height / 2.0);
    let (s, c) = (-area.rotation.to_radians()).sin_cos();
    let end = |v: f32| if v < 0.0 { 0.0 } else { 1.0 };
    (end(dx * c - dy * s), end(dx * s + dy * c))
}

/// Where `corner` of `area` is (canvas pixels).
pub fn corner_at(area: &Layout, corner: (f32, f32)) -> (f32, f32) {
    let (dx, dy) = ((corner.0 - 0.5) * area.width, (corner.1 - 0.5) * area.height);
    let (s, c) = area.rotation.to_radians().sin_cos();
    (area.x + area.width / 2.0 + dx * c - dy * s, area.y + area.height / 2.0 + dx * s + dy * c)
}

/// Something drawn smaller than it's placed: scaled by `by` about a point of the canvas (pixels).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Shrunk {
    pub about: (f32, f32),
    pub by: f32,
}

impl Shrunk {
    /// Where `at` (canvas pixels) goes.
    pub fn point(&self, at: (f32, f32)) -> (f32, f32) {
        (self.about.0 + (at.0 - self.about.0) * self.by, self.about.1 + (at.1 - self.about.1) * self.by)
    }

    /// `layout` (in canvas terms) where it's drawn.
    pub fn layout(&self, layout: &Layout) -> Layout {
        let (x, y) = self.point((layout.x, layout.y));
        Layout { x, y, width: layout.width * self.by, height: layout.height * self.by, ..*layout }
    }
}
