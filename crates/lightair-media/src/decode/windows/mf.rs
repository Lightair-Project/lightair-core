//! Media Foundation's decoder transforms, the fallback after Lightair's own Direct3D 11
//! decoding: H.264, HEVC (when Microsoft's extension is installed), VP9, AV1, MPEG-2 and MJPEG.
//!
//! Lightair's packets go in as `IMFSample`s (H.264 and HEVC as Annex B, the parameter sets put
//! before each sync sample), never through the source reader. A transform that works on
//! Direct3D 11 gets an `IMFDXGIDeviceManager` on the decoding device; its pictures are copied
//! out of its surfaces into textures of their own, as Lightair's own decoder does. A transform
//! without Direct3D gives pictures in memory. Pictures come out in presentation order; their
//! times are mapped back to the packets'.

use std::collections::{BTreeMap, VecDeque};
use std::mem::ManuallyDrop;
use std::sync::Arc;

use bytes::Bytes;
use windows::Win32::Graphics::Direct3D11::{D3D11_TEXTURE2D_DESC, ID3D11Texture2D};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_FORMAT_P010};
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFDXGIBuffer, IMFDXGIDeviceManager, IMFMediaType, IMFSample, IMFTransform, MF_E_NOTACCEPTING,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_SIZE,
    MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_SA_D3D11_AWARE, MF_VERSION, MFCreateDXGIDeviceManager, MFCreateMediaType,
    MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video, MFSTARTUP_FULL, MFSampleExtension_CleanPoint, MFShutdown,
    MFStartup, MFT_CATEGORY_VIDEO_DECODER, MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT,
    MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MFTEnumEx,
    MFVideoFormat_AV1, MFVideoFormat_H264, MFVideoFormat_HEVC, MFVideoFormat_MJPG, MFVideoFormat_MPEG2,
    MFVideoFormat_NV12, MFVideoFormat_P010, MFVideoFormat_VP90,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree};
use windows::core::{GUID, Interface};

use super::Pool;
use super::d3d11::picture_colour;
use super::device::{Device, device, platform, to_cpu};
use crate::decode::dxva::Rect;
use crate::decode::dxva::nal::{self, Framing};
use crate::decode::{Image, Pixels, VideoDecoder, VideoFrame, VideoOptions};
use crate::packet::{Codec, Colour, Packet, Track};
use crate::time::Timebase;
use crate::{Error, Result};

/// Media Foundation started for as long as a decoder lives.
pub(crate) struct Mf;

impl Mf {
    pub(crate) fn start() -> Result<Mf> {
        // S_FALSE (already) and RPC_E_CHANGED_MODE (a single-threaded apartment) both leave the
        // thread able to use Media Foundation
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) }.map_err(platform("Media Foundation wouldn't start"))?;
        Ok(Mf)
    }
}

impl Drop for Mf {
    fn drop(&mut self) {
        let _ = unsafe { MFShutdown() };
    }
}

/// The first synchronous transform of `category` that takes `subtype` of `major`.
pub(crate) fn transform(category: GUID, major: GUID, subtype: GUID) -> Option<IMFTransform> {
    let input = MFT_REGISTER_TYPE_INFO { guidMajorType: major, guidSubtype: subtype };
    let mut array: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    unsafe {
        MFTEnumEx(
            category,
            MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&input),
            None,
            &mut array,
            &mut count,
        )
    }
    .ok()?;
    if array.is_null() {
        return None;
    }
    let mut found = None;
    for i in 0..count as usize {
        // each element's reference moves out of the array, which is then freed
        let Some(activate) = (unsafe { std::ptr::read(array.add(i)) }) else { continue };
        if found.is_none() {
            found = unsafe { activate.ActivateObject::<IMFTransform>() }.ok();
        }
    }
    unsafe { CoTaskMemFree(Some(array as *const _)) };
    found
}

/// A sample holding `bytes` at `time` (100 ns units).
pub(crate) fn memory_sample(bytes: &[u8], time: i64, duration: i64) -> Result<IMFSample> {
    let what = "Media Foundation wouldn't take a packet";
    unsafe {
        let buffer = MFCreateMemoryBuffer(bytes.len().max(1) as u32).map_err(platform(what))?;
        let mut at: *mut u8 = std::ptr::null_mut();
        buffer.Lock(&mut at, None, None).map_err(platform(what))?;
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), at, bytes.len());
        buffer.Unlock().map_err(platform(what))?;
        buffer.SetCurrentLength(bytes.len() as u32).map_err(platform(what))?;
        let sample = MFCreateSample().map_err(platform(what))?;
        sample.AddBuffer(&buffer).map_err(platform(what))?;
        let _ = sample.SetSampleTime(time);
        if duration > 0 {
            let _ = sample.SetSampleDuration(duration);
        }
        Ok(sample)
    }
}

/// What `ProcessOutput` gave.
pub(crate) enum Output {
    Sample(IMFSample),
    NeedMore,
    StreamChange,
}

/// One `ProcessOutput` on stream 0, giving the transform a sample to fill when it doesn't
/// make its own.
pub(crate) fn process_output(mft: &IMFTransform) -> Result<Output> {
    let info = unsafe { mft.GetOutputStreamInfo(0) }.map_err(platform("Media Foundation's decoder has no output"))?;
    let provides =
        info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32 != 0;
    let given = if provides {
        None
    } else {
        let s = memory_sample(&vec![0u8; info.cbSize.max(4096) as usize], 0, 0)?;
        // the buffer is empty until the transform writes it
        if let Ok(b) = unsafe { s.GetBufferByIndex(0) } {
            let _ = unsafe { b.SetCurrentLength(0) };
        }
        Some(s)
    };
    let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
        dwStreamID: 0,
        pSample: ManuallyDrop::new(given),
        dwStatus: 0,
        pEvents: ManuallyDrop::new(None),
    }];
    let mut status = 0u32;
    let result = unsafe { mft.ProcessOutput(0, &mut buffers, &mut status) };
    let [buffer] = buffers;
    let sample = ManuallyDrop::into_inner(buffer.pSample);
    drop(ManuallyDrop::into_inner(buffer.pEvents));
    match result {
        Ok(()) => Ok(sample.map_or(Output::NeedMore, Output::Sample)),
        Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(Output::NeedMore),
        Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => Ok(Output::StreamChange),
        Err(e) => Err(platform("Media Foundation's decoder failed")(e)),
    }
}

/// Media Foundation's input subtype for a video codec.
fn subtype(codec: &Codec) -> Option<GUID> {
    Some(match codec {
        Codec::H264 => MFVideoFormat_H264,
        Codec::Hevc => MFVideoFormat_HEVC,
        Codec::Vp9 => MFVideoFormat_VP90,
        Codec::Av1 => MFVideoFormat_AV1,
        Codec::Mpeg2 => MFVideoFormat_MPEG2,
        Codec::Mjpeg => MFVideoFormat_MJPG,
        _ => return None,
    })
}

/// 100 ns units for a time in `timebase`.
fn to_hns(ts: i64, timebase: Timebase) -> i64 {
    timebase.rescale(ts, Timebase::per_second(10_000_000))
}

/// The parameter sets of an `avcC`/`hvcC` record and its NAL length size.
fn parameter_sets(codec: &Codec, config: &[u8]) -> (Vec<Bytes>, Framing) {
    if config.is_empty() {
        return (Vec::new(), Framing::AnnexB);
    }
    match codec {
        Codec::H264 => crate::headers::h264::parse_avcc(config).map_or((Vec::new(), Framing::AnnexB), |c| {
            (c.sps.iter().chain(c.pps.iter()).cloned().collect(), Framing::Length(c.nal_length_size))
        }),
        Codec::Hevc => crate::headers::hevc::parse_hvcc(config).map_or((Vec::new(), Framing::AnnexB), |c| {
            let sets = c
                .arrays
                .iter()
                .filter(|a| matches!(a.nal_type, 32..=34))
                .flat_map(|a| a.units.iter().cloned())
                .collect();
            (sets, Framing::Length(c.nal_length_size))
        }),
        _ => (Vec::new(), Framing::AnnexB),
    }
}

/// A Media Foundation decoder transform for a video track.
pub struct MfVideoDecoder {
    name: String,
    _mf: Mf,
    mft: IMFTransform,
    _manager: Option<IMFDXGIDeviceManager>,
    device: Option<Arc<Device>>,
    pool: Arc<Pool>,
    staging: Option<ID3D11Texture2D>,
    options: VideoOptions,
    timebase: Timebase,
    codec: Codec,
    /// H.264/HEVC: parameter sets put before each sync sample, and how packets carry units.
    sets: Vec<Bytes>,
    framing: Framing,
    /// Input times (100 ns) to the packets' times and durations.
    times: BTreeMap<i64, (i64, i64)>,
    colour: Colour,
    visible: Rect,
    /// The output's frame size, stride and whether it is 10-bit.
    frame: (u32, u32, u32, bool),
    ready: VecDeque<VideoFrame>,
}

// SAFETY: the transform is used from one thread at a time; COM objects here are free-threaded.
unsafe impl Send for MfVideoDecoder {}

/// A Media Foundation decoder for the track.
pub fn open(track: &Track, options: VideoOptions) -> Result<Box<dyn VideoDecoder>> {
    let sub = subtype(&track.codec).ok_or_else(|| Error::NoDecoder(track.codec.name()))?;
    let video = track.video.as_ref().ok_or_else(|| Error::Invalid("a video track without a picture".into()))?;
    // Pictures come out of here as NV12 or P010: 4:2:0 without alpha. Microsoft's decoders take
    // 4:2:2, 4:4:4, monochrome AV1 and VP9 with alpha all the same and give wrong pictures, none,
    // or errors (the alpha dropped); the software decoders take those.
    let monochrome =
        track.codec == Codec::Av1 && crate::headers::av1::parse_av1c(&track.config).is_some_and(|c| c.monochrome);
    if video.chroma_shift != (1, 1) || video.alpha || monochrome {
        let name = track.codec.name();
        return Err(Error::NoDecoder(if video.alpha {
            format!("{name} with alpha")
        } else if monochrome {
            format!("monochrome {name}")
        } else {
            format!("{name} in 4:2:2 or 4:4:4")
        }));
    }
    let mf = Mf::start()?;
    let mft = transform(MFT_CATEGORY_VIDEO_DECODER, MFMediaType_Video, sub)
        .ok_or_else(|| Error::NoDecoder(track.codec.name()))?;
    // the decoding device, when the transform works on Direct3D 11
    let mut manager = None;
    let mut dev = None;
    let aware = unsafe { mft.GetAttributes() }.and_then(|a| unsafe { a.GetUINT32(&MF_SA_D3D11_AWARE) }).unwrap_or(0);
    if options.gpu && aware != 0 {
        match device().and_then(|d| {
            let mut token = 0u32;
            let mut m = None;
            unsafe { MFCreateDXGIDeviceManager(&mut token, &mut m) }
                .map_err(platform("Media Foundation wouldn't share the decoding device"))?;
            let m = m.ok_or_else(|| Error::Invalid("no device manager".into()))?;
            unsafe { m.ResetDevice(&d.device, token) }
                .map_err(platform("Media Foundation wouldn't share the decoding device"))?;
            unsafe { mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, m.as_raw() as usize) }
                .map_err(platform("Media Foundation's decoder wouldn't take the decoding device"))?;
            Ok((m, d))
        }) {
            Ok((m, d)) => {
                manager = Some(m);
                dev = Some(d);
            }
            Err(e) => tracing::debug!("Media Foundation's decoder decodes in memory: {e}"),
        }
    }
    let what = "Media Foundation's decoder refused the stream";
    unsafe {
        let input: IMFMediaType = MFCreateMediaType().map_err(platform(what))?;
        input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(platform(what))?;
        input.SetGUID(&MF_MT_SUBTYPE, &sub).map_err(platform(what))?;
        input.SetUINT64(&MF_MT_FRAME_SIZE, (video.width as u64) << 32 | video.height as u64).map_err(platform(what))?;
        mft.SetInputType(0, &input, 0).map_err(platform(what))?;
    }
    let (sets, framing) = parameter_sets(&track.codec, &track.config);
    let mut d = MfVideoDecoder {
        name: format!("Media Foundation {}", track.codec.name()),
        _mf: mf,
        mft,
        _manager: manager,
        device: dev,
        pool: Pool::new(),
        staging: None,
        options,
        timebase: track.timebase,
        codec: track.codec.clone(),
        sets,
        framing,
        times: BTreeMap::new(),
        colour: video.colour,
        visible: Rect { x: 0, y: 0, width: video.width, height: video.height },
        frame: (video.width, video.height, video.width, false),
        ready: VecDeque::new(),
    };
    d.choose_output(options.keep_depth && video.bit_depth > 8)?;
    unsafe {
        let _ = d.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
        let _ = d.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
    }
    Ok(Box::new(d))
}

impl MfVideoDecoder {
    /// Picks NV12 (or P010 for deep pictures) among the transform's outputs.
    fn choose_output(&mut self, deep: bool) -> Result<()> {
        let wanted =
            if deep { [MFVideoFormat_P010, MFVideoFormat_NV12] } else { [MFVideoFormat_NV12, MFVideoFormat_P010] };
        let mut types = Vec::new();
        for i in 0..64 {
            let Ok(t) = (unsafe { self.mft.GetOutputAvailableType(0, i) }) else { break };
            types.push(t);
        }
        let pick = wanted
            .iter()
            .find_map(|w| types.iter().find(|t| unsafe { t.GetGUID(&MF_MT_SUBTYPE) }.is_ok_and(|g| g == *w)))
            .or(types.first())
            .ok_or_else(|| Error::NoDecoder(self.codec.name()))?;
        unsafe { self.mft.SetOutputType(0, pick, 0) }
            .map_err(platform("Media Foundation's decoder refused its own output"))?;
        let size = unsafe { pick.GetUINT64(&MF_MT_FRAME_SIZE) }.unwrap_or(0);
        let (w, h) = ((size >> 32) as u32, size as u32);
        let ten = unsafe { pick.GetGUID(&MF_MT_SUBTYPE) }.is_ok_and(|g| g == MFVideoFormat_P010);
        let stride = unsafe { pick.GetUINT32(&MF_MT_DEFAULT_STRIDE) }.unwrap_or(w * if ten { 2 } else { 1 });
        if w > 0 && h > 0 {
            self.frame = (w, h, stride, ten);
        }
        Ok(())
    }

    /// The packet's data as the transform takes it.
    fn input(&self, packet: &Packet) -> Vec<u8> {
        if !matches!(self.codec, Codec::H264 | Codec::Hevc) || self.framing == Framing::AnnexB {
            return packet.data.to_vec();
        }
        let mut out = Vec::with_capacity(packet.data.len() + 64);
        if packet.keyframe {
            for s in &self.sets {
                out.extend_from_slice(&[0, 0, 0, 1]);
                out.extend_from_slice(s);
            }
        }
        for unit in nal::units(&packet.data, self.framing) {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(unit);
        }
        out
    }

    /// Takes every picture the transform has ready.
    fn drain(&mut self) -> Result<()> {
        for _ in 0..64 {
            match process_output(&self.mft)? {
                Output::NeedMore => return Ok(()),
                Output::StreamChange => self.choose_output(self.frame.3)?,
                Output::Sample(s) => match self.frame_of(&s) {
                    Ok(Some(f)) => self.ready.push_back(f),
                    Ok(None) => {}
                    Err(e) => tracing::warn!("{}: a decoded picture was lost: {e}", self.name),
                },
            }
        }
        Ok(())
    }

    fn frame_of(&mut self, sample: &IMFSample) -> Result<Option<VideoFrame>> {
        let time = unsafe { sample.GetSampleTime() }.unwrap_or(0);
        // the packet whose time is nearest
        let key = {
            let after = self.times.range(time..).next().map(|(k, _)| *k);
            let before = self.times.range(..time).next_back().map(|(k, _)| *k);
            match (before, after) {
                (Some(b), Some(a)) => Some(if time - b <= a - time { b } else { a }),
                (b, a) => a.or(b),
            }
        };
        let (pts, duration) = match key.and_then(|k| self.times.remove(&k)) {
            Some(t) => t,
            None => (self.timebase_from_hns(time), 0),
        };
        let buffer = unsafe { sample.GetBufferByIndex(0) }.map_err(platform("a decoded picture without a buffer"))?;
        let colour = picture_colour(self.colour, Colour::UNSPECIFIED);
        let (fw, fh, stride, ten) = self.frame;
        let visible =
            Rect { x: 0, y: 0, width: self.visible.width.min(fw).max(1), height: self.visible.height.min(fh).max(1) };
        if let (Ok(dxgi), Some(d)) = (buffer.cast::<IMFDXGIBuffer>(), self.device.clone()) {
            let mut raw: *mut core::ffi::c_void = std::ptr::null_mut();
            unsafe { dxgi.GetResource(&ID3D11Texture2D::IID, &mut raw) }
                .map_err(platform("a decoded picture's texture can't be read"))?;
            let texture = unsafe { ID3D11Texture2D::from_raw(raw) };
            let slice = unsafe { dxgi.GetSubresourceIndex() }.unwrap_or(0);
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            unsafe { texture.GetDesc(&mut desc) };
            let pixels = if self.options.gpu {
                Pixels::D3d11(d.copy_out(&self.pool, &texture, slice, desc.Width, desc.Height, desc.Format, visible)?)
            } else {
                Pixels::Cpu(d.read_back(
                    &mut self.staging,
                    &texture,
                    slice,
                    desc.Width,
                    desc.Height,
                    desc.Format,
                    visible,
                    self.options.keep_depth,
                )?)
            };
            return Ok(Some(VideoFrame {
                pts,
                duration,
                image: Image { pixels, colour, width: visible.width, height: visible.height },
            }));
        }
        // in memory: NV12 or P010 rows of `stride` bytes
        let mut at: *mut u8 = std::ptr::null_mut();
        let mut len = 0u32;
        unsafe { buffer.Lock(&mut at, None, Some(&mut len)) }.map_err(platform("a decoded picture can't be read"))?;
        let data = unsafe { std::slice::from_raw_parts(at, len as usize) };
        let need = stride as usize * fh as usize * 3 / 2;
        let image = if data.len() >= need {
            to_cpu(
                data,
                stride as usize,
                fh as usize,
                if ten { DXGI_FORMAT_P010 } else { DXGI_FORMAT_NV12 },
                visible,
                self.options.keep_depth,
            )
        } else {
            Err(Error::Invalid("a decoded picture shorter than its size".into()))
        };
        let _ = unsafe { buffer.Unlock() };
        let image = image?;
        Ok(Some(VideoFrame {
            pts,
            duration,
            image: Image { pixels: Pixels::Cpu(image), colour, width: visible.width, height: visible.height },
        }))
    }

    fn timebase_from_hns(&self, hns: i64) -> i64 {
        Timebase::per_second(10_000_000).rescale(hns, self.timebase)
    }
}

impl VideoDecoder for MfVideoDecoder {
    fn name(&self) -> &str {
        &self.name
    }

    fn send(&mut self, packet: &Packet) -> Result<()> {
        let data = self.input(packet);
        let time = to_hns(packet.pts, self.timebase);
        let sample = memory_sample(&data, time, to_hns(packet.duration, self.timebase))?;
        if packet.keyframe {
            let _ = unsafe { sample.SetUINT32(&MFSampleExtension_CleanPoint, 1) };
        }
        self.times.insert(time, (packet.pts, packet.duration));
        let mut result = unsafe { self.mft.ProcessInput(0, &sample, 0) };
        if result.as_ref().is_err_and(|e| e.code() == MF_E_NOTACCEPTING) {
            self.drain()?;
            result = unsafe { self.mft.ProcessInput(0, &sample, 0) };
        }
        if let Err(e) = result {
            self.times.remove(&time);
            tracing::warn!("{}: a frame couldn't be decoded, skipped: {e}", self.name);
        }
        self.drain()?;
        // times of packets that never came back are dropped once far behind
        while self.times.len() > 64 {
            self.times.pop_first();
        }
        Ok(())
    }

    fn receive(&mut self) -> Result<Option<VideoFrame>> {
        Ok(self.ready.pop_front())
    }

    fn flush(&mut self) -> Result<()> {
        unsafe { self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0) }
            .map_err(platform("Media Foundation's decoder wouldn't finish"))?;
        self.drain()?;
        self.times.clear();
        Ok(())
    }

    fn reset(&mut self) -> Result<()> {
        let _ = unsafe { self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0) };
        self.times.clear();
        self.ready.clear();
        Ok(())
    }
}
