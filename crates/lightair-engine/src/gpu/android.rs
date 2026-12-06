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
    /// The buffer's own size (a decoded picture may fill only part of it).
    pub size: (u32, u32),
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

    /// The frame `held` drawn upright (turned `rotation` clockwise degrees from as captured,
    /// `mirrored` after; a decoded frame's crop of it in its stream's colour, a camera's whole in
    /// the colour the driver suggests) into `target` (RGBA, `RENDER_ATTACHMENT | TEXTURE_BINDING`, of
    /// the upright size, sampled once through wgpu: `Gpu::prime`). False if it couldn't be (the
    /// caller falls back for this frame).
    #[allow(clippy::too_many_arguments)]
    pub fn draw(
        &mut self,
        wgpu_device: &wgpu::Device,
        queue: &wgpu::Queue,
        held: Arc<Held>,
        rotation: u32,
        mirrored: bool,
        decoded: Option<crate::ffi::Decoded>,
        target: &wgpu::Texture,
    ) -> bool {
        use lightair_render::android::{Ycbcr, import};
        let buffer = held.buffer;
        let (transform, ycbcr) = match decoded {
            None => (super::spirv::transform(rotation, mirrored), Ycbcr::Suggested),
            Some(d) => (
                import::transform((rotation / 90 % 4) as u8, mirrored, d.crop, held.size),
                // the importer takes H.273's codes
                Ycbcr::Stream { matrix: [5, 1, 9][d.matrix.min(2) as usize], full_range: d.full_range },
            ),
        };
        self.0.draw(wgpu_device, queue, buffer, held, transform, ycbcr, target)
    }
}
