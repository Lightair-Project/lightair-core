//! Android: `AHardwareBuffer`s (the camera's frames, decoded pictures) drawn by the GPU with no
//! copy ([`import`]), on a shared device made with the Vulkan extensions that needs
//! (`VK_ANDROID_external_memory_android_hardware_buffer`, `VK_EXT_queue_family_foreign`, sampler
//! Y′CbCr conversion) whenever the adapter has them. Anywhere else (GLES, an emulator without
//! them) the shared device is made as on other platforms and frames are copied.

pub mod encode;
#[cfg(all(feature = "android", feature = "export"))]
pub mod export;
pub mod import;

#[cfg(feature = "android")]
use std::sync::Mutex;
use std::sync::OnceLock;

use wgpu::hal::api::Vulkan;

pub use encode::EncoderSurface;
pub use import::{Importer, Ycbcr};

const AHB_EXT: &std::ffi::CStr = ash::android::external_memory_android_hardware_buffer::NAME;
const FOREIGN_EXT: &std::ffi::CStr = ash::ext::queue_family_foreign::NAME;

/// Whether the shared device was made with the import's extensions.
static IMPORT: OnceLock<bool> = OnceLock::new();

/// The shared device with what the import needs, when `adapter` has it (Vulkan, both extensions,
/// Y′CbCr sampling: wgpu turns that on with `TEXTURE_FORMAT_NV12`). `None`: made as usual.
pub(crate) fn open_device(adapter: &wgpu::Adapter) -> Option<(wgpu::Device, wgpu::Queue)> {
    let made = open(adapter);
    let _ = IMPORT.set(made.is_some());
    made
}

fn open(adapter: &wgpu::Adapter) -> Option<(wgpu::Device, wgpu::Queue)> {
    if adapter.get_info().backend != wgpu::Backend::Vulkan
        || !adapter.features().contains(wgpu::Features::TEXTURE_FORMAT_NV12)
    {
        return None;
    }
    // and the frames' times for an encoder's surface, where the driver has it
    let features =
        wgpu::Features::TEXTURE_FORMAT_NV12 | (adapter.features() & wgpu::Features::VULKAN_GOOGLE_DISPLAY_TIMING);
    let limits = adapter.limits();
    let open = {
        let hal = unsafe { adapter.as_hal::<Vulkan>() }?;
        let instance = hal.shared_instance().raw_instance();
        let exts = unsafe { instance.enumerate_device_extension_properties(hal.raw_physical_device()) }.ok()?;
        let has = |name: &std::ffi::CStr| exts.iter().any(|e| e.extension_name_as_c_str() == Ok(name));
        if !has(AHB_EXT) || !has(FOREIGN_EXT) {
            return None;
        }
        let callback = Box::new(|args: wgpu::hal::vulkan::CreateDeviceCallbackArgs| {
            for e in [AHB_EXT, FOREIGN_EXT] {
                if !args.extensions.contains(&e) {
                    args.extensions.push(e);
                }
            }
        });
        match unsafe { hal.open_with_callback(features, &limits, &Default::default(), Some(callback)) } {
            Ok(o) => o,
            Err(e) => {
                tracing::warn!("no Vulkan device for the zero-copy import: {e}");
                return None;
            }
        }
    };
    let desc = wgpu::DeviceDescriptor { required_features: features, required_limits: limits, ..Default::default() };
    match unsafe { adapter.create_device_from_hal::<Vulkan>(open, &desc) } {
        Ok(made) => Some(made),
        Err(e) => {
            tracing::warn!("the zero-copy import's device: {e}");
            None
        }
    }
}

/// Makes the shared device (if it isn't yet) and says whether `AHardwareBuffer`s can be drawn
/// with no copy on it.
pub fn make_device() -> bool {
    if crate::compose::shared_gpu().is_err() {
        return false;
    }
    *IMPORT.get().unwrap_or(&false)
}

/// The importer decoded pictures are drawn with, on the shared device (`None`: no import here).
#[cfg(feature = "android")]
pub(crate) fn importer() -> Option<&'static Mutex<Importer>> {
    static IMPORTER: OnceLock<Option<Mutex<Importer>>> = OnceLock::new();
    IMPORTER
        .get_or_init(|| {
            if !make_device() {
                return None;
            }
            let gpu = crate::compose::shared_gpu().ok()?;
            Importer::new(&gpu.device).map(Mutex::new)
        })
        .as_ref()
}

/// Turns on decoders' GPU buffers (lightair-media) when this device can draw them: called before
/// media are read.
#[cfg(feature = "android")]
pub fn enable_decoded_buffers() -> bool {
    let on = importer().is_some();
    lightair_media::decode::android::set_gpu_buffers(on);
    on
}

/// A decoded picture in a hardware buffer, as the compositor draws it (`Rgba16Float`, as
/// [`crate::convert`] makes pictures): drawn straight at the size asked for when that's at least
/// half its own and its colours need nothing but the matrix (SDR, BT.709 primaries, not mirrored);
/// otherwise drawn at its own size and converted from there (scaling, gamut, tone mapping).
#[cfg(feature = "android")]
pub(crate) fn decoded(
    b: &lightair_media::decode::android::HardwareBufferRef,
    spec: &crate::convert::Spec,
) -> Option<wgpu::Texture> {
    use std::sync::Arc;

    use crate::convert::{self, Kind, Planes, Spec};
    let importer = importer()?;
    let gpu = crate::compose::shared_gpu().ok()?;
    let format = wgpu::TextureFormat::Rgba16Float;
    let (crop, size) = (b.crop(), b.buffer_size());
    let turned = |turns: u8| if turns % 2 == 1 { (crop.3, crop.2) } else { (crop.2, crop.3) };
    let upright = turned(spec.turns);
    let out = spec.out.unwrap_or(upright);
    let c = spec.colour;
    let ycbcr = Ycbcr::Stream { matrix: c.matrix, full_range: c.full_range };
    let keep: Arc<dyn Send + Sync> = Arc::new(b.clone());
    let plain = !c.is_hdr() && convert::gamut_to_bt709(c.primaries).is_none() && !spec.flip;
    let near = out.0 <= upright.0 && out.1 <= upright.1 && out.0 * 2 >= upright.0 && out.1 * 2 >= upright.1;
    let mut imp = importer.lock().unwrap_or_else(|e| e.into_inner());
    if plain && near {
        let t = import::transform(spec.turns, false, crop, size);
        return imp.picture(&gpu.device, &gpu.queue, b.buffer(), keep, t, ycbcr, out, format);
    }
    // mirrored pictures are turned by the converter, after mirroring
    let turns = if spec.flip { 0 } else { spec.turns };
    let drawn = turned(turns);
    let t = import::transform(turns, false, crop, size);
    let texture = imp.picture(&gpu.device, &gpu.queue, b.buffer(), keep, t, ycbcr, drawn, format)?;
    drop(imp);
    let planes = Planes { kind: Kind::RgbaFloat, size: drawn, textures: vec![texture], aspects: Vec::new() };
    let spec = Spec { turns: spec.turns - turns, ..*spec };
    convert::convert(&gpu.device, &gpu.queue, &planes, &spec, format, None)
}
