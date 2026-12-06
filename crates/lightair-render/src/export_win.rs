//! Windows: an export's pictures into the GPU's own video encoder with nothing read back.
//!
//! The encoder (`lightair_encode::windows::VideoEncoder`: NVENC, AMF or oneVPL first, Media
//! Foundation after) works on a Direct3D 11 device made on the same graphics adapter as the
//! renderer's wgpu device (Direct3D 12). It owns a few input textures (NV12 or P010, else BGRA)
//! shared through NT handles, and a shared fence. Each input texture is opened once on the wgpu
//! device; the export's last pass ([`crate::to_yuv`]) writes the picture straight into its
//! planes (plane views, normalised samples, so the codes land exactly), the texture is put back
//! in Direct3D 12's common state, the queue signals the fence after that work, and the encoder
//! waits for the fence value on the GPU's side before it reads. Pictures are handed over one
//! behind, so the next frame is drawn while the last one's conversion finishes.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use lightair_encode::encoder::{InputFormat, VideoSettings, VideoSink};
use lightair_encode::windows::{Options, VideoEncoder};
use windows::Win32::Foundation::{HANDLE, HMODULE};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice,
    ID3D11Device,
};
use windows::Win32::Graphics::Direct3D12::{ID3D12Fence, ID3D12Resource};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIAdapter, IDXGIFactory4};

use crate::to_yuv::{Coding, Pass, Target};

/// Pictures drawn and not yet handed to the encoder (the encoder waits on the GPU for each).
const BEHIND: usize = 1;
/// How long the export waits for a free input texture (the encoder holds them all while its
/// look-ahead fills).
const SLOT_WAIT: Duration = Duration::from_secs(10);

/// What the export writes into the encoder's input textures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Input {
    /// Y' and Cb Cr planes at 8 bits.
    Nv12,
    /// Y' and Cb Cr planes at 10 bits in the high bits of 16.
    P010,
    /// R'G'B' (the encoder's video processor makes it NV12): when the renderer's device can't
    /// draw into NV12 planes.
    Bgra,
}

impl Input {
    /// The input for `ten_bit` pictures on `gpu`'s device; `None` when it can't draw them.
    pub(super) fn for_device(gpu: &crate::compose::SharedGpu, ten_bit: bool) -> Option<Input> {
        let f = gpu.device.features();
        if ten_bit {
            // P010's planes are drawn through `R16Unorm` and `Rg16Unorm` views, render targets
            // only with the adapter's own format features (WebGPU's guarantees leave them out)
            let needs = wgpu::Features::TEXTURE_FORMAT_P010
                | wgpu::Features::TEXTURE_FORMAT_16BIT_NORM
                | wgpu::Features::TEXTURE_ADAPTER_SPECIFIC_FORMAT_FEATURES;
            let renders = |format: wgpu::TextureFormat| {
                gpu.adapter
                    .get_texture_format_features(format)
                    .allowed_usages
                    .contains(wgpu::TextureUsages::RENDER_ATTACHMENT)
            };
            let ok =
                f.contains(needs) && renders(wgpu::TextureFormat::R16Unorm) && renders(wgpu::TextureFormat::Rg16Unorm);
            return ok.then_some(Input::P010);
        }
        // `R8Unorm` and `Rg8Unorm` are render targets everywhere
        Some(if f.contains(wgpu::Features::TEXTURE_FORMAT_NV12) { Input::Nv12 } else { Input::Bgra })
    }

    pub(super) fn encoder_input(self) -> InputFormat {
        match self {
            Input::Nv12 => InputFormat::Nv12,
            Input::P010 => InputFormat::P010,
            Input::Bgra => InputFormat::Bgra,
        }
    }

    fn format(self) -> wgpu::TextureFormat {
        match self {
            Input::Nv12 => wgpu::TextureFormat::NV12,
            Input::P010 => wgpu::TextureFormat::P010,
            Input::Bgra => wgpu::TextureFormat::Bgra8Unorm,
        }
    }

    /// The passes and the planes they write.
    fn passes(self) -> Vec<(Pass, wgpu::TextureAspect)> {
        match self {
            Input::Nv12 | Input::P010 => {
                vec![(Pass::LumaUnorm, wgpu::TextureAspect::Plane0), (Pass::ChromaUnorm, wgpu::TextureAspect::Plane1)]
            }
            Input::Bgra => vec![(Pass::RgbaUnorm, wgpu::TextureAspect::All)],
        }
    }

    /// How its samples are coded (`color` the export's).
    pub(super) fn coding(self, color: lightair_encode::Color) -> Coding {
        match self {
            Input::Nv12 => Coding::ycbcr(color, 8, 8, (2, 2)),
            Input::P010 => Coding::ycbcr(color, 10, 16, (2, 2)),
            Input::Bgra => Coding::rgba(8, false, false),
        }
    }
}

/// A Direct3D 11 device with video support on the graphics adapter `device` runs on (Direct3D
/// 12), so the encoder's shared textures open there.
fn d3d11_beside(device: &wgpu::Device) -> Result<ID3D11Device, String> {
    let what = |e: windows::core::Error| format!("no Direct3D 11 device for the encoder: {e}");
    // SAFETY: the raw device is only asked for its adapter.
    let luid = {
        let hal = unsafe { device.as_hal::<wgpu::hal::api::Dx12>() }
            .ok_or("the export's graphics device doesn't run on Direct3D 12")?;
        unsafe { hal.raw_device().GetAdapterLuid() }
    };
    let factory: IDXGIFactory4 = unsafe { CreateDXGIFactory1() }.map_err(what)?;
    let adapter: IDXGIAdapter = unsafe { factory.EnumAdapterByLuid(luid) }.map_err(what)?;
    let mut out = None;
    unsafe {
        D3D11CreateDevice(
            &adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&mut out),
            None,
            None,
        )
    }
    .map_err(what)?;
    out.ok_or_else(|| "no Direct3D 11 device for the encoder".to_string())
}

/// A shared resource (NT handle, kept by its owner) opened on `device`.
fn open_shared<T: windows::core::Interface>(device: &wgpu::Device, handle: u64) -> Result<T, String> {
    // SAFETY: the raw device is only used to open the handle.
    let hal =
        unsafe { device.as_hal::<wgpu::hal::api::Dx12>() }.ok_or("the export's graphics device isn't Direct3D 12")?;
    let mut out: Option<T> = None;
    // SAFETY: `handle` is an NT handle the encoder made and keeps while it lives.
    unsafe { hal.raw_device().OpenSharedHandle(HANDLE(handle as usize as *mut _), &mut out) }
        .map_err(|e| format!("the encoder's shared texture or fence didn't open on the export's device: {e}"))?;
    out.ok_or_else(|| "nothing opened".to_string())
}

/// A picture drawn into an input texture, its fence value, not yet handed to the encoder.
struct Drawn {
    slot: u32,
    value: u64,
    pts_ns: i64,
    keyframe: bool,
}

/// The GPU's encoder and its input textures on the renderer's device.
pub(super) struct Hardware {
    encoder: VideoEncoder,
    input: Input,
    /// Each input texture, opened on the renderer's device when first drawn into.
    slots: Vec<Option<wgpu::Texture>>,
    handles: Vec<u64>,
    fence: ID3D12Fence,
    value: u64,
    drawn: VecDeque<Drawn>,
    /// Where the time went: (converting, waiting for an input texture, handing pictures over).
    pub(super) spent: (f64, f64, f64),
}

// SAFETY: Direct3D 12 fences are free-threaded; the encoder is Send.
unsafe impl Send for Hardware {}

impl Hardware {
    /// The GPU's encoder for `settings` (its input set from `input`), on the adapter of
    /// `device`; pictures to `sink`. `quick`: a working copy, made for speed.
    pub(super) fn open(
        device: &wgpu::Device,
        mut settings: VideoSettings,
        input: Input,
        quick: bool,
        sink: VideoSink,
    ) -> Result<Hardware, String> {
        settings.input = input.encoder_input();
        let d3d11 = d3d11_beside(device)?;
        // the encoder's default pool (with room for its reordering): fewer than the pictures its
        // queue holds, so none is ever dropped
        let options = Options { device: Some(d3d11), quick, ..Options::default() };
        let encoder = VideoEncoder::with_options(settings, options, sink).map_err(|e| e.to_string())?;
        let fence = open_shared::<ID3D12Fence>(device, encoder.fence_handle())?;
        let handles = encoder.slot_handles();
        tracing::info!(
            encoder = %encoder.info().name,
            interface = encoder.backend().name(),
            ?input,
            "export on the GPU's encoder"
        );
        Ok(Hardware {
            encoder,
            input,
            slots: vec![None; handles.len()],
            handles,
            fence,
            value: 0,
            drawn: VecDeque::new(),
            spent: (0.0, 0.0, 0.0),
        })
    }

    /// Input texture `slot` on `device`.
    fn texture(&mut self, device: &wgpu::Device, slot: u32) -> Result<wgpu::Texture, String> {
        if let Some(Some(t)) = self.slots.get(slot as usize) {
            return Ok(t.clone());
        }
        let handle = *self.handles.get(slot as usize).ok_or("no such input texture")?;
        let resource = open_shared::<ID3D12Resource>(device, handle)?;
        let s = self.encoder.settings();
        let extent = wgpu::Extent3d { width: s.width, height: s.height, depth_or_array_layers: 1 };
        let format = self.input.format();
        // SAFETY: the resource is the encoder's 2D input texture of the settings' size in
        // `format` (NV12, P010 or BGRA), one mip level, one sample, made as a render target; the
        // texture made from it holds its own reference.
        let hal_texture = unsafe {
            wgpu::hal::dx12::Device::texture_from_raw(resource, format, wgpu::TextureDimension::D2, extent, 1, 1)
        };
        // SAFETY: the descriptor matches the resource above, which starts in the common state.
        let texture = unsafe {
            device.create_texture_from_hal::<wgpu::hal::api::Dx12>(
                hal_texture,
                &wgpu::TextureDescriptor {
                    label: Some("lightair-encoder-input"),
                    size: extent,
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format,
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                    view_formats: &[],
                },
                wgpu::TextureUses::UNINITIALIZED,
            )
        };
        self.slots[slot as usize] = Some(texture.clone());
        Ok(texture)
    }

    /// A free input texture, waiting while the encoder holds them all (handing over what's
    /// drawn first); `failed` says whether the file has failed meanwhile.
    fn acquire(&mut self, failed: &dyn Fn() -> Option<String>) -> Result<u32, String> {
        let since = Instant::now();
        loop {
            if let Some(slot) = self.encoder.acquire() {
                return Ok(slot.index);
            }
            if !self.drawn.is_empty() {
                self.hand_over(0)?;
                continue;
            }
            if let Some(e) = failed() {
                return Err(e);
            }
            if since.elapsed() > SLOT_WAIT {
                return Err("the video encoder stopped taking pictures".into());
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Hands drawn pictures to the encoder, oldest first, until `keep` are left.
    fn hand_over(&mut self, keep: usize) -> Result<(), String> {
        while self.drawn.len() > keep {
            let d = self.drawn.pop_front().expect("there's one");
            self.encoder.encode_slot(d.slot, d.value, d.pts_ns, d.keyframe).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    /// Converts `frame` into a free input texture (as [`crate::to_yuv::Converter::convert`]
    /// says, with `coding`, `place` and `border`) and has it encoded, shown at `pts_ns`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn picture(
        &mut self,
        gpu: &mut super::Gpu,
        frame: &wgpu::Texture,
        coding: &Coding,
        place: &crate::to_yuv::Place,
        border: [f32; 4],
        pts_ns: i64,
        keyframe: bool,
        failed: &dyn Fn() -> Option<String>,
    ) -> Result<(), String> {
        let t0 = Instant::now();
        let slot = self.acquire(failed)?;
        self.spent.1 += t0.elapsed().as_secs_f64();
        let t0 = Instant::now();
        let texture = match self.texture(&gpu.device, slot) {
            Ok(t) => t,
            Err(e) => {
                self.encoder.release(slot);
                return Err(e);
            }
        };
        let targets: Vec<Target<'_>> =
            self.input.passes().into_iter().map(|(pass, aspect)| Target { pass, texture: &texture, aspect }).collect();
        let mut enc = gpu.device.create_command_encoder(&Default::default());
        gpu.converter.convert(&gpu.queue, &mut enc, frame, coding, place, border, &targets);
        // the encoder's device reads it next: back in the common state
        enc.transition_resources(
            std::iter::empty(),
            std::iter::once(wgpu::TextureTransition {
                texture: &texture,
                selector: None,
                state: wgpu::TextureUses::PRESENT,
            }),
        );
        gpu.queue.submit([enc.finish()]);
        // signalled on the queue after the work just submitted (whatever another thread submits
        // next only comes later still)
        self.value += 1;
        let signalled = {
            // SAFETY: the raw queue is only given a signal after the submitted work.
            let hal = unsafe { gpu.queue.as_hal::<wgpu::hal::api::Dx12>() };
            hal.map(|q| unsafe { q.as_raw().Signal(&self.fence, self.value) })
        };
        if !matches!(signalled, Some(Ok(()))) {
            self.encoder.release(slot);
            return Err("the export's device couldn't signal the encoder".into());
        }
        self.drawn.push_back(Drawn { slot, value: self.value, pts_ns, keyframe });
        self.spent.0 += t0.elapsed().as_secs_f64();
        let t0 = Instant::now();
        let handed = self.hand_over(BEHIND);
        self.spent.2 += t0.elapsed().as_secs_f64();
        handed
    }

    /// Every picture handed over and encoded: their packets have reached the sink. Gives where
    /// the time went, as [`Hardware::spent`].
    pub(super) fn finish(mut self) -> Result<(f64, f64, f64), String> {
        self.hand_over(0)?;
        self.encoder.flush();
        Ok(self.spent)
    }
}
