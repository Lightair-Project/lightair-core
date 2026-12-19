//! H.264 in software on Windows: Microsoft's H.264 encoder transform, which comes with Windows
//! (its patent licence with it), fed 4:2:0 pictures from memory. What a PC without a hardware
//! encoder streams and records with.
//!
//! The transform is synchronous: [`SoftwareH264::encode`] gives it a picture on the caller's
//! thread and hands what it has made to the sink before returning. Pictures come as
//! [`Frame`]s (the software encoders' own type: NV12, I420, or BGRA converted on the CPU with
//! the settings' matrix) and go in as NV12. Its packets are what the hardware encoders make:
//! length-prefixed NAL units without parameter sets, the stream's format (`avcC`) on the first
//! picture and whenever the sets change.
//!
//! It follows the settings' rate control (constant bitrate, peak-constrained variable bitrate
//! under the ceiling, or constant quality), keyframe interval, B-frames (`allow_reordering`, as many
//! as `bframes`, else two), profile and level. Bitrate changes apply from the next picture.

use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use parking_lot::Mutex;
use windows::Win32::Media::MediaFoundation::{
    CLSID_MSH264EncoderMFT, CODECAPI_AVEncCommonBufferSize, CODECAPI_AVEncCommonMaxBitRate,
    CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonQuality, CODECAPI_AVEncCommonQualityVsSpeed,
    CODECAPI_AVEncCommonRateControlMode, CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize,
    CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode, ICodecAPI, IMFMediaType, IMFTransform,
    MF_E_NOTACCEPTING, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_MT_AVG_BITRATE,
    MF_MT_DEFAULT_STRIDE, MF_MT_MPEG_SEQUENCE_HEADER, MF_MT_MPEG2_LEVEL, MF_MT_MPEG2_PROFILE, MFMediaType_Video,
    MFSampleExtension_CleanPoint, MFSampleExtension_DecodeTimestamp, MFT_MESSAGE_COMMAND_DRAIN,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_END_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFVideoFormat_H264, MFVideoFormat_NV12, eAVEncCommonRateControlMode_CBR,
    eAVEncCommonRateControlMode_PeakConstrainedVBR, eAVEncCommonRateControlMode_Quality,
    eAVEncCommonRateControlMode_UnconstrainedVBR, eAVEncH264VProfile_Base, eAVEncH264VProfile_High,
    eAVEncH264VProfile_Main,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::core::Interface;

use super::mf::{self, Runtime, platform, set_bool, set_u32};
use super::video::{describe_picture, level_code, media_type};
use crate::Error;
use crate::encoder::{EncodedVideo, VideoEncode, VideoOutput, VideoSettings, VideoSink, frame_ns, keyframe_frames};
use crate::format::{H264Profile, VideoCodec, VideoFormat};
use crate::nal::{self, NalLayout};
use crate::software::vp9::{Frame, Scratch, prepare};

/// B-frames when reordering is allowed and the settings don't say how many.
const DEFAULT_BFRAMES: u32 = 2;

/// What the encoder works with, one picture at a time.
struct Inner {
    transform: IMFTransform,
    codec: ICodecAPI,
    input_id: u32,
    output_id: u32,
    output_size: u32,
    provides_samples: bool,
    /// B-frames it took.
    bframes: u32,
    scratch: Scratch,
    nv12: Vec<u8>,
    /// The next picture's time on the transform's own clock (one frame apart, so its rate
    /// control sees an even rate), and each picture's program time by that time.
    next_hns: i64,
    times: VecDeque<(i64, i64)>,
    /// The program times in the order pictures went in: decode times when the transform
    /// doesn't say.
    order: VecDeque<i64>,
    format: Option<(Vec<Vec<u8>>, Arc<VideoFormat>)>,
    finished: bool,
    _runtime: Runtime,
}

// The transform is used under the encoder's lock only, from any thread of the multithreaded
// apartment (Microsoft's encoder is free-threaded).
unsafe impl Send for Inner {}

/// Microsoft's H.264 encoder (software), fed pictures from memory.
pub struct SoftwareH264 {
    inner: Mutex<Inner>,
    sink: Mutex<VideoSink>,
    settings: VideoSettings,
    bitrate_kbps: AtomicU32,
    keyframe_wanted: AtomicBool,
    packets: AtomicU64,
}

fn mode_of(settings: &VideoSettings) -> &'static str {
    match (settings.quality, settings.constant_bitrate) {
        (Some(_), _) => "constant quality",
        (None, true) => "constant bitrate",
        (None, false) => "variable bitrate",
    }
}

impl SoftwareH264 {
    /// The encoder for `settings` (H.264, even size); pictures go to `sink` on the thread that
    /// calls [`SoftwareH264::encode`] or [`SoftwareH264::finish`].
    pub fn new(settings: VideoSettings, sink: VideoSink) -> Result<SoftwareH264, Error> {
        if settings.codec != VideoCodec::H264 {
            return Err(Error::Unsupported(format!(
                "the software encoder makes H.264 only, not {}",
                settings.codec.name()
            )));
        }
        if settings.width == 0
            || settings.height == 0
            || !settings.width.is_multiple_of(2)
            || !settings.height.is_multiple_of(2)
        {
            return Err(Error::Unsupported(format!("{}×{} isn't an even size", settings.width, settings.height)));
        }
        let runtime = Runtime::start()?;
        let starts = "Windows' H.264 encoder wouldn't start (a Windows N edition without the Media Feature Pack?)";
        let transform: IMFTransform = unsafe { CoCreateInstance(&CLSID_MSH264EncoderMFT, None, CLSCTX_INPROC_SERVER) }
            .map_err(platform(starts))?;
        let codec: ICodecAPI = transform.cast().map_err(platform("Windows' H.264 encoder has no codec properties"))?;
        let (input_id, output_id) = mf::stream_ids(&transform);
        let kbps = settings.bitrate_kbps.max(1);
        let bps = kbps.saturating_mul(1000);

        // what it reads when its types are set: B-frames, rate control, keyframe interval
        let wanted_b = if settings.allow_reordering && settings.h264_profile != H264Profile::Baseline {
            settings.bframes.unwrap_or(DEFAULT_BFRAMES)
        } else {
            0
        };
        let bframes = if set_u32(&codec, &CODECAPI_AVEncMPVDefaultBPictureCount, wanted_b) { wanted_b } else { 0 };
        let live = settings.realtime && bframes == 0;
        set_bool(&codec, &CODECAPI_AVLowLatencyMode, live);
        set_u32(&codec, &CODECAPI_AVEncMPVGOPSize, keyframe_frames(&settings));
        match settings.quality {
            Some(q) => {
                set_u32(&codec, &CODECAPI_AVEncCommonRateControlMode, eAVEncCommonRateControlMode_Quality.0 as u32);
                set_u32(&codec, &CODECAPI_AVEncCommonQuality, (q.clamp(0.0, 1.0) * 100.0).round() as u32);
            }
            None if settings.constant_bitrate => {
                set_u32(&codec, &CODECAPI_AVEncCommonRateControlMode, eAVEncCommonRateControlMode_CBR.0 as u32);
                set_u32(&codec, &CODECAPI_AVEncCommonMeanBitRate, bps);
                // a one-second buffer: the rate holds over any second
                set_u32(&codec, &CODECAPI_AVEncCommonBufferSize, bps);
            }
            None => {
                let ceiling = settings.max_bitrate_kbps.unwrap_or(kbps * 3 / 2).max(kbps).saturating_mul(1000);
                let peak = eAVEncCommonRateControlMode_PeakConstrainedVBR.0 as u32;
                if !set_u32(&codec, &CODECAPI_AVEncCommonRateControlMode, peak) {
                    let free = eAVEncCommonRateControlMode_UnconstrainedVBR.0 as u32;
                    set_u32(&codec, &CODECAPI_AVEncCommonRateControlMode, free);
                }
                set_u32(&codec, &CODECAPI_AVEncCommonMeanBitRate, bps);
                set_u32(&codec, &CODECAPI_AVEncCommonMaxBitRate, ceiling);
                set_u32(&codec, &CODECAPI_AVEncCommonBufferSize, ceiling);
            }
        }
        // live: speed over quality, more so past 1080p30 (the processor has to keep up)
        let fps = settings.fps_num.max(1) as f64 / settings.fps_den.max(1) as f64;
        let pixel_rate = settings.width as f64 * settings.height as f64 * fps;
        let effort = match (settings.realtime, pixel_rate <= 1920.0 * 1080.0 * 30.0 * 1.01) {
            (false, _) => 80,
            (true, true) => 33,
            (true, false) => 0,
        };
        set_u32(&codec, &CODECAPI_AVEncCommonQualityVsSpeed, effort);

        // the output type first, then the input
        let what = "Windows' H.264 encoder didn't take the stream's format";
        let output = media_type(&MFMediaType_Video, &MFVideoFormat_H264)?;
        describe_picture(&output, &settings)?;
        let profile = match settings.h264_profile {
            H264Profile::Baseline => eAVEncH264VProfile_Base.0 as u32,
            H264Profile::Main => eAVEncH264VProfile_Main.0 as u32,
            H264Profile::High => eAVEncH264VProfile_High.0 as u32,
        };
        unsafe {
            output.SetUINT32(&MF_MT_AVG_BITRATE, bps).map_err(platform(what))?;
            output.SetUINT32(&MF_MT_MPEG2_PROFILE, profile).map_err(platform(what))?;
            if let Some(level) = level_code(&settings) {
                output.SetUINT32(&MF_MT_MPEG2_LEVEL, level).map_err(platform(what))?;
            }
            transform.SetOutputType(output_id, &output, 0).map_err(|e| {
                Error::Unsupported(format!(
                    "Windows' H.264 encoder can't make {}×{} at that profile (0x{:08X})",
                    settings.width,
                    settings.height,
                    e.code().0
                ))
            })?;
            let input: IMFMediaType = media_type(&MFMediaType_Video, &MFVideoFormat_NV12)?;
            describe_picture(&input, &settings)?;
            let _ = input.SetUINT32(&MF_MT_DEFAULT_STRIDE, settings.width);
            transform
                .SetInputType(input_id, &input, 0)
                .map_err(platform("Windows' H.264 encoder doesn't take NV12"))?;
            let start = "Windows' H.264 encoder wouldn't start streaming";
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0).map_err(platform(start))?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0).map_err(platform(start))?;
        }
        let (output_size, provides_samples) = match unsafe { transform.GetOutputStreamInfo(output_id) } {
            Ok(info) => (
                info.cbSize,
                info.dwFlags
                    & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32)
                    != 0,
            ),
            Err(_) => (0, false),
        };
        tracing::info!(
            width = settings.width,
            height = settings.height,
            kbps,
            bframes,
            rate = mode_of(&settings),
            "software H.264 encoder ready"
        );
        Ok(SoftwareH264 {
            inner: Mutex::new(Inner {
                transform,
                codec,
                input_id,
                output_id,
                output_size: output_size.max(settings.width * settings.height * 3 / 2),
                provides_samples,
                bframes,
                scratch: Scratch::default(),
                nv12: Vec::new(),
                next_hns: 0,
                times: VecDeque::new(),
                order: VecDeque::new(),
                format: None,
                finished: false,
                _runtime: runtime,
            }),
            sink: Mutex::new(sink),
            bitrate_kbps: AtomicU32::new(kbps),
            keyframe_wanted: AtomicBool::new(true),
            packets: AtomicU64::new(0),
            settings,
        })
    }

    pub fn settings(&self) -> &VideoSettings {
        &self.settings
    }

    /// Encodes `frame`, shown at `pts_ns`; a keyframe when `keyframe` or one was asked for.
    /// Pictures the encoder finished reach the sink before this returns.
    pub fn encode(&self, frame: Frame<'_>, pts_ns: i64, keyframe: bool) -> Result<(), Error> {
        mf::join_apartment();
        let force = keyframe | self.keyframe_wanted.swap(false, Ordering::AcqRel);
        let mut inner = self.inner.lock();
        let result = self.give(&mut inner, &frame, pts_ns, force);
        if result.is_err() && force {
            self.keyframe_wanted.store(true, Ordering::Release);
        }
        let outputs = result.and_then(|mut out| {
            self.take(&mut inner, &mut out)?;
            Ok(out)
        });
        drop(inner);
        self.send(outputs?);
        Ok(())
    }

    /// The picture in NV12 given to the transform (its output taken first when it's full).
    fn give(&self, inner: &mut Inner, frame: &Frame<'_>, pts_ns: i64, force: bool) -> Result<Vec<VideoOutput>, Error> {
        if inner.finished {
            return Err(Error::Invalid("the H.264 encoder was finished"));
        }
        let (w, h) = (self.settings.width as usize, self.settings.height as usize);
        let Inner { scratch, nv12, .. } = inner;
        nv12_from(frame, scratch, nv12, w, h, &self.settings)?;
        let duration = frame_ns(&self.settings) / 100;
        let hns = inner.next_hns;
        let sample = mf::memory_sample(&inner.nv12, hns, duration)?;
        if force {
            set_u32(&inner.codec, &CODECAPI_AVEncVideoForceKeyFrame, 1);
        }
        let mut out = Vec::new();
        loop {
            match unsafe { inner.transform.ProcessInput(inner.input_id, &sample, 0) } {
                Ok(()) => break,
                // full: take what it made, then give again
                Err(e) if e.code() == MF_E_NOTACCEPTING => {
                    if self.take(inner, &mut out)? == 0 {
                        return Err(Error::Platform {
                            what: "Windows' H.264 encoder took nothing",
                            status: e.code().0,
                        });
                    }
                }
                Err(e) => return Err(platform("Windows' H.264 encoder refused a picture")(e)),
            }
        }
        inner.next_hns += duration.max(1);
        inner.times.push_back((hns, pts_ns));
        inner.order.push_back(pts_ns);
        Ok(out)
    }

    /// Every picture the transform has ready; returns how many.
    fn take(&self, inner: &mut Inner, out: &mut Vec<VideoOutput>) -> Result<usize, Error> {
        let before = out.len();
        loop {
            let given = if inner.provides_samples { None } else { Some(mf::output_sample(inner.output_size)?) };
            let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: inner.output_id,
                pSample: ManuallyDrop::new(given),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            let result = unsafe { inner.transform.ProcessOutput(0, &mut buffers, &mut status) };
            let [buffer] = buffers;
            let sample = ManuallyDrop::into_inner(buffer.pSample);
            drop(ManuallyDrop::into_inner(buffer.pEvents));
            match result {
                Ok(()) => {}
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    unsafe {
                        let t = inner
                            .transform
                            .GetOutputAvailableType(inner.output_id, 0)
                            .map_err(platform("Windows' H.264 encoder changed its output and offered nothing"))?;
                        inner
                            .transform
                            .SetOutputType(inner.output_id, &t, 0)
                            .map_err(platform("Windows' H.264 encoder changed its output and refused it"))?;
                    }
                    continue;
                }
                Err(e) => return Err(platform("Windows' H.264 encoder failed a picture")(e)),
            }
            let Some(sample) = sample else { break };
            let bytes = mf::sample_bytes(&sample)?;
            if bytes.is_empty() {
                continue;
            }
            let hns = unsafe { sample.GetSampleTime() }.unwrap_or(0);
            let key = unsafe { sample.GetUINT32(&MFSampleExtension_CleanPoint) }.unwrap_or(0) != 0;
            let dts_hns = unsafe { sample.GetUINT64(&MFSampleExtension_DecodeTimestamp) }.ok().map(|v| v as i64);
            let pts_ns = match inner.times.iter().position(|&(t, _)| t == hns) {
                Some(at) => {
                    let (_, pts) = inner.times[at];
                    // pictures before this one that never came out are forgotten
                    inner.times.drain(..=at);
                    pts
                }
                None => inner.times.front().map_or(hns * 100, |&(_, p)| p),
            };
            let in_order = inner.order.pop_front();
            let dts_ns = match dts_hns {
                Some(d) => pts_ns - (hns - d).max(0) * 100,
                None if inner.bframes > 0 => {
                    in_order.unwrap_or(pts_ns) - inner.bframes as i64 * frame_ns(&self.settings)
                }
                None => pts_ns,
            }
            .min(pts_ns);
            let mut sets = nal::parameter_sets_in(&bytes, NalLayout::AnnexB, false);
            if sets.is_empty() && inner.format.is_none() {
                sets = sequence_header(inner);
            }
            let mut new_format = None;
            if !sets.is_empty() && inner.format.as_ref().is_none_or(|(known, _)| *known != sets) {
                let s = &self.settings;
                match VideoFormat::new(
                    VideoCodec::H264,
                    s.width,
                    s.height,
                    (s.fps_num, s.fps_den),
                    sets.clone(),
                    s.color,
                ) {
                    Ok(f) => {
                        let f = Arc::new(f);
                        inner.format = Some((sets, f.clone()));
                        new_format = Some(f);
                    }
                    Err(e) => tracing::warn!(error = %e, "the software H.264 encoder's parameter sets didn't parse"),
                }
            }
            if inner.format.is_none() {
                // nothing decodes without the parameter sets
                continue;
            }
            out.push(VideoOutput::Packet(EncodedVideo {
                data: nal::to_sample(&bytes, NalLayout::AnnexB, false),
                pts_ns,
                dts_ns,
                keyframe: key,
                codec: VideoCodec::H264,
                format: new_format,
            }));
        }
        Ok(out.len() - before)
    }

    fn send(&self, outputs: Vec<VideoOutput>) {
        if outputs.is_empty() {
            return;
        }
        let mut sink = self.sink.lock();
        for out in outputs {
            if matches!(out, VideoOutput::Packet(_)) {
                self.packets.fetch_add(1, Ordering::Relaxed);
            }
            sink(out);
        }
    }

    /// Encodes every picture still held; their packets reach the sink before this returns. No
    /// pictures may follow.
    pub fn finish(&self) -> Result<(), Error> {
        mf::join_apartment();
        let mut inner = self.inner.lock();
        if inner.finished {
            return Ok(());
        }
        inner.finished = true;
        unsafe {
            let _ = inner.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = inner.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
        }
        let mut out = Vec::new();
        let taken = self.take(&mut inner, &mut out);
        unsafe {
            let _ = inner.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
        }
        drop(inner);
        self.send(out);
        taken.map(|_| ())
    }

    pub fn request_keyframe(&self) {
        self.keyframe_wanted.store(true, Ordering::Release);
    }

    /// The average bitrate from the next picture on (the ceiling follows it).
    pub fn set_bitrate(&self, kbps: u32) {
        let kbps = kbps.max(1);
        self.bitrate_kbps.store(kbps, Ordering::Release);
        if self.settings.quality.is_some() {
            return;
        }
        mf::join_apartment();
        let inner = self.inner.lock();
        set_u32(&inner.codec, &CODECAPI_AVEncCommonMeanBitRate, kbps.saturating_mul(1000));
        if !self.settings.constant_bitrate {
            let ceiling = self.settings.max_bitrate_kbps.unwrap_or(kbps * 3 / 2).max(kbps).saturating_mul(1000);
            set_u32(&inner.codec, &CODECAPI_AVEncCommonMaxBitRate, ceiling);
        }
    }

    pub fn bitrate_kbps(&self) -> u32 {
        self.bitrate_kbps.load(Ordering::Acquire)
    }

    pub fn packets(&self) -> u64 {
        self.packets.load(Ordering::Relaxed)
    }
}

impl VideoEncode for SoftwareH264 {
    fn settings(&self) -> &VideoSettings {
        SoftwareH264::settings(self)
    }

    fn request_keyframe(&self) {
        SoftwareH264::request_keyframe(self)
    }

    fn set_bitrate(&self, kbps: u32) {
        SoftwareH264::set_bitrate(self, kbps)
    }

    fn bitrate_kbps(&self) -> u32 {
        SoftwareH264::bitrate_kbps(self)
    }

    fn using_hardware(&self) -> bool {
        false
    }

    fn packets(&self) -> u64 {
        SoftwareH264::packets(self)
    }

    fn flush(&self) {
        let _ = self.finish();
    }
}

/// The parameter sets the transform's output type carries (Annex B).
fn sequence_header(inner: &Inner) -> Vec<Vec<u8>> {
    let Ok(t) = (unsafe { inner.transform.GetOutputCurrentType(inner.output_id) }) else {
        return Vec::new();
    };
    let Ok(size) = (unsafe { t.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) }) else {
        return Vec::new();
    };
    let mut blob = vec![0u8; size as usize];
    if unsafe { t.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut blob, None) }.is_err() {
        return Vec::new();
    }
    nal::split(&blob, NalLayout::AnnexB).into_iter().map(<[u8]>::to_vec).collect()
}

/// `frame` as NV12 rows of exactly `w` bytes in `out` (BGRA converted with the settings'
/// matrix, limited range).
fn nv12_from(
    frame: &Frame<'_>,
    scratch: &mut Scratch,
    out: &mut Vec<u8>,
    w: usize,
    h: usize,
    settings: &VideoSettings,
) -> Result<(), Error> {
    let (cw, ch) = (w / 2, h / 2);
    out.resize(w * h + w * ch, 0);
    let (luma, chroma) = out.split_at_mut(w * h);
    if let Frame::Nv12 { y, uv, y_stride, uv_stride } = *frame {
        if y.len() < y_stride * (h - 1) + w || uv.len() < uv_stride * (ch - 1) + cw * 2 {
            return Err(Error::Invalid("an NV12 picture smaller than the encoder's"));
        }
        for r in 0..h {
            luma[r * w..r * w + w].copy_from_slice(&y[r * y_stride..r * y_stride + w]);
        }
        for r in 0..ch {
            chroma[r * w..r * w + w].copy_from_slice(&uv[r * uv_stride..r * uv_stride + w]);
        }
        return Ok(());
    }
    let p = prepare(frame, scratch, w, h, 8, &settings.color, false)?;
    let [y, u, v] = p.planes;
    let [ys, us, vs] = p.strides;
    for r in 0..h {
        luma[r * w..r * w + w].copy_from_slice(&y[r * ys..r * ys + w]);
    }
    for r in 0..ch {
        let row = &mut chroma[r * w..r * w + w];
        for x in 0..cw {
            row[2 * x] = u[r * us + x];
            row[2 * x + 1] = v[r * vs + x];
        }
    }
    Ok(())
}
