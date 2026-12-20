//! Background blur, removal and replace on a camera: the desktop's
//! `studio.bg_blur`, `studio.bg_remove` and `studio.bg_replace` effects drawn on the phone.
//! The host segments the camera (Vision, MediaPipe) when the engine asks
//! (`la_studio_mask_wanted`) and pushes a person mask (`la_studio_push_mask`); the engine
//! composites camera, mask and what goes behind on its own GPU before the scene draws the layer,
//! so lightair-render needs no mask input. The effect's settings and its compositor are
//! lightair-render's ([`lightair_render::cam_background`]), shared with the Editor's take cameras.

use lightair_render::cam_background as shared;
pub use lightair_render::cam_background::{KINDS, Look, State, cover, edge, look};

use crate::feeds::Mask;
use crate::gpu::Gpu;

/// The compositor's pipelines, drawing into the engine's 8-bit textures.
pub struct Pipelines(shared::Pipelines);

impl Pipelines {
    pub fn new(device: &wgpu::Device) -> Pipelines {
        Pipelines(shared::Pipelines::new(device, wgpu::TextureFormat::Rgba8Unorm))
    }
}

/// The camera with its background done as `look` asks, as a new texture of the camera's size.
pub fn draw(
    gpu: &Gpu,
    p: &Pipelines,
    st: &mut State,
    camera: &wgpu::Texture,
    mask: &Mask,
    image: Option<&wgpu::Texture>,
    look: &Look,
) -> wgpu::Texture {
    let m = shared::Mask {
        bytes: &mask.bytes,
        size: mask.size,
        rotation: mask.rotation,
        mirrored: mask.mirrored,
        serial: mask.serial,
    };
    shared::draw(gpu.device(), gpu.queue(), &p.0, st, camera, &m, image, look, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edges_and_cover_are_read_as_the_desktop_sets_them() {
        assert_eq!(edge(0.0, 0.0), (0.5, 0.01));
        let (t, s) = edge(100.0, 100.0);
        assert!((t - 0.1).abs() < 1e-6 && (s - 0.26).abs() < 1e-6);
        // a square picture behind a portrait camera: cropped at the sides
        let (x, y) = cover((1080, 1920), (1000, 1000));
        assert!((x - 0.5625).abs() < 1e-4 && y == 1.0);
        assert_eq!(cover((1920, 1080), (1920, 1080)), (1.0, 1.0));
    }
}
