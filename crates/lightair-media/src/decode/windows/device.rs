//! The Direct3D 11 device decoding runs on, and what both decoders need from it: textures for
//! decoded pictures (pooled, shareable), copies out of a decoder's surfaces, and reading a
//! picture back into memory.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use windows::Win32::Foundation::{E_FAIL, HANDLE, HMODULE};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_DECODER, D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_FEATURE_D3D11_OPTIONS2, D3D11_FEATURE_DATA_D3D11_OPTIONS2,
    D3D11_FENCE_FLAG_NONE, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_QUERY_DESC, D3D11_QUERY_EVENT,
    D3D11_RESOURCE_MISC_SHARED, D3D11_RESOURCE_MISC_SHARED_NTHANDLE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device, ID3D11Device5, ID3D11DeviceContext,
    ID3D11DeviceContext4, ID3D11Fence, ID3D11Multithread, ID3D11Query, ID3D11Texture2D, ID3D11VideoContext,
    ID3D11VideoDevice,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_AYUV, DXGI_FORMAT_NV12, DXGI_FORMAT_P010, DXGI_FORMAT_P016, DXGI_FORMAT_Y210,
    DXGI_FORMAT_Y216, DXGI_FORMAT_Y410, DXGI_FORMAT_Y416, DXGI_FORMAT_YUY2, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_SHARED_RESOURCE_READ, DXGI_SHARED_RESOURCE_WRITE,
    IDXGIAdapter, IDXGIAdapter1, IDXGIFactory1, IDXGIResource1,
};
use windows::core::{BOOL, Interface, PCWSTR};

use super::{Pool, TextureRef};
use crate::decode::dxva::Rect;
use crate::decode::{CpuImage, PixelFormat, Plane};
use crate::{Error, Result};

/// A Windows call's failure as Lightair's error.
pub(crate) fn platform(what: &'static str) -> impl Fn(windows::core::Error) -> Error {
    move |e| Error::Platform { what, status: e.code().0 }
}

/// A device that can decode video, and its contexts.
pub struct Device {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub video: ID3D11VideoDevice,
    pub video_context: ID3D11VideoContext,
    /// The engine's own device (decoding costs no device of its own); pictures are shared
    /// through NT handles either way: the compositor draws on Direct3D 12.
    pub engine: bool,
    query: Mutex<Option<ID3D11Query>>,
    /// Signalled after each picture copied out, so the decoding goes on while the GPU finishes
    /// it (whoever reads the picture waits for its value); `None` when the device has no fences.
    fence: Option<Fence>,
    /// The driver refused a picture texture bound for decoding too: shader resource alone.
    shader_only: AtomicBool,
}

/// A fence and the last value signalled on it.
struct Fence {
    fence: ID3D11Fence,
    context: ID3D11DeviceContext4,
    value: Mutex<u64>,
}

impl Fence {
    fn new(device: &ID3D11Device, context: &ID3D11DeviceContext) -> Option<Fence> {
        let device5: ID3D11Device5 = device.cast().ok()?;
        let context: ID3D11DeviceContext4 = context.cast().ok()?;
        let mut fence: Option<ID3D11Fence> = None;
        unsafe { device5.CreateFence(0, D3D11_FENCE_FLAG_NONE, &mut fence) }.ok()?;
        Some(Fence { fence: fence?, context, value: Mutex::new(0) })
    }

    /// Signals the next value after the work queued so far, and sends that work to the GPU.
    fn signal(&self) -> Option<u64> {
        let mut v = self.value.lock().unwrap_or_else(|e| e.into_inner());
        let next = *v + 1;
        unsafe { self.context.Signal(&self.fence, next) }.ok()?;
        unsafe { self.context.Flush() };
        *v = next;
        Some(next)
    }
}

// SAFETY: Direct3D 11 devices are free-threaded; every device here is multithread-protected
// (the immediate context's calls are serialised by Direct3D).
unsafe impl Send for Device {}
unsafe impl Sync for Device {}

struct EngineDevice(Option<ID3D11Device>);
// SAFETY: as `Device`.
unsafe impl Send for EngineDevice {}

static ENGINE: Mutex<EngineDevice> = Mutex::new(EngineDevice(None));
static OWN: Mutex<Option<Arc<Device>>> = Mutex::new(None);

/// The engine's Direct3D 11 device (the compositor's): decoders made after this decode on it,
/// so their pictures need no sharing. It must have been made with
/// `D3D11_CREATE_DEVICE_VIDEO_SUPPORT`; `None` goes back to a device of the decoders' own.
pub fn set_device(device: Option<ID3D11Device>) {
    ENGINE.lock().unwrap_or_else(|e| e.into_inner()).0 = device;
}

fn protect(device: &ID3D11Device) {
    if let Ok(mt) = device.cast::<ID3D11Multithread>() {
        unsafe {
            let _ = mt.SetMultithreadProtected(true);
        }
    }
}

fn wrap(device: ID3D11Device, engine: bool) -> Result<Device> {
    let what = "the Direct3D 11 device has no video decoding";
    protect(&device);
    let context = unsafe { device.GetImmediateContext() }.map_err(platform(what))?;
    let video: ID3D11VideoDevice = device.cast().map_err(platform(what))?;
    let video_context: ID3D11VideoContext = context.cast().map_err(platform(what))?;
    let fence = Fence::new(&device, &context);
    Ok(Device {
        device,
        context,
        video,
        video_context,
        engine,
        query: Mutex::new(None),
        fence,
        shader_only: AtomicBool::new(false),
    })
}

/// The device to decode on: the engine's when it was given and decodes video, else one of the
/// decoders' own (made once) on the adapter the compositor draws on.
pub fn device() -> Result<Arc<Device>> {
    let engine = ENGINE.lock().unwrap_or_else(|e| e.into_inner()).0.clone();
    if let Some(d) = engine {
        match wrap(d, true) {
            Ok(d) => return Ok(Arc::new(d)),
            Err(e) => tracing::debug!("the engine's device can't decode video: {e}"),
        }
    }
    let mut own = OWN.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(d) = own.as_ref() {
        return Ok(d.clone());
    }
    let device = match compositors_adapter() {
        Some(device) => device,
        None => make_device(None).map_err(platform("Direct3D 11 wouldn't make a device for decoding"))?,
    };
    let d = Arc::new(wrap(device, false)?);
    *own = Some(d.clone());
    Ok(d)
}

/// A device that can decode video on `adapter` (`None`: the default adapter).
fn make_device(adapter: Option<&IDXGIAdapter1>) -> windows::core::Result<ID3D11Device> {
    let mut device = None;
    let adapter: Option<IDXGIAdapter> = adapter.map(|a| a.cast()).transpose()?;
    unsafe {
        D3D11CreateDevice(
            adapter.as_ref(),
            // an explicit adapter needs the unknown driver type
            if adapter.is_some() { D3D_DRIVER_TYPE_UNKNOWN } else { D3D_DRIVER_TYPE_HARDWARE },
            HMODULE::default(),
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )
    }?;
    device.ok_or_else(|| windows::core::Error::from(E_FAIL))
}

/// Windows' per-app graphics preference for this program (Settings › System › Display ›
/// Graphics): 0 let Windows decide, 1 power saving, 2 high performance; `None` when not set.
/// lightair-render's compositor asks for the integrated GPU on 1, else the fast one.
pub fn user_gpu_preference() -> Option<u32> {
    use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW};
    use windows::core::{HSTRING, w};
    let exe = std::env::current_exe().ok()?;
    let mut text = vec![0u16; 256];
    let mut bytes = (text.len() * 2) as u32;
    // SAFETY: a buffer of `bytes` bytes for the value's text
    unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\DirectX\UserGpuPreferences"),
            &HSTRING::from(exe.as_os_str()),
            RRF_RT_REG_SZ,
            None,
            Some(text.as_mut_ptr().cast()),
            Some(&mut bytes),
        )
    }
    .ok()
    .ok()?;
    let len = text.iter().position(|c| *c == 0).unwrap_or(text.len());
    // "GpuPreference=1;" among other settings
    String::from_utf16_lossy(&text[..len])
        .split(';')
        .find_map(|kv| kv.trim().strip_prefix("GpuPreference=")?.parse().ok())
}

/// A decoding device on the adapter lightair-render's compositor picks: wgpu's high-performance
/// choice, the first hardware adapter in DXGI's order without unified memory (a discrete GPU),
/// else the first hardware adapter; with power saving chosen for the app
/// ([`user_gpu_preference`]), the first with unified memory (an integrated GPU) instead. A
/// decoded picture opens on the compositor's device only from the same adapter, and on a laptop
/// with two GPUs the default adapter is the integrated one.
fn compositors_adapter() -> Option<ID3D11Device> {
    let integrated = user_gpu_preference() == Some(1);
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.ok()?;
    let mut first = None;
    for i in 0.. {
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(i) }) else { break };
        let Ok(desc) = (unsafe { adapter.GetDesc1() }) else { continue };
        if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
            continue;
        }
        let Ok(device) = make_device(Some(&adapter)) else { continue };
        let mut options = D3D11_FEATURE_DATA_D3D11_OPTIONS2::default();
        let uma = unsafe {
            device.CheckFeatureSupport(
                D3D11_FEATURE_D3D11_OPTIONS2,
                &mut options as *mut _ as *mut _,
                std::mem::size_of::<D3D11_FEATURE_DATA_D3D11_OPTIONS2>() as u32,
            )
        }
        .is_ok()
            && options.UnifiedMemoryArchitecture.as_bool();
        let name = String::from_utf16_lossy(&desc.Description).trim_end_matches('\0').to_string();
        if uma == integrated {
            tracing::debug!(adapter = name, integrated, "decoding on the compositor's adapter");
            return Some(device);
        }
        if first.is_none() {
            first = Some((device, name));
        }
    }
    let (device, name) = first?;
    tracing::debug!(adapter = name, "decoding on the compositor's adapter");
    Some(device)
}

impl Device {
    /// Waits until the GPU has finished the work queued so far (for pictures another device
    /// reads).
    pub fn finish(&self) {
        let mut q = self.query.lock().unwrap_or_else(|e| e.into_inner());
        if q.is_none() {
            let desc = D3D11_QUERY_DESC { Query: D3D11_QUERY_EVENT, MiscFlags: 0 };
            let mut made = None;
            if unsafe { self.device.CreateQuery(&desc, Some(&mut made)) }.is_err() {
                return;
            }
            *q = made;
        }
        let Some(query) = q.as_ref() else { return };
        unsafe {
            self.context.End(query);
            self.context.Flush();
        }
        let deadline = Instant::now() + Duration::from_millis(500);
        loop {
            let mut done = BOOL(0);
            let read = unsafe {
                self.context.GetData(query, Some(&mut done as *mut BOOL as *mut _), size_of::<BOOL>() as u32, 0)
            };
            if (read.is_ok() && done.as_bool()) || Instant::now() >= deadline {
                return;
            }
            std::thread::yield_now();
        }
    }

    /// A texture for a decoded picture, read by shaders and by a video processor. A video
    /// processor's input view needs a YUV texture bound for decoding or rendering (some drivers
    /// refuse it on one bound as a shader resource alone, and nothing is drawn), so it's bound
    /// for decoding too; a driver that won't make that gets a shader resource alone, from then on.
    fn texture(&self, width: u32, height: u32, format: DXGI_FORMAT, shared: bool) -> Result<ID3D11Texture2D> {
        let shader = D3D11_BIND_SHADER_RESOURCE.0 as u32;
        let mut desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: shader | D3D11_BIND_DECODER.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: if shared {
                (D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0 | D3D11_RESOURCE_MISC_SHARED.0) as u32
            } else {
                0
            },
        };
        let mut out = None;
        if !self.shader_only.load(Ordering::Relaxed) {
            if unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut out)) }.is_ok() && out.is_some() {
                return out.ok_or_else(|| Error::Invalid("no texture".into()));
            }
            self.shader_only.store(true, Ordering::Relaxed);
            tracing::debug!(?format, "Direct3D 11 won't bind a picture texture for decoding: a shader resource alone");
        }
        desc.BindFlags = shader;
        unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut out)) }
            .map_err(platform("Direct3D 11 wouldn't make a texture for a decoded picture"))?;
        out.ok_or_else(|| Error::Invalid("no texture".into()))
    }

    /// A texture for a picture (from `pool`, or made), with its NT handle when shared.
    fn picture_texture(
        &self,
        pool: &Pool,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
    ) -> Result<(ID3D11Texture2D, Option<HANDLE>)> {
        if let Some(t) = pool.take() {
            return Ok(t);
        }
        // shared with the compositor's device (Direct3D 12, never the same device as this one,
        // the engine's included); a format the driver won't share is copied anyway
        match self.texture(width, height, format, true) {
            Ok(t) => {
                let handle = t.cast::<IDXGIResource1>().ok().and_then(|r| unsafe {
                    r.CreateSharedHandle(
                        None,
                        DXGI_SHARED_RESOURCE_READ.0 | DXGI_SHARED_RESOURCE_WRITE.0,
                        PCWSTR::null(),
                    )
                    .ok()
                });
                Ok((t, handle))
            }
            Err(e) => {
                tracing::debug!("a decoded picture's texture can't be shared: {e}");
                Ok((self.texture(width, height, format, false)?, None))
            }
        }
    }

    /// Copies slice `slice` of `source` (`width` x `height`, `format`) into a texture of its own
    /// for a frame.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn copy_out(
        &self,
        pool: &Arc<Pool>,
        source: &ID3D11Texture2D,
        slice: u32,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
        visible: Rect,
    ) -> Result<TextureRef> {
        let (texture, handle) = self.picture_texture(pool, width, height, format)?;
        unsafe { self.context.CopySubresourceRegion(&texture, 0, 0, 0, 0, source, slice, None) };
        let mut done = None;
        if handle.is_some() || !self.engine {
            // another device reads it: finished before that device opens it (the fence's value
            // waited for then, the next pictures decoded meanwhile), or before it's handed out
            match handle.and(self.fence.as_ref()).and_then(|f| Some((f.fence.clone(), f.signal()?))) {
                Some(d) => done = Some(d),
                None => self.finish(),
            }
        }
        Ok(pool.hold(texture, handle, format, (width, height), visible, self.device.clone(), done))
    }

    /// Reads slice `slice` of `source` back into memory: the visible part, in Lightair's CPU
    /// layouts (8-bit output when `keep_depth` is off).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn read_back(
        &self,
        staging: &mut Option<ID3D11Texture2D>,
        source: &ID3D11Texture2D,
        slice: u32,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
        visible: Rect,
        keep_depth: bool,
    ) -> Result<CpuImage> {
        if staging.is_none() {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut made = None;
            unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut made)) }
                .map_err(platform("Direct3D 11 wouldn't make a texture to read a picture back"))?;
            *staging = made;
        }
        let staging = staging.as_ref().ok_or_else(|| Error::Invalid("no staging texture".into()))?;
        unsafe { self.context.CopySubresourceRegion(staging, 0, 0, 0, 0, source, slice, None) };
        let mut map = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe { self.context.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut map)) }
            .map_err(platform("a decoded picture couldn't be read back"))?;
        let pitch = map.RowPitch as usize;
        // NV12/P010/P016: the chroma plane follows the luma plane's `height` rows
        let rows = match format {
            DXGI_FORMAT_NV12 | DXGI_FORMAT_P010 | DXGI_FORMAT_P016 => height as usize * 3 / 2,
            _ => height as usize,
        };
        let data = unsafe { std::slice::from_raw_parts(map.pData as *const u8, pitch * rows) };
        let image = to_cpu(data, pitch, height as usize, format, visible, keep_depth);
        unsafe { self.context.Unmap(staging, 0) };
        image
    }
}

/// A mapped picture in Lightair's CPU layouts: NV12, P010, or planar for the packed formats.
pub(crate) fn to_cpu(
    data: &[u8],
    pitch: usize,
    height: usize,
    format: DXGI_FORMAT,
    v: Rect,
    keep_depth: bool,
) -> Result<CpuImage> {
    let (x, y, w, h) = (v.x as usize & !1, v.y as usize & !1, v.width as usize, v.height as usize);
    let row = |r: usize| &data[r * pitch..(r + 1) * pitch];
    match format {
        DXGI_FORMAT_NV12 => {
            let cw = w.div_ceil(2) * 2;
            let mut luma = Vec::with_capacity(w * h);
            for r in y..y + h {
                luma.extend_from_slice(&row(r)[x..x + w]);
            }
            let mut chroma = Vec::with_capacity(cw * h.div_ceil(2));
            for r in y / 2..(y + h).div_ceil(2) {
                chroma.extend_from_slice(&row(height + r)[x..x + cw]);
            }
            Ok(CpuImage {
                width: w as u32,
                height: h as u32,
                format: PixelFormat::Nv12,
                planes: vec![
                    Plane { data: Bytes::from(luma), stride: w },
                    Plane { data: Bytes::from(chroma), stride: cw },
                ],
            })
        }
        DXGI_FORMAT_P010 | DXGI_FORMAT_P016 => {
            let cw = w.div_ceil(2) * 2;
            if !keep_depth {
                // the high byte of each sample
                let mut luma = Vec::with_capacity(w * h);
                for r in y..y + h {
                    luma.extend(row(r)[x * 2..(x + w) * 2].as_chunks::<2>().0.iter().map(|s| s[1]));
                }
                let mut chroma = Vec::with_capacity(cw * h.div_ceil(2));
                for r in y / 2..(y + h).div_ceil(2) {
                    chroma.extend(row(height + r)[x * 2..(x + cw) * 2].as_chunks::<2>().0.iter().map(|s| s[1]));
                }
                return Ok(CpuImage {
                    width: w as u32,
                    height: h as u32,
                    format: PixelFormat::Nv12,
                    planes: vec![
                        Plane { data: Bytes::from(luma), stride: w },
                        Plane { data: Bytes::from(chroma), stride: cw },
                    ],
                });
            }
            let mut luma = Vec::with_capacity(w * h * 2);
            for r in y..y + h {
                luma.extend_from_slice(&row(r)[x * 2..(x + w) * 2]);
            }
            let mut chroma = Vec::with_capacity(cw * 2 * h.div_ceil(2));
            for r in y / 2..(y + h).div_ceil(2) {
                chroma.extend_from_slice(&row(height + r)[x * 2..(x + cw) * 2]);
            }
            Ok(CpuImage {
                width: w as u32,
                height: h as u32,
                format: PixelFormat::P010,
                planes: vec![
                    Plane { data: Bytes::from(luma), stride: w * 2 },
                    Plane { data: Bytes::from(chroma), stride: cw * 2 },
                ],
            })
        }
        DXGI_FORMAT_YUY2 | DXGI_FORMAT_Y210 | DXGI_FORMAT_Y216 => {
            // packed 4:2:2: Y0 U Y1 V, 8-bit or 16-bit (data in the high bits)
            let wide = format != DXGI_FORMAT_YUY2;
            let depth = if !wide || !keep_depth {
                8
            } else if format == DXGI_FORMAT_Y210 {
                10
            } else {
                16
            };
            let cw = w.div_ceil(2);
            let mut planes = [Vec::new(), Vec::new(), Vec::new()];
            for r in y..y + h {
                let line = row(r);
                let sample = |i: usize| -> u16 {
                    if wide { u16::from_le_bytes([line[i * 2], line[i * 2 + 1]]) } else { (line[i] as u16) << 8 }
                };
                for px in 0..w {
                    planes[0].push(sample((x + px) * 2));
                }
                for c in 0..cw {
                    let base = (x / 2 + c) * 4;
                    planes[1].push(sample(base + 1));
                    planes[2].push(sample(base + 3));
                }
            }
            Ok(planar(planes, [w, cw, cw], w as u32, h as u32, depth, (1, 0)))
        }
        DXGI_FORMAT_AYUV => {
            // V U Y A bytes
            let mut planes = [Vec::new(), Vec::new(), Vec::new()];
            for r in y..y + h {
                for px in row(r)[x * 4..(x + w) * 4].as_chunks::<4>().0 {
                    planes[0].push((px[2] as u16) << 8);
                    planes[1].push((px[1] as u16) << 8);
                    planes[2].push((px[0] as u16) << 8);
                }
            }
            Ok(planar(planes, [w, w, w], w as u32, h as u32, 8, (0, 0)))
        }
        DXGI_FORMAT_Y410 => {
            // U in bits 0-9, Y in 10-19, V in 20-29
            let depth = if keep_depth { 10 } else { 8 };
            let mut planes = [Vec::new(), Vec::new(), Vec::new()];
            for r in y..y + h {
                for px in row(r)[x * 4..(x + w) * 4].as_chunks::<4>().0 {
                    let v = u32::from_le_bytes([px[0], px[1], px[2], px[3]]);
                    planes[0].push((((v >> 10) & 0x3ff) as u16) << 6);
                    planes[1].push(((v & 0x3ff) as u16) << 6);
                    planes[2].push((((v >> 20) & 0x3ff) as u16) << 6);
                }
            }
            Ok(planar(planes, [w, w, w], w as u32, h as u32, depth, (0, 0)))
        }
        DXGI_FORMAT_Y416 => {
            // U, Y, V, A as 16-bit
            let depth = if keep_depth { 16 } else { 8 };
            let mut planes = [Vec::new(), Vec::new(), Vec::new()];
            for r in y..y + h {
                for px in row(r)[x * 8..(x + w) * 8].as_chunks::<8>().0 {
                    let s = |i: usize| u16::from_le_bytes([px[i * 2], px[i * 2 + 1]]);
                    planes[0].push(s(1));
                    planes[1].push(s(0));
                    planes[2].push(s(2));
                }
            }
            Ok(planar(planes, [w, w, w], w as u32, h as u32, depth, (0, 0)))
        }
        _ => Err(Error::NoDecoder(format!("a picture in DXGI format {}", format.0))),
    }
}

/// Planar Y, Cb, Cr from samples with their data in the high bits, at `depth` bits (one byte
/// per sample at 8; two, little-endian, in the low bits otherwise).
fn planar(planes: [Vec<u16>; 3], widths: [usize; 3], width: u32, height: u32, depth: u8, shift: (u8, u8)) -> CpuImage {
    let out = planes
        .into_iter()
        .zip(widths)
        .map(|(p, w)| {
            if depth == 8 {
                Plane { data: Bytes::from(p.iter().map(|s| (s >> 8) as u8).collect::<Vec<u8>>()), stride: w }
            } else {
                let down = 16 - depth as u32;
                Plane {
                    data: Bytes::from(p.iter().flat_map(|s| (s >> down).to_le_bytes()).collect::<Vec<u8>>()),
                    stride: w * 2,
                }
            }
        })
        .collect();
    CpuImage { width, height, format: PixelFormat::Yuv { depth, chroma_shift: shift }, planes: out }
}
