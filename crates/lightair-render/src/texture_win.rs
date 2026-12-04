//! Windows: decoded frames in Direct3D 11 textures, drawn by the compositor's Direct3D 12 device
//! with no copy to the CPU.
//!
//! The decoders make each frame's texture shareable (`D3D11_RESOURCE_MISC_SHARED_NTHANDLE`) and
//! have finished writing it when they hand it out. Here its NT handle is opened on the wgpu
//! device (`ID3D12Device::OpenSharedHandle`) and the resource is wrapped as a wgpu texture; then
//! [`crate::convert`] makes RGBA of it exactly as for a frame in memory.
//!
//! - **NV12, P010, P016**: one texture of wgpu's multi-planar format, its two planes read through
//!   plane views (`R8Unorm` + `Rg8Unorm`, `R16Unorm` + `Rg16Unorm`).
//! - **YUY2, Y210, Y216** (packed 4:2:2): the resource read as `Rgba8Unorm` / `Rgba16Unorm` of
//!   half the width, one texel being Y0 Cb Y1 Cr.
//! - **AYUV, Y410, Y416** (4:4:4): read as `Rgba8Unorm` / `Rgb10a2Unorm` / `Rgba16Unorm`.
//!
//! Samples are normalised floats here; the shader multiplies them back to the integer codes, so
//! the picture is converted at the decoder's precision as everywhere else.

use lightair_media::decode::windows::TextureRef;
use windows::Win32::Graphics::Direct3D12::ID3D12Resource;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_AYUV, DXGI_FORMAT_NV12, DXGI_FORMAT_P010, DXGI_FORMAT_P016, DXGI_FORMAT_Y210,
    DXGI_FORMAT_Y216, DXGI_FORMAT_Y410, DXGI_FORMAT_Y416, DXGI_FORMAT_YUY2,
};

use crate::convert::{Kind, Planes};

/// How a Direct3D format is read: the layout, the wgpu format the resource is wrapped as, the
/// factor its width is divided by there (packed 4:2:2: two pixels a texel), whether it's two
/// planes, and the features the device needs.
fn layout(format: DXGI_FORMAT) -> Option<(Kind, wgpu::TextureFormat, u32, bool, wgpu::Features)> {
    use wgpu::TextureFormat as F;
    let norm16 = wgpu::Features::TEXTURE_FORMAT_16BIT_NORM;
    let none = wgpu::Features::empty();
    Some(match format {
        f if f == DXGI_FORMAT_NV12 => (
            Kind::Biplanar { depth: 8, container: 8, sub: (2, 2) },
            F::NV12,
            1,
            true,
            wgpu::Features::TEXTURE_FORMAT_NV12,
        ),
        f if f == DXGI_FORMAT_P010 => (
            Kind::Biplanar { depth: 10, container: 16, sub: (2, 2) },
            F::P010,
            1,
            true,
            wgpu::Features::TEXTURE_FORMAT_P010,
        ),
        f if f == DXGI_FORMAT_P016 => (
            Kind::Biplanar { depth: 16, container: 16, sub: (2, 2) },
            F::P010,
            1,
            true,
            wgpu::Features::TEXTURE_FORMAT_P010,
        ),
        f if f == DXGI_FORMAT_YUY2 => (Kind::Packed422 { depth: 8, container: 8 }, F::Rgba8Unorm, 2, false, none),
        f if f == DXGI_FORMAT_Y210 => (Kind::Packed422 { depth: 10, container: 16 }, F::Rgba16Unorm, 2, false, norm16),
        f if f == DXGI_FORMAT_Y216 => (Kind::Packed422 { depth: 16, container: 16 }, F::Rgba16Unorm, 2, false, norm16),
        f if f == DXGI_FORMAT_AYUV => (Kind::Packed444 { depth: 8, ayuv: true }, F::Rgba8Unorm, 1, false, none),
        f if f == DXGI_FORMAT_Y410 => (Kind::Packed444 { depth: 10, ayuv: false }, F::Rgb10a2Unorm, 1, false, none),
        f if f == DXGI_FORMAT_Y416 => (Kind::Packed444 { depth: 16, ayuv: false }, F::Rgba16Unorm, 1, false, norm16),
        _ => return None,
    })
}

/// The frame's planes as textures on `device` (Direct3D 12), over the decoder's memory. `None`
/// when the frame has no shared handle, isn't in a format drawn here, `device` doesn't run on
/// Direct3D 12 or lacks a feature the format needs, or opening fails (another graphics adapter).
///
/// The decoder reuses the frame's texture once the last clone of `frame` is dropped: keep it
/// until the GPU has done the work submitted with these planes.
pub fn planes(device: &wgpu::Device, frame: &TextureRef) -> Option<Planes> {
    let (kind, format, across, two_planes, needs) = layout(frame.dxgi_format())?;
    if !device.features().contains(needs) {
        tracing::debug!(?format, "the graphics device can't read this decoded format");
        return None;
    }
    let handle = frame.shared_handle()?;
    let (tw, th) = frame.texture_size();
    let (_, _, vw, vh) = frame.visible();
    if vw == 0 || vh == 0 || vw > tw || vh > th {
        return None;
    }
    // SAFETY: the raw device is only used to open the handle.
    let hal = unsafe { device.as_hal::<wgpu::hal::api::Dx12>() }?;
    let mut resource: Option<ID3D12Resource> = None;
    // SAFETY: `handle` is an NT handle to a shared texture, borrowed for the call (the frame owns it).
    if let Err(e) = unsafe { hal.raw_device().OpenSharedHandle(handle, &mut resource) } {
        tracing::warn!(%e, "couldn't open a decoded picture on the compositor's device");
        return None;
    }
    drop(hal);
    let resource = resource?;
    let extent = wgpu::Extent3d { width: tw.div_ceil(across), height: th, depth_or_array_layers: 1 };
    // SAFETY: the resource is a 2D texture of the frame's size and format, one mip level, one
    // sample; `format` reads it as laid out above; the texture made from it holds its own
    // reference.
    let hal_texture = unsafe {
        wgpu::hal::dx12::Device::texture_from_raw(resource, format, wgpu::TextureDimension::D2, extent, 1, 1)
    };
    // SAFETY: the descriptor matches the resource wrapped above.
    let texture = unsafe {
        device.create_texture_from_hal::<wgpu::hal::api::Dx12>(
            hal_texture,
            &wgpu::TextureDescriptor {
                label: Some("lightair-decoded"),
                size: extent,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            },
            wgpu::TextureUses::UNINITIALIZED,
        )
    };
    // the picture is the frame's visible part, from its corner
    let (textures, aspects) = if two_planes {
        (vec![texture.clone(), texture], vec![wgpu::TextureAspect::Plane0, wgpu::TextureAspect::Plane1])
    } else {
        (vec![texture], Vec::new())
    };
    Some(Planes { kind, size: (vw, vh), textures, aspects })
}
