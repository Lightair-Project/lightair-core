//! Android's zero-copy camera import: the camera's `AHardwareBuffer` imported into Vulkan as it
//! is and drawn upright into an RGBA texture, by lightair-render's importer (`android::import`,
//! which decoded media use too) on the shared device it makes with the extensions that needs.
//! Anywhere else (GLES, the emulator without those) the plane copy stays.

use std::sync::Arc;

/// Makes the shared device (with what the import needs, when the adapter has it). Before
/// anything else makes the device. Whether the import is on.
pub fn make_device() -> bool {
    lightair_render::android::make_device()
}

/// A frame's buffer, held (acquired) while it's drawn; given back to the host (its token, so
/// it closes the `Image`) once nothing holds it.
pub struct Held {
    pub buffer: *mut ndk_sys::AHardwareBuffer,
    pub token: i64,
    pub released: Arc<parking_lot::Mutex<Vec<i64>>>,
}

unsafe impl Send for Held {}
unsafe impl Sync for Held {}

impl Drop for Held {
    fn drop(&mut self) {
        unsafe { ndk_sys::AHardwareBuffer_release(self.buffer) };
        self.released.lock().push(self.token);
    }
}

pub struct Importer(lightair_render::android::Importer);

impl Importer {
    pub fn new(device: &wgpu::Device) -> Option<Importer> {
        lightair_render::android::Importer::new(device).map(Importer)
    }

    /// The camera frame `held` drawn upright (turned `rotation` clockwise degrees from as
    /// captured, `mirrored` after) into `target` (RGBA, `RENDER_ATTACHMENT | TEXTURE_BINDING`, of
    /// the upright size, sampled once through wgpu: `Gpu::prime`). False if it couldn't be (the
    /// caller falls back for this frame).
    pub fn draw(
        &mut self,
        wgpu_device: &wgpu::Device,
        queue: &wgpu::Queue,
        held: Arc<Held>,
        rotation: u32,
        mirrored: bool,
        target: &wgpu::Texture,
    ) -> bool {
        let buffer = held.buffer;
        let transform = super::spirv::transform(rotation, mirrored);
        self.0.draw(wgpu_device, queue, buffer, held, transform, lightair_render::android::Ycbcr::Suggested, target)
    }
}
