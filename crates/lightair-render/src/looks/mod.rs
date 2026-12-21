//! The camera looks (beauty, makeup, face shape, light, the colour grade), one implementation for
//! Live (the engine draws them on a camera's feed, `lightair_engine::looks` re-exporting this) and
//! the Editor (a camera clip, from its recorded picture's study). The host runs the models and pushes raw faces and the multiclass mask
//! (`feeds::FacePush`, `feeds::Segmentation`); this module tracks and smooths them ([`face`],
//! [`masks`], [`pigment`]) and draws the looks' passes ([`render`]).
//!
//! The types here mirror the desktop's face tracker's.

pub mod face;
pub use crate::studio_grade as grade;
pub mod layout;
pub mod masks;
pub mod mesh;
pub mod pigment;
pub mod render;
pub mod study;

/// Most points one face can carry.
pub const MAX_POINTS: usize = 720;
/// Points in the MediaPipe face mesh.
pub const MESH_POINTS: usize = 468;

/// The face's regions, in the order their points are stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub enum Region {
    Contour,
    LeftEye,
    RightEye,
    LeftBrow,
    RightBrow,
    Nose,
    NoseCrest,
    Median,
    OuterLips,
    InnerLips,
    LeftPupil,
    RightPupil,
    Mesh,
}

pub const REGION_COUNT: usize = 13;

/// One face for the frame being drawn, smoothed,
/// region-ordered (632 points with the mesh), normalised 0–1 in the upright picture, y down.
#[derive(Debug, Clone, PartialEq)]
pub struct Face {
    /// A face was seen at some point.
    pub valid: bool,
    /// A face was found in the last 350 ms.
    pub present: bool,
    /// The analysed frame's time (host clock) these points belong to (or were interpolated to).
    pub pts_ns: i64,
    pub region_start: [usize; REGION_COUNT],
    pub region_count: [usize; REGION_COUNT],
    pub pts: Vec<[f32; 2]>,
    /// Mean cheek chroma (BT.601 full range, 0–1), when known.
    pub skin_cbcr: Option<[f32; 2]>,
}

impl Face {
    pub fn region(&self, r: Region) -> &[[f32; 2]] {
        let (s, n) = (self.region_start[r as usize], self.region_count[r as usize]);
        self.pts.get(s..s + n).unwrap_or(&[])
    }

    /// An eye's anchor point: eye 0 the subject's left (`Region::LeftEye`), 1 the right.
    pub fn eye_anchor(&self, eye: usize) -> [f32; 2] {
        let mesh = self.region(Region::Mesh);
        if mesh.len() >= MESH_POINTS {
            let (a, b) = if eye == 1 { (mesh[33], mesh[133]) } else { (mesh[263], mesh[362]) };
            return [(a[0] + b[0]) * 0.5, (a[1] + b[1]) * 0.5];
        }
        let pts = self.region(if eye == 1 { Region::RightEye } else { Region::LeftEye });
        if pts.is_empty() {
            return [0.0, 0.0];
        }
        let n = pts.len() as f32;
        let s = pts.iter().fold([0.0, 0.0], |a, p| [a[0] + p[0], a[1] + p[1]]);
        [s[0] / n, s[1] / n]
    }
}

/// The skin pigment basis in optical density,
/// melanin and hemoglobin unit directions and the inverse of [mel hem (1,1,1)/√3] (row-major;
/// row 0 gives melanin, row 1 hemoglobin). Physical priors until calibrated.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pigment {
    pub calibrated: bool,
    pub mel: [f32; 3],
    pub hem: [f32; 3],
    pub inv: [f32; 9],
}

/// A segmentation mask: RGBA bytes, its size, its serial.
pub type SegMask = (std::sync::Arc<Vec<u8>>, (u32, u32), u64);

/// The masks for the frame being drawn, temporally smoothed.
#[derive(Debug, Clone)]
pub struct Masks {
    /// RGBA 8-bit, R skin, G face skin, B hair, A person, whole picture upright; and its serial
    /// (changes when it's a new one, so it's uploaded only then).
    pub seg: Option<SegMask>,
}

/// The GPU the looks draw on: a device and its queue.
pub struct Gpu {
    device: wgpu::Device,
    queue: wgpu::Queue,
}

impl Gpu {
    /// On this device and queue.
    pub fn on(device: &wgpu::Device, queue: &wgpu::Queue) -> Gpu {
        Gpu { device: device.clone(), queue: queue.clone() }
    }

    /// On the shared GPU ([`crate::compose::shared_gpu`]).
    pub fn new() -> Result<Gpu, String> {
        let s = crate::compose::shared_gpu()?;
        Ok(Gpu { device: s.device, queue: s.queue })
    }

    pub fn device(&self) -> &wgpu::Device {
        &self.device
    }

    pub fn queue(&self) -> &wgpu::Queue {
        &self.queue
    }

    /// An RGBA picture of `size` as a texture.
    pub fn texture(&self, rgba: &[u8], size: (u32, u32)) -> wgpu::Texture {
        let t = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("picture"),
            size: wgpu::Extent3d { width: size.0, height: size.1, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        self.queue.write_texture(
            t.as_image_copy(),
            rgba,
            wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(size.0 * 4), rows_per_image: Some(size.1) },
            wgpu::Extent3d { width: size.0, height: size.1, depth_or_array_layers: 1 },
        );
        t
    }

    /// Waits for the GPU's work so far.
    pub fn wait(&self) {
        let _ = self.device.poll(wgpu::PollType::wait_indefinitely());
    }
}

/// The looks that follow a face (beauty, relight): a camera must be studied for them.
pub const FACE_LOOKS: [&str; 2] = ["studio.beauty", "studio.light"];

/// The looks on one layer of a frame (a clip of the Editor's): their settings and what they follow,
/// as Live's engine hands them to [`render::Looks::draw`].
pub struct LayerLooks {
    /// Whose looks (each has its own state in [`render::Looks`]).
    pub id: lightair_model::Id,
    pub settings: render::Settings,
    pub face: Option<Face>,
    pub weight: f32,
    pub masks: Masks,
    pub pigment: Pigment,
}

impl LayerLooks {
    /// The looks for frame `i` of a camera's `study`: its face smoothed and its masks filtered
    /// over the frames up to it, as Live's tracker does with what the host pushes.
    pub fn from_study(
        study: &study::Study,
        i: usize,
        id: lightair_model::Id,
        settings: render::Settings,
    ) -> LayerLooks {
        let period = (1e9 / study.fps()) as i64;
        let mut tracker = face::Tracker::new();
        let mut filter = masks::MaskFilter::new();
        for j in i.saturating_sub(2)..=i {
            let Some(f) = study.frame(j) else { continue };
            let ts = j as i64 * period;
            let push = crate::feeds::FacePush {
                pts_ns: ts,
                present: f.found,
                score: if f.found { 1.0 } else { 0.0 },
                points: f.points,
                size: f.size,
                serial: j as u64 + 1,
            };
            tracker.push(&push, None);
            if !f.seg.is_empty() {
                let seg =
                    crate::feeds::Segmentation { pts_ns: ts, rgba: f.seg, size: f.seg_size, serial: j as u64 + 1 };
                filter.push(&seg, None);
            }
        }
        let ts = i as i64 * period;
        let face = tracker.get_at(ts, ts);
        let weight = if face.present { 1.0 } else { 0.0 };
        LayerLooks {
            id,
            settings,
            face: face.valid.then_some(face),
            weight,
            masks: filter.masks(),
            pigment: pigment::prior(),
        }
    }
}
