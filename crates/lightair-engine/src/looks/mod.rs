//! The camera looks, the same as the desktop's, drawn by the live engine, so a project
//! looks the same on both: lightair-render's [`lightair_render::looks`] (one implementation for
//! Live and the Editor), and what the Looks screen says of them here. The host runs the models and
//! pushes raw faces and the multiclass mask (`feeds::FacePush`, `feeds::Segmentation`).

pub use lightair_render::looks::*;

// ------------------------------------------------------------------- the Looks screen's status

/// What the looks see of a camera's face.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaceState {
    /// A face look draws the camera but no face analysis has come from the host yet.
    Warming,
    Found,
    /// Analysed, and no face in the picture now.
    None,
    /// No face look is drawing this camera (or it isn't on the program).
    Stopped,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FaceStatus {
    pub state: FaceState,
    /// x, y, w, h, 0–1 of the camera's picture as drawn, while a face is found.
    pub face_box: Option<[f32; 4]>,
    /// The phone is hot enough for the governor to lighten costly effects (its step 3).
    pub lighter: bool,
}

/// The governor's step from which costly effects are lightened (step 3, Serious).
pub const LIGHTER_STEP: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Support {
    Ok,
    TooSlow,
}

/// Which looks a phone can draw now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LookSupport {
    pub skin: Support,
    pub shape: Support,
    pub makeup: Support,
    pub light: Support,
    pub grade: Support,
}

impl LookSupport {
    /// By the phone's class and the governor's step. The mesh-driven parts (Shape's warp,
    /// Makeup's paint) need the face mesh drawn every frame, too much for a class C phone;
    /// from the governor's step 3 (Serious) every face part is too slow, and Light and the
    /// Colour grade (one pass each) stay.
    pub fn of(class: crate::device::Class, governor_step: u32) -> LookSupport {
        use Support::*;
        let hot = governor_step >= LIGHTER_STEP;
        let small = class == crate::device::Class::C;
        let face = if hot { TooSlow } else { Ok };
        let mesh = if hot || small { TooSlow } else { Ok };
        LookSupport { skin: face, shape: mesh, makeup: mesh, light: Ok, grade: Ok }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::Class;

    /// The Looks screen offers what the phone can draw: a hot phone none of the face parts, a
    /// small one not the mesh-driven parts; Light and the Colour grade always.
    #[test]
    fn looks_a_phone_cant_keep_up_with_are_too_slow() {
        let cool = LookSupport::of(Class::A, 0);
        assert!([cool.skin, cool.shape, cool.makeup, cool.light, cool.grade].iter().all(|s| *s == Support::Ok));
        let small = LookSupport::of(Class::C, 0);
        assert_eq!((small.skin, small.shape, small.makeup), (Support::Ok, Support::TooSlow, Support::TooSlow));
        let hot = LookSupport::of(Class::A, LIGHTER_STEP);
        assert_eq!((hot.skin, hot.shape, hot.makeup), (Support::TooSlow, Support::TooSlow, Support::TooSlow));
        assert_eq!((hot.light, hot.grade), (Support::Ok, Support::Ok), "one pass each: they stay");
    }
}
