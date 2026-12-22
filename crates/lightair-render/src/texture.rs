//! macOS and iOS: decoded frames as IOSurface-backed pixel buffers (`CVPixelBuffer`), drawn by
//! the compositor as Metal textures made over the same memory: no copy to the CPU, no upload.
//!
//! - **BGRA** shown as it is is sampled directly.
//! - **Y'CbCr at the decoder's precision** (`420v`/`420f` NV12, `x420`/`xf20` P010,
//!   `x422`/`xf22` 10-bit 4:2:2, `y416` 4:4:4 with alpha) and 16-bit float RGBA (`RGhA`): each
//!   plane is a Metal texture over its part of the IOSurface (8- or 16-bit integer samples), and
//!   [`crate::convert`] makes them RGBA in a 16-bit float texture with the picture's matrix,
//!   range, chroma siting, transfer, turn and size ([`PixelBuffer::with_spec`]).
//!
//! A media backend that can hand frames over this way does it through
//! [`crate::media::VideoReader::next_picture`]; everything else keeps reading RGBA bytes.

use std::ffi::c_void;
use std::ptr::NonNull;

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_core_foundation::CFRetained;
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow, CVPixelBufferGetHeight,
    CVPixelBufferGetHeightOfPlane, CVPixelBufferGetIOSurface, CVPixelBufferGetPixelFormatType, CVPixelBufferGetWidth,
    CVPixelBufferGetWidthOfPlane, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
    kCVPixelFormatType_32BGRA, kCVPixelFormatType_64RGBAHalf, kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
    kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, kCVPixelFormatType_420YpCbCr10BiPlanarFullRange,
    kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange, kCVPixelFormatType_422YpCbCr10BiPlanarFullRange,
    kCVPixelFormatType_422YpCbCr10BiPlanarVideoRange, kCVPixelFormatType_444YpCbCr10BiPlanarFullRange,
    kCVPixelFormatType_4444AYpCbCr16,
};
use objc2_metal::{MTLDevice, MTLPixelFormat, MTLTexture, MTLTextureDescriptor, MTLTextureType, MTLTextureUsage};

use crate::convert::{Kind, Planes, Spec};

/// A decoded frame in an IOSurface-backed pixel buffer, and how to show it.
#[derive(Clone)]
pub struct PixelBuffer {
    buffer: CFRetained<CVPixelBuffer>,
    /// How it's converted: its colour, turn and size. `None`: BGRA shown as it is, or Y'CbCr
    /// with the colour its size and format imply.
    spec: Option<Spec>,
}

// CoreVideo's buffers are reference counted thread-safely, and a decoded frame isn't written
// again once it's handed over.
unsafe impl Send for PixelBuffer {}
unsafe impl Sync for PixelBuffer {}

/// How a CoreVideo format's planes are read: the layout, and each plane's Metal and wgpu formats.
fn layout(cv: u32) -> Option<(Kind, &'static [(MTLPixelFormat, wgpu::TextureFormat)])> {
    use wgpu::TextureFormat as F;
    const NV12: &[(MTLPixelFormat, wgpu::TextureFormat)] =
        &[(MTLPixelFormat::R8Uint, F::R8Uint), (MTLPixelFormat::RG8Uint, F::Rg8Uint)];
    const P16: &[(MTLPixelFormat, wgpu::TextureFormat)] =
        &[(MTLPixelFormat::R16Uint, F::R16Uint), (MTLPixelFormat::RG16Uint, F::Rg16Uint)];
    Some(match cv {
        x if x == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
            || x == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange =>
        {
            (Kind::Biplanar { depth: 8, container: 8, sub: (2, 2) }, NV12)
        }
        x if x == kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange
            || x == kCVPixelFormatType_420YpCbCr10BiPlanarFullRange =>
        {
            (Kind::Biplanar { depth: 10, container: 16, sub: (2, 2) }, P16)
        }
        x if x == kCVPixelFormatType_422YpCbCr10BiPlanarVideoRange
            || x == kCVPixelFormatType_422YpCbCr10BiPlanarFullRange =>
        {
            (Kind::Biplanar { depth: 10, container: 16, sub: (2, 1) }, P16)
        }
        // (a macOS screen captured in HDR)
        x if x == kCVPixelFormatType_444YpCbCr10BiPlanarFullRange => {
            (Kind::Biplanar { depth: 10, container: 16, sub: (1, 1) }, P16)
        }
        x if x == kCVPixelFormatType_32BGRA => {
            (Kind::Rgba8 { bgra: true }, &[(MTLPixelFormat::RGBA8Uint, F::Rgba8Uint)])
        }
        x if x == kCVPixelFormatType_4444AYpCbCr16 => (Kind::Aycc16, &[(MTLPixelFormat::RGBA16Uint, F::Rgba16Uint)]),
        x if x == kCVPixelFormatType_64RGBAHalf => (Kind::RgbaFloat, &[(MTLPixelFormat::RGBA16Float, F::Rgba16Float)]),
        _ => return None,
    })
}

fn full_range(cv: u32) -> bool {
    cv == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange
        || cv == kCVPixelFormatType_420YpCbCr10BiPlanarFullRange
        || cv == kCVPixelFormatType_422YpCbCr10BiPlanarFullRange
        || cv == kCVPixelFormatType_444YpCbCr10BiPlanarFullRange
}

/// A Metal texture over one plane of an IOSurface, as a wgpu texture.
fn plane_texture(
    device: &wgpu::Device,
    buffer: &CVPixelBuffer,
    plane: usize,
    planar: bool,
    formats: (MTLPixelFormat, wgpu::TextureFormat),
    usage: MTLTextureUsage,
    wgpu_usage: wgpu::TextureUsages,
) -> Option<wgpu::Texture> {
    let (w, h) = if planar {
        (CVPixelBufferGetWidthOfPlane(buffer, plane) as u32, CVPixelBufferGetHeightOfPlane(buffer, plane) as u32)
    } else {
        (CVPixelBufferGetWidth(buffer) as u32, CVPixelBufferGetHeight(buffer) as u32)
    };
    if w == 0 || h == 0 {
        return None;
    }
    let iosurface = CVPixelBufferGetIOSurface(Some(buffer))?;
    let raw: Retained<ProtocolObject<dyn MTLTexture>> = {
        let hal = unsafe { device.as_hal::<wgpu::hal::api::Metal>() }?;
        let desc = unsafe {
            MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                formats.0, w as usize, h as usize, false,
            )
        };
        desc.setUsage(usage);
        hal.raw_device().newTextureWithDescriptor_iosurface_plane(&desc, &iosurface, plane)?
    };
    let hal_texture = unsafe {
        wgpu::hal::metal::Device::texture_from_raw(
            raw,
            formats.1,
            MTLTextureType::Type2D,
            1,
            1,
            wgpu::hal::CopyExtent { width: w, height: h, depth: 1 },
            None,
        )
    };
    Some(unsafe {
        device.create_texture_from_hal::<wgpu::hal::api::Metal>(
            hal_texture,
            &wgpu::TextureDescriptor {
                label: Some("lightair-decoded"),
                size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: formats.1,
                usage: wgpu_usage,
                view_formats: &[],
            },
            wgpu::TextureUses::RESOURCE,
        )
    })
}

/// The colour a pixel buffer's attachments say (H.273 code points; unspecified where they say
/// nothing), and its HDR peak in nits (MaxCLL, else the mastering display's maximum luminance).
fn attached(buffer: &CVPixelBuffer) -> (lightair_media::Colour, Option<f32>) {
    use objc2_core_foundation::{CFData, CFString};
    use objc2_core_video::{
        CVColorPrimariesGetIntegerCodePointForString, CVTransferFunctionGetIntegerCodePointForString,
        CVYCbCrMatrixGetIntegerCodePointForString, kCVImageBufferColorPrimariesKey,
        kCVImageBufferContentLightLevelInfoKey, kCVImageBufferMasteringDisplayColorVolumeKey,
        kCVImageBufferTransferFunctionKey, kCVImageBufferYCbCrMatrixKey,
    };
    let code = |key: &CFString, f: extern "C-unwind" fn(Option<&CFString>) -> std::ffi::c_int| -> u8 {
        // SAFETY: a null attachment mode is allowed
        let value = unsafe { buffer.attachment(key, std::ptr::null_mut()) };
        value
            .and_then(|v| v.downcast::<CFString>().ok())
            .and_then(|s| u8::try_from(f(Some(&s))).ok())
            .filter(|&n| n != 0)
            .unwrap_or(2)
    };
    let data = |key: &CFString| -> Option<Vec<u8>> {
        // SAFETY: as above
        let value = unsafe { buffer.attachment(key, std::ptr::null_mut()) }?;
        Some(value.downcast::<CFData>().ok()?.to_vec())
    };
    // SAFETY: the keys are CoreVideo's constants
    let colour = unsafe {
        lightair_media::Colour {
            primaries: code(kCVImageBufferColorPrimariesKey, CVColorPrimariesGetIntegerCodePointForString),
            transfer: code(kCVImageBufferTransferFunctionKey, CVTransferFunctionGetIntegerCodePointForString),
            matrix: code(kCVImageBufferYCbCrMatrixKey, CVYCbCrMatrixGetIntegerCodePointForString),
            full_range: false,
        }
    };
    // the content light level: MaxCLL then MaxFALL, big-endian 16-bit, in nits
    // SAFETY: CoreVideo's constant
    let cll = data(unsafe { kCVImageBufferContentLightLevelInfoKey })
        .filter(|d| d.len() >= 4)
        .map(|d| u16::from_be_bytes([d[0], d[1]]) as f32)
        .filter(|&n| n >= 100.0);
    // the mastering display: its primaries and white point (16 bytes), then its maximum and
    // minimum luminance, big-endian 32-bit in 0.0001 nits
    // SAFETY: CoreVideo's constant
    let mastering = data(unsafe { kCVImageBufferMasteringDisplayColorVolumeKey })
        .filter(|d| d.len() >= 24)
        .map(|d| u32::from_be_bytes([d[16], d[17], d[18], d[19]]) as f32 / 10_000.0)
        .filter(|&n| n >= 100.0);
    (colour, cll.or(mastering).map(|n| n.min(10_000.0)))
}

impl PixelBuffer {
    /// Takes over a `CVPixelBufferRef` and the one reference its caller gave up (a platform's
    /// decoder hands frames across as raw pointers). `None` for a null pointer, or a buffer that
    /// isn't in an IOSurface or is in a format this can't draw (it's released).
    ///
    /// # Safety
    /// `raw` must be a `CVPixelBufferRef` the caller owns one reference to, given up here.
    pub unsafe fn from_raw(raw: *mut c_void) -> Option<PixelBuffer> {
        let buffer: CFRetained<CVPixelBuffer> = unsafe { CFRetained::from_raw(NonNull::new(raw.cast())?) };
        let known = layout(CVPixelBufferGetPixelFormatType(&buffer)).is_some();
        (known && CVPixelBufferGetIOSurface(Some(&buffer)).is_some()).then_some(PixelBuffer { buffer, spec: None })
    }

    /// Shown as `spec` says: its colour, turn and size.
    pub fn with_spec(mut self, spec: Spec) -> PixelBuffer {
        self.spec = Some(spec);
        self
    }

    /// The size it's shown at (turned and scaled when its spec says so).
    pub fn size(&self) -> (u32, u32) {
        let coded = self.coded_size();
        self.spec.as_ref().map_or(coded, |s| s.shown(coded))
    }

    /// The decoded picture's own size.
    pub fn coded_size(&self) -> (u32, u32) {
        (CVPixelBufferGetWidth(&self.buffer) as u32, CVPixelBufferGetHeight(&self.buffer) as u32)
    }

    /// The CoreVideo pixel format.
    pub fn cv_format(&self) -> u32 {
        CVPixelBufferGetPixelFormatType(&self.buffer)
    }

    /// BGRA shown as it is: sampled directly, no conversion.
    pub fn is_direct(&self) -> bool {
        self.cv_format() == kCVPixelFormatType_32BGRA
            && self
                .spec
                .as_ref()
                .is_none_or(|s| s.turns % 4 == 0 && !s.flip && s.shown(self.coded_size()) == self.coded_size())
    }

    /// How it's converted: its own spec, else the colour and HDR peak its attachments say (a
    /// decoder's or a capture's tags), else BT.709 at its format's range.
    pub fn spec(&self) -> Spec {
        let coded = self.coded_size();
        self.spec.unwrap_or_else(|| {
            let (colour, peak) = attached(&self.buffer);
            let colour = lightair_media::Colour { full_range: full_range(self.cv_format()), ..colour };
            Spec { peak_nits: peak.unwrap_or(1000.0), ..Spec::new(colour, coded) }
        })
    }

    /// The HDR peak its attachments say, in nits: the content light level's MaxCLL, else the
    /// mastering display's maximum luminance; `None` when neither says.
    pub fn peak_nits(&self) -> Option<f32> {
        attached(&self.buffer).1
    }

    /// A texture over the same memory (BGRA shown as it is, Metal only; `None` otherwise or on
    /// failure). Sampled, it reads as RGBA, as an uploaded frame does. The buffer must outlive
    /// the GPU's use of it.
    pub(crate) fn texture(&self, device: &wgpu::Device) -> Option<wgpu::Texture> {
        if !self.is_direct() {
            return None;
        }
        plane_texture(
            device,
            &self.buffer,
            0,
            false,
            (MTLPixelFormat::BGRA8Unorm, wgpu::TextureFormat::Bgra8Unorm),
            MTLTextureUsage::ShaderRead,
            wgpu::TextureUsages::TEXTURE_BINDING,
        )
    }

    /// Its planes as textures over the same memory (Metal only).
    pub fn planes(&self, device: &wgpu::Device) -> Option<Planes> {
        let (kind, formats) = layout(self.cv_format())?;
        let planar = formats.len() > 1;
        let textures = formats
            .iter()
            .enumerate()
            .map(|(i, f)| {
                plane_texture(
                    device,
                    &self.buffer,
                    i,
                    planar,
                    *f,
                    MTLTextureUsage::ShaderRead,
                    wgpu::TextureUsages::TEXTURE_BINDING,
                )
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Planes { kind, size: self.coded_size(), textures, aspects: Vec::new() })
    }

    /// Converted to RGBA in a texture of `format` (`Rgba16Float` to draw), at [`PixelBuffer::size`]:
    /// into `reuse` when it fits. The buffer must outlive the GPU's use of it (the work is
    /// submitted here).
    pub fn converted(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        format: wgpu::TextureFormat,
        reuse: Option<&wgpu::Texture>,
    ) -> Option<wgpu::Texture> {
        self.converted_for(device, queue, format, reuse, None)
    }

    /// [`PixelBuffer::converted`], for an HDR canvas when `hdr` says so
    /// ([`crate::convert::HdrTarget`]).
    pub fn converted_for(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        format: wgpu::TextureFormat,
        reuse: Option<&wgpu::Texture>,
        hdr: Option<crate::convert::HdrTarget>,
    ) -> Option<wgpu::Texture> {
        let planes = self.planes(device)?;
        let mut spec = self.spec();
        spec.out = Some(self.size());
        crate::convert::convert_for(device, queue, &planes, &spec, format, reuse, hdr)
    }

    /// Its pixels as RGBA bytes at [`PixelBuffer::size`], for what reads frames on the CPU
    /// (thumbnails, a take's own renderer): BGRA as it is read directly, the rest converted on
    /// the GPU and read back.
    pub fn rgba(&self) -> Option<Vec<u8>> {
        if !self.is_direct() {
            let gpu = crate::compose::shared_gpu().ok()?;
            let t = self.converted(&gpu.device, &gpu.queue, wgpu::TextureFormat::Rgba8Unorm, None)?;
            return crate::compose::read_texture(&t);
        }
        let (w, h) = self.coded_size();
        self.rgba_of([0, 0, w, h])
    }

    /// The box `at` (left, top, width, height) of a picture that's BGRA
    /// ([`PixelBuffer::is_direct`]) as a texture of its own on the shared device, copied by the
    /// GPU; `None` when it isn't, or the box isn't in it.
    pub(crate) fn texture_of(&self, at: [u32; 4]) -> Option<wgpu::Texture> {
        let [left, top, w, h] = at;
        let gpu = crate::compose::shared_gpu().ok()?;
        if !self.is_direct() {
            return None;
        }
        let whole = plane_texture(
            &gpu.device,
            &self.buffer,
            0,
            false,
            (MTLPixelFormat::BGRA8Unorm, wgpu::TextureFormat::Bgra8Unorm),
            MTLTextureUsage::ShaderRead,
            wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_SRC,
        )?;
        if w == 0 || h == 0 || left.checked_add(w)? > whole.width() || top.checked_add(h)? > whole.height() {
            return None;
        }
        let size = wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 };
        let own = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("lightair-decoded part"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Bgra8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_DST
                | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let mut from = whole.as_image_copy();
        from.origin = wgpu::Origin3d { x: left, y: top, z: 0 };
        let mut encoder = gpu.device.create_command_encoder(&Default::default());
        encoder.copy_texture_to_texture(from, own.as_image_copy(), size);
        gpu.queue.submit([encoder.finish()]);
        // (the decoder's memory is read until the GPU is done with it)
        let held = self.clone();
        gpu.queue.on_submitted_work_done(move || drop(held));
        Some(own)
    }

    /// The pixels of the box `at` (left, top, width, height) of a picture that's BGRA
    /// ([`PixelBuffer::is_direct`]), as RGBA bytes; `None` when it isn't, or the box isn't in it.
    pub(crate) fn rgba_of(&self, at: [u32; 4]) -> Option<Vec<u8>> {
        let (sw, sh) = self.coded_size();
        let [left, top, w, h] = at;
        if !self.is_direct() || left.checked_add(w)? > sw || top.checked_add(h)? > sh {
            return None;
        }
        if unsafe { CVPixelBufferLockBaseAddress(&self.buffer, CVPixelBufferLockFlags::ReadOnly) } != 0 {
            return None;
        }
        let base = CVPixelBufferGetBaseAddress(&self.buffer) as *const u8;
        let stride = CVPixelBufferGetBytesPerRow(&self.buffer);
        let out = (!base.is_null()).then(|| {
            let mut out = Vec::with_capacity(w as usize * h as usize * 4);
            for y in top as usize..(top + h) as usize {
                // SAFETY: the box is inside the picture (checked above), locked for reading
                let row = unsafe {
                    std::slice::from_raw_parts(base.add(y * stride + left as usize * 4), w as usize * 4)
                };
                for p in row.as_chunks::<4>().0 {
                    out.extend_from_slice(&[p[2], p[1], p[0], p[3]]);
                }
            }
            out
        });
        unsafe { CVPixelBufferUnlockBaseAddress(&self.buffer, CVPixelBufferLockFlags::ReadOnly) };
        out
    }
}
