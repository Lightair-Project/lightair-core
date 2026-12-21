//! What a camera's analysis gives the looks: its faces (`FacePush`), its multiclass segmentation
//! and its person mask, as Live's hosts push them (`lightair_engine::feeds`) and the Editor's
//! study of a recorded camera reads them.

/// MediaPipe's Face Landmarker points for one analysed frame, as the host pushed them: 478
/// (0–467 the mesh, 468–477 the irises), normalised 0–1 in the upright picture as drawn, y down,
/// raw (the engine smooths and snaps them, as the desktop's tracker does).
pub struct FacePush {
    /// The analysed frame's capture time, on the host clock.
    pub pts_ns: i64,
    pub present: bool,
    pub score: f32,
    pub points: Vec<[f32; 2]>,
    /// The analysis image's size in pixels (the smoothing's units come from it).
    pub size: (u32, u32),
    pub serial: u64,
}

/// `selfie_multiclass_256` for one analysed frame: RGBA, R body + face skin, G face skin, B hair,
/// A person, the whole picture upright, unsmoothed.
pub struct Segmentation {
    pub pts_ns: i64,
    pub rgba: Vec<u8>,
    pub size: (u32, u32),
    pub serial: u64,
}

/// Points in a face push (MediaPipe's Face Landmarker v2 with irises).
pub const FACE_POINTS: usize = 478;

/// A person mask: one byte a pixel (255 the person), as computed from the picture as pushed
/// (its orientation), turned and mirrored as that picture is.
pub struct Mask {
    pub bytes: Vec<u8>,
    pub size: (u32, u32),
    /// Quarter turns clockwise and mirroring, as the picture's (`push_yuv`'s); 0 and false for
    /// a pixel buffer drawn as it is.
    pub rotation: u32,
    pub mirrored: bool,
    pub serial: u64,
}

impl FacePush {
    /// The box around its points, 0–1 (the host pushes points as fractions of the picture).
    pub fn face_box(&self) -> Option<[f32; 4]> {
        if !self.present || self.points.is_empty() {
            return None;
        }
        let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for p in &self.points {
            x0 = x0.min(p[0]);
            y0 = y0.min(p[1]);
            x1 = x1.max(p[0]);
            y1 = y1.max(p[1]);
        }
        let (x0, y0) = (x0.clamp(0.0, 1.0), y0.clamp(0.0, 1.0));
        let (x1, y1) = (x1.clamp(0.0, 1.0), y1.clamp(0.0, 1.0));
        (x1 > x0 && y1 > y0).then_some([x0, y0, x1 - x0, y1 - y0])
    }
}
