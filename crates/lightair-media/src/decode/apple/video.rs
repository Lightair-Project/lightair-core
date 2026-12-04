//! Video through a VideoToolbox decompression session.
//!
//! Packets become `CMSampleBuffer`s over the packet's own memory (no copy) and are decoded
//! asynchronously: [`VideoDecoder::send`] returns as soon as VideoToolbox has the frame, and
//! pictures arrive on VideoToolbox's thread. They come back in decode order; a picture is handed
//! out once no packet sent or still to come can be shown before it (every one sent with an
//! earlier presentation time has come back or failed, and the decode times say none to come
//! can), so [`VideoDecoder::receive`] yields presentation order with the least possible delay
//! and no reorder depth to guess. A frame that fails is logged and skipped; a session the system
//! invalidated (an iOS app sent to the background) is made again and decoding resumes at the
//! next sync sample.

use std::collections::{BTreeMap, HashMap};
use std::ffi::{c_int, c_void};
use std::panic::AssertUnwindSafe;
use std::ptr::{self, NonNull};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Once};
use std::time::Duration;

use bytes::Bytes;
use objc2_core_foundation::{CFBoolean, CFData, CFDictionary, CFNumber, CFRetained, CFString, CFType, Type};
use objc2_core_media::{
    CMBlockBuffer, CMBlockBufferCustomBlockSource, CMFormatDescription, CMSampleBuffer, CMSampleTimingInfo, CMTime,
    CMTimeFlags, CMVideoCodecType, CMVideoFormatDescriptionCreate, CMVideoFormatDescriptionCreateFromH264ParameterSets,
    CMVideoFormatDescriptionCreateFromHEVCParameterSets, kCMFormatDescriptionExtension_ColorPrimaries,
    kCMFormatDescriptionExtension_Depth, kCMFormatDescriptionExtension_FullRangeVideo,
    kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms, kCMFormatDescriptionExtension_TransferFunction,
    kCMFormatDescriptionExtension_YCbCrMatrix, kCMTimeInvalid, kCMVideoCodecType_AV1, kCMVideoCodecType_AppleProRes422,
    kCMVideoCodecType_AppleProRes422HQ, kCMVideoCodecType_AppleProRes422LT, kCMVideoCodecType_AppleProRes422Proxy,
    kCMVideoCodecType_AppleProRes4444, kCMVideoCodecType_AppleProRes4444XQ, kCMVideoCodecType_H264,
    kCMVideoCodecType_HEVC, kCMVideoCodecType_JPEG, kCMVideoCodecType_MPEG2Video, kCMVideoCodecType_MPEG4Video,
    kCMVideoCodecType_VP9,
};
use objc2_core_video::{
    CVColorPrimariesGetIntegerCodePointForString, CVColorPrimariesGetStringForIntegerCodePoint, CVImageBuffer,
    CVPixelBuffer, CVTransferFunctionGetIntegerCodePointForString, CVTransferFunctionGetStringForIntegerCodePoint,
    CVYCbCrMatrixGetIntegerCodePointForString, CVYCbCrMatrixGetStringForIntegerCodePoint,
    kCVImageBufferColorPrimariesKey, kCVImageBufferTransferFunctionKey, kCVImageBufferYCbCrMatrixKey,
    kCVPixelBufferIOSurfacePropertiesKey, kCVPixelBufferMetalCompatibilityKey, kCVPixelBufferPixelFormatTypeKey,
    kCVPixelFormatType_32BGRA, kCVPixelFormatType_64RGBAHalf, kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
    kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, kCVPixelFormatType_420YpCbCr10BiPlanarFullRange,
    kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange, kCVPixelFormatType_422YpCbCr10BiPlanarFullRange,
    kCVPixelFormatType_422YpCbCr10BiPlanarVideoRange, kCVPixelFormatType_4444AYpCbCr16,
};
use objc2_video_toolbox::{
    VTDecodeFrameFlags, VTDecodeInfoFlags, VTDecompressionOutputCallbackRecord, VTDecompressionSession,
    kVTInvalidSessionErr, kVTVideoDecoderMalfunctionErr,
};

use super::pixel::{PixelBufferRef, is_full_range};
use crate::decode::{Image, Pixels, VideoDecoder, VideoFrame, VideoOptions};
use crate::packet::{Codec, Colour, Packet, ProResKind, Track, VideoInfo};
use crate::time::Timebase;
use crate::{Error, Result};

/// Frames VideoToolbox may hold at once before [`VideoDecoder::send`] waits for one to come
/// back: enough to keep the media engine busy, few enough to bound the pictures held.
const MAX_IN_FLIGHT: usize = 12;

/// How long `send` waits for the decoder to return a frame before asking it to finish what it
/// holds, and how long in all before it gives up waiting.
const WAIT_STEP: Duration = Duration::from_millis(50);
const WAIT_LIMIT: Duration = Duration::from_secs(2);

/// Opens a decoder for `track`, or says why VideoToolbox can't decode it.
pub(super) fn open(track: &Track, options: VideoOptions) -> Result<Box<dyn VideoDecoder>> {
    let video = track.video.as_ref().ok_or_else(|| Error::Invalid("a video track without a picture".into()))?;
    let mut video = video.clone();
    video.alpha |= track.alpha_config.is_some() || (track.codec == Codec::Hevc && hvcc_has_alpha(&track.config));
    let video = &video;
    let codec = codec_type(&track.codec).ok_or_else(|| Error::NoDecoder(track.codec.name()))?;
    if video.alpha && track.codec == Codec::Vp9 {
        // VP9 alpha is a second VP9 stream per packet; the software decoder combines the two
        return Err(Error::NoDecoder(track.codec.name()));
    }
    register_decoders(codec);
    // WebM and Matroska VP9 carry no `vpcC`: the session waits for the first key frame
    let lazy_vp9 = track.codec == Codec::Vp9 && track.config.is_empty();
    let annex_b = matches!(track.codec, Codec::H264 | Codec::Hevc) && track.config.is_empty();
    let cv_format = output_format(&track.codec, video, options);
    let shared = Arc::new(Shared { state: Mutex::new(State::default()), changed: Condvar::new() });
    let mut decoder = AppleVideoDecoder {
        name: format!("VideoToolbox {}", track.codec.name()),
        codec: track.codec.clone(),
        timebase: track.timebase,
        track_colour: video.colour,
        colour: None,
        cv_format,
        options,
        annex_b,
        format: None,
        session: None,
        shared,
        seq: 0,
        need_sync: false,
        parameter_sets: ParameterSets::default(),
        lead: 0,
        lazy: lazy_vp9.then(|| Box::new((track.clone(), video.clone()))),
        fallback: None,
    };
    if !annex_b && !lazy_vp9 {
        let format = format_description(track, video, codec)?;
        decoder.start(format)?;
    }
    Ok(Box::new(decoder))
}

fn codec_type(codec: &Codec) -> Option<CMVideoCodecType> {
    Some(match codec {
        Codec::H264 => kCMVideoCodecType_H264,
        Codec::Hevc => kCMVideoCodecType_HEVC,
        Codec::Vp9 => kCMVideoCodecType_VP9,
        Codec::Av1 => kCMVideoCodecType_AV1,
        Codec::ProRes(k) => match k {
            ProResKind::Proxy => kCMVideoCodecType_AppleProRes422Proxy,
            ProResKind::Lt => kCMVideoCodecType_AppleProRes422LT,
            ProResKind::Standard => kCMVideoCodecType_AppleProRes422,
            ProResKind::Hq => kCMVideoCodecType_AppleProRes422HQ,
            ProResKind::P4444 => kCMVideoCodecType_AppleProRes4444,
            ProResKind::P4444Xq => kCMVideoCodecType_AppleProRes4444XQ,
        },
        Codec::Mpeg2 => kCMVideoCodecType_MPEG2Video,
        Codec::Mpeg4Part2 => kCMVideoCodecType_MPEG4Video,
        Codec::Mjpeg => kCMVideoCodecType_JPEG,
        _ => return None,
    })
}

/// `VTRegisterSupplementalVideoDecoderIfAvailable`, looked up when it's first needed: iOS has it
/// only from 26.2, and linking it by name would stop the app from launching on an older iOS.
/// Where the system lacks it, nothing is registered (VP9 and AV1 then decode in software).
fn register_supplemental(codec: CMVideoCodecType) {
    unsafe extern "C" {
        fn dlsym(handle: *mut c_void, symbol: *const std::ffi::c_char) -> *mut c_void;
    }
    /// `RTLD_DEFAULT` on Apple platforms: every image loaded in the process.
    const RTLD_DEFAULT: *mut c_void = -2isize as *mut c_void;
    let symbol = unsafe { dlsym(RTLD_DEFAULT, c"VTRegisterSupplementalVideoDecoderIfAvailable".as_ptr()) };
    if !symbol.is_null() {
        let register: unsafe extern "C-unwind" fn(CMVideoCodecType) = unsafe { std::mem::transmute(symbol) };
        unsafe { register(codec) };
    }
}

/// VP9 and AV1 decoders the system has but doesn't register by default; once per process.
fn register_decoders(codec: CMVideoCodecType) {
    static VP9: Once = Once::new();
    static AV1: Once = Once::new();
    if codec == kCMVideoCodecType_VP9 {
        VP9.call_once(|| register_supplemental(kCMVideoCodecType_VP9));
    } else if codec == kCMVideoCodecType_AV1 {
        AV1.call_once(|| register_supplemental(kCMVideoCodecType_AV1));
    }
}

/// ProRes decoders for professional workflows: only if the built-in decoder refused the
/// stream, since the call also lets third-party decoder extensions in.
#[cfg(target_os = "macos")]
fn register_professional() -> bool {
    static PRO: Once = Once::new();
    let first = !PRO.is_completed();
    PRO.call_once(|| unsafe { objc2_video_toolbox::VTRegisterProfessionalVideoWorkflowVideoDecoders() });
    first
}

#[cfg(not(target_os = "macos"))]
fn register_professional() -> bool {
    false
}

/// The pixel buffers asked of the decoder: the source's precision and alpha kept when
/// `keep_depth`, in a layout Metal samples directly.
fn output_format(codec: &Codec, video: &VideoInfo, options: VideoOptions) -> u32 {
    let full = video.colour.full_range || matches!(codec, Codec::Mjpeg);
    let deep = options.keep_depth && video.bit_depth > 8;
    let prores_4444 = matches!(codec, Codec::ProRes(ProResKind::P4444 | ProResKind::P4444Xq));
    if prores_4444 {
        // the decoder's own layout: 4:4:4 with alpha, 16-bit samples
        return if options.keep_depth { kCVPixelFormatType_4444AYpCbCr16 } else { kCVPixelFormatType_32BGRA };
    }
    if video.alpha {
        return if deep { kCVPixelFormatType_64RGBAHalf } else { kCVPixelFormatType_32BGRA };
    }
    match (deep, video.chroma_shift, full) {
        (true, (1, 0), false) => kCVPixelFormatType_422YpCbCr10BiPlanarVideoRange,
        (true, (1, 0), true) => kCVPixelFormatType_422YpCbCr10BiPlanarFullRange,
        (true, _, false) => kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange,
        (true, _, true) => kCVPixelFormatType_420YpCbCr10BiPlanarFullRange,
        (false, _, false) => kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
        (false, _, true) => kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
    }
}

/// Whether an `hvcC` record describes an alpha layer in the same track: an
/// `alpha_channel_info` SEI (payload 165) or a parameter set of a second layer among its NAL
/// units (how VideoToolbox's encoder writes HEVC with alpha, without an `lhvC`).
fn hvcc_has_alpha(hvcc: &[u8]) -> bool {
    let Some(&arrays) = hvcc.get(22) else {
        return false;
    };
    let mut o = 23;
    for _ in 0..arrays {
        let Some(head) = hvcc.get(o..o + 3) else {
            return false;
        };
        let kind = head[0] & 0x3f;
        let count = u16::from_be_bytes([head[1], head[2]]);
        o += 3;
        for _ in 0..count {
            let Some(len) = hvcc.get(o..o + 2).map(|l| u16::from_be_bytes([l[0], l[1]]) as usize) else {
                return false;
            };
            let Some(nal) = hvcc.get(o + 2..o + 2 + len) else {
                return false;
            };
            o += 2 + len;
            if nal.len() < 3 {
                continue;
            }
            let layer = ((nal[0] & 1) << 5) | (nal[1] >> 3);
            if matches!(kind, 33 | 34) && layer > 0 {
                return true;
            }
            if kind == 39 && sei_has(&nal[2..], 165) {
                return true;
            }
        }
    }
    false
}

/// Whether an SEI NAL unit's payloads (after its two-byte header) include `wanted` (emulation
/// prevention ignored: the types and sizes read here don't contain it in practice).
fn sei_has(mut b: &[u8], wanted: u32) -> bool {
    fn number(b: &mut &[u8]) -> Option<u32> {
        let mut v = 0u32;
        loop {
            let (&x, rest) = b.split_first()?;
            *b = rest;
            v += x as u32;
            if x != 0xff {
                return Some(v);
            }
        }
    }
    while b.first().is_some_and(|&x| x != 0x80) {
        let (Some(kind), Some(size)) = (number(&mut b), number(&mut b)) else {
            return false;
        };
        if kind == wanted {
            return true;
        }
        let Some(rest) = b.get(size as usize..) else {
            return false;
        };
        b = rest;
    }
    false
}

/// A frame sent and not yet back.
#[derive(Debug, Clone, Copy)]
struct Tag {
    pts: i64,
    duration: i64,
}

struct Decoded {
    duration: i64,
    buffer: CFRetained<CVPixelBuffer>,
}

#[derive(Default)]
struct State {
    /// Frames sent and not handed out yet (decoding, decoded or waiting), counted by `pts`.
    pending: BTreeMap<i64, u32>,
    /// Frames VideoToolbox has and hasn't returned, by the number sent with them.
    in_flight: HashMap<u64, Tag>,
    /// Pictures back from the decoder, by presentation time (then by order sent).
    decoded: BTreeMap<(i64, u64), Decoded>,
    /// The end of a run: everything decoded may go, whatever is missing before it.
    draining: bool,
    /// The decoder failed beyond one frame: the session is made again.
    broken: bool,
    /// Frames that failed, for the log.
    failed: u64,
    /// The latest presentation time a packet not sent yet could have: the last decode time sent,
    /// less the most a presentation time has come before its decode time. A picture at or before
    /// it, with nothing earlier still decoding, is next in presentation order.
    horizon: i64,
}

impl State {
    fn unpend(&mut self, pts: i64) {
        if let Some(n) = self.pending.get_mut(&pts) {
            *n -= 1;
            if *n == 0 {
                self.pending.remove(&pts);
            }
        }
    }

    fn clear(&mut self) {
        self.pending.clear();
        self.in_flight.clear();
        self.decoded.clear();
        self.draining = false;
        self.horizon = i64::MIN;
    }
}

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

// The state is behind a mutex; the pixel buffers in it are reference counted thread-safely.
unsafe impl Send for Shared {}
unsafe impl Sync for Shared {}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// H.264/HEVC parameter sets seen in an Annex B stream (MPEG-TS), to describe the format.
#[derive(Default)]
struct ParameterSets {
    vps: Vec<Bytes>,
    sps: Vec<Bytes>,
    pps: Vec<Bytes>,
}

pub struct AppleVideoDecoder {
    name: String,
    codec: Codec,
    timebase: Timebase,
    /// The container's colour; unspecified parts filled from the first picture's attachments.
    track_colour: Colour,
    colour: Option<Colour>,
    cv_format: u32,
    options: VideoOptions,
    /// Annex B packets (start codes, parameter sets in band): converted to 4-byte lengths, and
    /// the format described from the first parameter sets.
    annex_b: bool,
    format: Option<CFRetained<CMFormatDescription>>,
    session: Option<CFRetained<VTDecompressionSession>>,
    shared: Arc<Shared>,
    seq: u64,
    /// Packets are dropped until a sync sample (after the session was made again).
    need_sync: bool,
    parameter_sets: ParameterSets,
    /// The most a packet's presentation time has come before its decode time (negative
    /// composition offsets).
    lead: i64,
    /// A VP9 track with no configuration record: its session is made at the first key frame,
    /// from that frame's header (the track and picture description it needs).
    lazy: Option<Box<(Track, VideoInfo)>>,
    /// The software decoder, when VideoToolbox can't take the stream (found out at the first
    /// key frame of a lazily started track): it decodes everything from there.
    fallback: Option<Box<dyn VideoDecoder>>,
}

// The session takes frames from any thread; the decoder is used by one thread at a time.
unsafe impl Send for AppleVideoDecoder {}

impl AppleVideoDecoder {
    /// Makes the session for `format`.
    fn start(&mut self, format: CFRetained<CMFormatDescription>) -> Result<()> {
        let session = match make_session(&format, Some(self.cv_format), &self.shared) {
            Ok(s) => s,
            Err(first) => {
                let retry = matches!(self.codec, Codec::ProRes(_)) && register_professional();
                match retry.then(|| make_session(&format, Some(self.cv_format), &self.shared)) {
                    Some(Ok(s)) => s,
                    _ => {
                        // the decoder's own output format, converted when copied
                        tracing::debug!(
                            "{}: no session for {:#x} ({first}), trying the decoder's own format",
                            self.name,
                            self.cv_format
                        );
                        make_session(&format, None, &self.shared).map_err(|e| match e {
                            Error::Platform { status, .. } => {
                                tracing::debug!("{}: VideoToolbox refused the stream (status {status})", self.name);
                                Error::NoDecoder(self.codec.name())
                            }
                            e => e,
                        })?
                    }
                }
            }
        };
        self.format = Some(format);
        self.session = Some(session);
        Ok(())
    }

    /// Ends the session: every frame it holds comes back first.
    fn stop(&mut self) {
        if let Some(session) = self.session.take() {
            unsafe {
                session.wait_for_asynchronous_frames();
                session.invalidate();
            }
        }
    }

    /// A new session after the system invalidated the old one.
    fn restart(&mut self) -> Result<()> {
        tracing::info!("{}: the decoder was reset by the system, starting again at the next sync sample", self.name);
        self.stop();
        {
            let mut st = self.shared.lock();
            let lost: Vec<Tag> = st.in_flight.drain().map(|(_, t)| t).collect();
            for t in lost {
                st.unpend(t.pts);
            }
            st.broken = false;
        }
        self.need_sync = true;
        if let Some(format) = self.format.take() {
            self.start(format)?;
        }
        Ok(())
    }

    /// The session of a VP9 track that had no configuration record, made from the first key
    /// frame; packets before it are dropped. Falls back to the software decoder for a stream
    /// VideoToolbox can't take (a frame with alpha, a header that can't be read, a profile or
    /// size it refuses).
    fn start_lazy(&mut self, packet: &Packet) -> Result<LazyStart> {
        if !packet.keyframe {
            return Ok(LazyStart::Waiting);
        }
        let (mut track, mut video) = *self.lazy.take().expect("checked by the caller");
        let config = match crate::headers::vp9::vpcc_from_keyframe(&packet.data) {
            Some(c) if !packet.alpha.as_ref().is_some_and(|a| !a.is_empty()) => c,
            _ => {
                tracing::debug!(
                    "{}: no hardware decode for this VP9 stream (alpha or an unreadable header)",
                    self.name
                );
                self.fallback = Some(software(&track, self.options)?);
                return Ok(LazyStart::Fallback);
            }
        };
        if let Some(vp) = crate::headers::vp9::parse_vpcc(&config) {
            // what the container didn't say: the stream's own depth, subsampling and colour
            video.bit_depth = vp.bit_depth;
            video.chroma_shift = vp.chroma_shift();
            let c = &mut video.colour;
            if c.primaries == 2 {
                c.primaries = vp.colour.primaries;
            }
            if c.transfer == 2 {
                c.transfer = vp.colour.transfer;
            }
            if c.matrix == 2 {
                c.matrix = vp.colour.matrix;
            }
            c.full_range |= vp.colour.full_range;
            self.track_colour = *c;
        }
        track.config = Bytes::from(config);
        self.cv_format = output_format(&track.codec, &video, self.options);
        let started = format_description(&track, &video, kCMVideoCodecType_VP9).and_then(|f| self.start(f));
        match started {
            Ok(()) => Ok(LazyStart::Started),
            Err(e) => {
                tracing::debug!(
                    "{}: VideoToolbox can't take this VP9 stream ({e}), using the software decoder",
                    self.name
                );
                self.fallback = Some(software(&track, self.options)?);
                Ok(LazyStart::Fallback)
            }
        }
    }

    /// The packet's bytes as VideoToolbox takes them: as stored, or Annex B converted.
    fn packet_data(&mut self, packet: &Packet) -> Result<Option<Bytes>> {
        if !self.annex_b {
            return Ok(Some(packet.data.clone()));
        }
        let hevc = matches!(self.codec, Codec::Hevc);
        let mut out = Vec::with_capacity(packet.data.len() + 16);
        let mut found = false;
        for nal in annex_b_units(&packet.data) {
            if nal.is_empty() {
                continue;
            }
            let kind = if hevc { (nal[0] >> 1) & 0x3f } else { nal[0] & 0x1f };
            let set = match (hevc, kind) {
                (true, 32) => Some(&mut self.parameter_sets.vps),
                (true, 33) | (false, 7) => Some(&mut self.parameter_sets.sps),
                (true, 34) | (false, 8) => Some(&mut self.parameter_sets.pps),
                _ => None,
            };
            if let Some(set) = set {
                found = true;
                let nal = Bytes::copy_from_slice(nal);
                if !set.contains(&nal) {
                    set.push(nal);
                }
            }
            out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            out.extend_from_slice(nal);
        }
        if self.session.is_none() {
            if !found || !packet.keyframe {
                return Ok(None);
            }
            let format = parameter_set_format(&self.parameter_sets, hevc)?;
            self.start(format)?;
        }
        Ok(Some(Bytes::from(out)))
    }

    fn decode(&mut self, packet: &Packet, data: Bytes) -> Result<i32> {
        let Some(session) = self.session.clone() else {
            return Ok(0);
        };
        let format = self.format.clone().expect("a session has a format");
        let sample = sample_buffer(&format, data, packet, self.timebase)?;
        self.seq += 1;
        let seq = self.seq;
        {
            let mut st = self.shared.lock();
            st.draining = false;
            let mut waited = Duration::ZERO;
            while st.in_flight.len() >= MAX_IN_FLIGHT && waited < WAIT_LIMIT && !st.broken {
                let (guard, timeout) =
                    self.shared.changed.wait_timeout(st, WAIT_STEP).unwrap_or_else(|e| e.into_inner());
                st = guard;
                if timeout.timed_out() {
                    waited += WAIT_STEP;
                    drop(st);
                    unsafe { session.finish_delayed_frames() };
                    st = self.shared.lock();
                }
            }
            st.in_flight.insert(seq, Tag { pts: packet.pts, duration: packet.duration });
            self.lead = self.lead.max(packet.dts.saturating_sub(packet.pts));
            st.horizon = packet.dts.saturating_sub(self.lead);
            *st.pending.entry(packet.pts).or_insert(0) += 1;
        }
        let mut info = VTDecodeInfoFlags(0);
        let status = unsafe {
            session.decode_frame(
                &sample,
                VTDecodeFrameFlags::Frame_EnableAsynchronousDecompression,
                seq as usize as *mut c_void,
                &mut info,
            )
        };
        if status != 0 {
            let mut st = self.shared.lock();
            if let Some(tag) = st.in_flight.remove(&seq) {
                st.unpend(tag.pts);
            }
        }
        Ok(status)
    }

    /// The picture's colour: the container's where it says, the bitstream's otherwise.
    fn colour_of(&mut self, buffer: &CVPixelBuffer) -> Colour {
        let base = *self.colour.get_or_insert_with(|| {
            let mut c = self.track_colour;
            let code = |key: &CFString, f: extern "C-unwind" fn(Option<&CFString>) -> c_int| -> Option<u8> {
                let value = unsafe { buffer.attachment(key, ptr::null_mut()) }?;
                let s = value.downcast::<CFString>().ok()?;
                u8::try_from(f(Some(&s))).ok().filter(|&n| n != 0 && n != 2)
            };
            if c.primaries == 2 {
                c.primaries =
                    code(unsafe { kCVImageBufferColorPrimariesKey }, CVColorPrimariesGetIntegerCodePointForString)
                        .unwrap_or(2);
            }
            if c.transfer == 2 {
                c.transfer =
                    code(unsafe { kCVImageBufferTransferFunctionKey }, CVTransferFunctionGetIntegerCodePointForString)
                        .unwrap_or(2);
            }
            if c.matrix == 2 {
                c.matrix = code(unsafe { kCVImageBufferYCbCrMatrixKey }, CVYCbCrMatrixGetIntegerCodePointForString)
                    .unwrap_or(2);
            }
            c
        });
        let cv = objc2_core_video::CVPixelBufferGetPixelFormatType(buffer);
        Colour { full_range: is_full_range(cv) || (base.full_range && !is_yuv_video_range(cv)), ..base }
    }
}

/// Two-plane video-range formats (the ones that say their range).
fn is_yuv_video_range(cv: u32) -> bool {
    cv == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
        || cv == kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange
        || cv == kCVPixelFormatType_422YpCbCr10BiPlanarVideoRange
}

enum LazyStart {
    /// No key frame yet.
    Waiting,
    Started,
    /// The software decoder has the stream now.
    Fallback,
}

fn software(track: &Track, options: VideoOptions) -> Result<Box<dyn VideoDecoder>> {
    crate::decode::soft::video_decoder(track, options)
}

impl VideoDecoder for AppleVideoDecoder {
    fn name(&self) -> &str {
        self.fallback.as_ref().map_or(&self.name, |f| f.name())
    }

    fn send(&mut self, packet: &Packet) -> Result<()> {
        if let Some(f) = &mut self.fallback {
            return f.send(packet);
        }
        if self.lazy.is_some() {
            match self.start_lazy(packet)? {
                LazyStart::Waiting => return Ok(()),
                LazyStart::Started => {}
                LazyStart::Fallback => {
                    return self.fallback.as_mut().expect("just made").send(packet);
                }
            }
        }
        if self.shared.lock().broken {
            self.restart()?;
        }
        if self.need_sync {
            if !packet.keyframe {
                return Ok(());
            }
            self.need_sync = false;
        }
        let Some(data) = self.packet_data(packet)? else {
            return Ok(());
        };
        let mut status = self.decode(packet, data.clone())?;
        if status == kVTInvalidSessionErr || status == kVTVideoDecoderMalfunctionErr {
            self.restart()?;
            if packet.keyframe {
                self.need_sync = false;
                status = self.decode(packet, data)?;
            }
        }
        if status != 0 && status != kVTInvalidSessionErr && status != kVTVideoDecoderMalfunctionErr {
            let mut st = self.shared.lock();
            st.failed += 1;
            tracing::warn!(status, pts = packet.pts, "{}: a frame couldn't be decoded, skipped", self.name);
        }
        Ok(())
    }

    fn receive(&mut self) -> Result<Option<VideoFrame>> {
        if let Some(f) = &mut self.fallback {
            return f.receive();
        }
        let (pts, decoded) = {
            let mut st = self.shared.lock();
            let Some((&(pts, seq), _)) = st.decoded.first_key_value() else {
                return Ok(None);
            };
            let earliest_pending = st.pending.first_key_value().map(|(&p, _)| p);
            if !st.draining && (earliest_pending.is_some_and(|p| p < pts) || pts > st.horizon) {
                return Ok(None);
            }
            let decoded = st.decoded.remove(&(pts, seq)).expect("first key exists");
            st.unpend(pts);
            (pts, decoded)
        };
        let colour = self.colour_of(&decoded.buffer);
        let buffer = PixelBufferRef::new(decoded.buffer);
        let (width, height) = buffer.size();
        let pixels = if self.options.gpu { Pixels::PixelBuffer(buffer) } else { Pixels::Cpu(buffer.to_cpu()?) };
        Ok(Some(VideoFrame { pts, duration: decoded.duration, image: Image { pixels, colour, width, height } }))
    }

    fn flush(&mut self) -> Result<()> {
        if let Some(f) = &mut self.fallback {
            return f.flush();
        }
        if let Some(session) = &self.session {
            unsafe { session.wait_for_asynchronous_frames() };
        }
        let mut st = self.shared.lock();
        // frames the decoder never returned won't come now
        let lost: Vec<Tag> = st.in_flight.drain().map(|(_, t)| t).collect();
        for t in lost {
            st.unpend(t.pts);
        }
        st.draining = true;
        Ok(())
    }

    fn reset(&mut self) -> Result<()> {
        if let Some(f) = &mut self.fallback {
            return f.reset();
        }
        if let Some(session) = &self.session {
            unsafe { session.wait_for_asynchronous_frames() };
        }
        self.shared.lock().clear();
        Ok(())
    }
}

impl Drop for AppleVideoDecoder {
    fn drop(&mut self) {
        self.stop();
    }
}

/// VideoToolbox's output callback: the picture (or the failure) back to the decoder's state.
unsafe extern "C-unwind" fn output(
    refcon: *mut c_void,
    frame: *mut c_void,
    status: i32,
    flags: VTDecodeInfoFlags,
    image: *mut CVImageBuffer,
    _pts: CMTime,
    _duration: CMTime,
) {
    // the session is invalidated (all frames back) before the decoder holding this is dropped
    let shared = unsafe { &*(refcon as *const Shared) };
    // a panic must not unwind into VideoToolbox
    let _ = std::panic::catch_unwind(AssertUnwindSafe(|| {
        let seq = frame as usize as u64;
        let mut st = shared.lock();
        // gone: forgotten by a reset
        let Some(tag) = st.in_flight.remove(&seq) else {
            return;
        };
        match NonNull::new(image).filter(|_| status == 0 && !flags.contains(VTDecodeInfoFlags::FrameDropped)) {
            Some(image) => {
                let buffer = unsafe { CFRetained::retain(image) };
                st.decoded.insert((tag.pts, seq), Decoded { duration: tag.duration, buffer });
            }
            None => {
                st.unpend(tag.pts);
                if status == kVTInvalidSessionErr || status == kVTVideoDecoderMalfunctionErr {
                    st.broken = true;
                } else if status != 0 {
                    st.failed += 1;
                    tracing::warn!(status, pts = tag.pts, "VideoToolbox: a frame couldn't be decoded, skipped");
                }
            }
        }
        drop(st);
        shared.changed.notify_all();
    }));
}

fn make_session(
    format: &CMFormatDescription,
    cv_format: Option<u32>,
    shared: &Arc<Shared>,
) -> Result<CFRetained<VTDecompressionSession>> {
    let empty: CFRetained<CFDictionary<CFString, CFType>> = CFDictionary::from_slices(&[], &[]);
    let yes = CFBoolean::new(true);
    let pixel_format = cv_format.map(|f| CFNumber::new_i32(f as i32));
    let mut keys: Vec<&CFString> =
        unsafe { vec![kCVPixelBufferIOSurfacePropertiesKey, kCVPixelBufferMetalCompatibilityKey] };
    let mut values: Vec<&CFType> = vec![empty.as_ref(), yes.as_ref()];
    if let Some(f) = &pixel_format {
        keys.push(unsafe { kCVPixelBufferPixelFormatTypeKey });
        values.push(f.as_ref());
    }
    let attributes = CFDictionary::from_slices(&keys, &values);
    let specification = decoder_specification();
    let record = VTDecompressionOutputCallbackRecord {
        decompressionOutputCallback: Some(output),
        decompressionOutputRefCon: Arc::as_ptr(shared) as *mut c_void,
    };
    let mut out: *mut VTDecompressionSession = ptr::null_mut();
    let status = unsafe {
        VTDecompressionSession::create(
            None,
            format,
            specification.as_deref().map(|d| d.as_opaque()),
            Some(attributes.as_opaque()),
            &record,
            NonNull::from(&mut out),
        )
    };
    match NonNull::new(out).filter(|_| status == 0) {
        Some(raw) => Ok(unsafe { CFRetained::from_raw(raw) }),
        None => Err(Error::Platform { what: "VideoToolbox couldn't start a decoder", status }),
    }
}

#[cfg(target_os = "macos")]
fn decoder_specification() -> Option<CFRetained<CFDictionary<CFString, CFType>>> {
    let key = unsafe { objc2_video_toolbox::kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder };
    let yes = CFBoolean::new(true);
    Some(CFDictionary::from_slices(&[key], &[yes.as_ref()]))
}

#[cfg(not(target_os = "macos"))]
fn decoder_specification() -> Option<CFRetained<CFDictionary<CFString, CFType>>> {
    None
}

/// The format description from the track's configuration record and colour.
fn format_description(
    track: &Track,
    video: &VideoInfo,
    codec: CMVideoCodecType,
) -> Result<CFRetained<CMFormatDescription>> {
    let mut atoms: Vec<(CFRetained<CFString>, CFRetained<CFData>)> = Vec::new();
    let atom = |name: &str, data: &[u8]| (CFString::from_str(name), CFData::from_bytes(data));
    match &track.codec {
        Codec::H264 => atoms.push(atom("avcC", &track.config)),
        Codec::Hevc => {
            atoms.push(atom("hvcC", &track.config));
            if let Some(lhvc) = &track.alpha_config {
                atoms.push(atom("lhvC", lhvc));
            }
        }
        Codec::Vp9 if !track.config.is_empty() => atoms.push(atom("vpcC", &track.config)),
        Codec::Av1 if !track.config.is_empty() => atoms.push(atom("av1C", &track.config)),
        Codec::Mpeg4Part2 if !track.config.is_empty() => atoms.push(atom("esds", &esds(&track.config, 0x20, 0x04))),
        _ => {}
    }
    let atom_keys: Vec<&CFString> = atoms.iter().map(|(k, _)| &**k).collect();
    let atom_values: Vec<&CFData> = atoms.iter().map(|(_, v)| &**v).collect();
    let atoms = CFDictionary::from_slices(&atom_keys, &atom_values);

    let mut keys: Vec<&CFString> = Vec::new();
    let mut values: Vec<CFRetained<CFType>> = Vec::new();
    if !atom_keys.is_empty() {
        keys.push(unsafe { kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms });
        values.push(as_type(&*atoms));
    }
    let c = video.colour;
    if c.primaries != 2
        && let Some(s) = CVColorPrimariesGetStringForIntegerCodePoint(c.primaries as c_int)
    {
        keys.push(unsafe { kCMFormatDescriptionExtension_ColorPrimaries });
        values.push(as_type(&*s));
    }
    if c.transfer != 2
        && let Some(s) = CVTransferFunctionGetStringForIntegerCodePoint(c.transfer as c_int)
    {
        keys.push(unsafe { kCMFormatDescriptionExtension_TransferFunction });
        values.push(as_type(&*s));
    }
    if c.matrix != 2
        && let Some(s) = CVYCbCrMatrixGetStringForIntegerCodePoint(c.matrix as c_int)
    {
        keys.push(unsafe { kCMFormatDescriptionExtension_YCbCrMatrix });
        values.push(as_type(&*s));
    }
    if c.full_range {
        keys.push(unsafe { kCMFormatDescriptionExtension_FullRangeVideo });
        values.push(as_type(CFBoolean::new(true)));
    }
    if video.alpha && matches!(track.codec, Codec::Hevc) {
        // without it the decoder leaves the alpha layer out
        keys.push(unsafe { objc2_core_media::kCMFormatDescriptionExtension_ContainsAlphaChannel });
        values.push(as_type(CFBoolean::new(true)));
    }
    if matches!(track.codec, Codec::ProRes(_)) {
        // QuickTime's sample description depth: 32 says the picture has alpha
        keys.push(unsafe { kCMFormatDescriptionExtension_Depth });
        values.push(as_type(&*CFNumber::new_i32(if video.alpha { 32 } else { 24 })));
    }
    let value_refs: Vec<&CFType> = values.iter().map(|v| &**v).collect();
    let extensions: CFRetained<CFDictionary<CFString, CFType>> = CFDictionary::from_slices(&keys, &value_refs);

    let mut out: *const CMFormatDescription = ptr::null();
    let status = unsafe {
        CMVideoFormatDescriptionCreate(
            None,
            codec,
            video.width as i32,
            video.height as i32,
            Some(extensions.as_opaque()),
            NonNull::from(&mut out),
        )
    };
    match NonNull::new(out.cast_mut()).filter(|_| status == 0) {
        Some(raw) => Ok(unsafe { CFRetained::from_raw(raw) }),
        None => Err(Error::Platform { what: "the video format couldn't be described", status }),
    }
}

/// A retained reference to any CoreFoundation value, for a dictionary of mixed values.
fn as_type(value: &impl AsRef<CFType>) -> CFRetained<CFType> {
    value.as_ref().retain()
}

/// The format description from in-band H.264/HEVC parameter sets.
fn parameter_set_format(sets: &ParameterSets, hevc: bool) -> Result<CFRetained<CMFormatDescription>> {
    let all: Vec<&Bytes> = if hevc {
        sets.vps.iter().chain(&sets.sps).chain(&sets.pps).collect()
    } else {
        sets.sps.iter().chain(&sets.pps).collect()
    };
    if all.iter().any(|s| s.is_empty()) || all.is_empty() {
        return Err(Error::Invalid("no parameter sets before the first picture".into()));
    }
    let mut pointers: Vec<NonNull<u8>> = all.iter().map(|s| NonNull::from(&s[0])).collect();
    let mut sizes: Vec<usize> = all.iter().map(|s| s.len()).collect();
    let mut out: *const CMFormatDescription = ptr::null();
    let status = unsafe {
        if hevc {
            CMVideoFormatDescriptionCreateFromHEVCParameterSets(
                None,
                all.len(),
                NonNull::new_unchecked(pointers.as_mut_ptr()),
                NonNull::new_unchecked(sizes.as_mut_ptr()),
                4,
                None,
                NonNull::from(&mut out),
            )
        } else {
            CMVideoFormatDescriptionCreateFromH264ParameterSets(
                None,
                all.len(),
                NonNull::new_unchecked(pointers.as_mut_ptr()),
                NonNull::new_unchecked(sizes.as_mut_ptr()),
                4,
                NonNull::from(&mut out),
            )
        }
    };
    match NonNull::new(out.cast_mut()).filter(|_| status == 0) {
        Some(raw) => Ok(unsafe { CFRetained::from_raw(raw) }),
        None => Err(Error::Platform { what: "the parameter sets couldn't be read", status }),
    }
}

/// NAL units of an Annex B byte stream (between start codes; trailing zeros kept, harmless).
fn annex_b_units(data: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let ends: Vec<usize> = starts
        .iter()
        .skip(1)
        .map(|&s| {
            // the next start code's first zero (and a four-byte code's extra zero)
            let mut e = s - 3;
            if e > 0 && data[e - 1] == 0 {
                e -= 1;
            }
            e
        })
        .chain(std::iter::once(data.len()))
        .collect();
    starts.into_iter().zip(ends).map(move |(s, e)| &data[s..e.max(s)])
}

/// An `esds` box payload (version, flags, ES descriptor) around a DecoderSpecificInfo; returned
/// as is when `config` already is one.
pub(super) fn esds(config: &[u8], object_type: u8, stream_type: u8) -> Vec<u8> {
    if config.len() > 5 && config[..4] == [0, 0, 0, 0] && config[4] == 0x03 {
        return config.to_vec();
    }
    fn descriptor(tag: u8, body: &[u8]) -> Vec<u8> {
        let mut out = vec![tag];
        let n = body.len();
        // four-byte size, seven bits per byte
        out.extend_from_slice(&[
            0x80 | ((n >> 21) & 0x7f) as u8,
            0x80 | ((n >> 14) & 0x7f) as u8,
            0x80 | ((n >> 7) & 0x7f) as u8,
            (n & 0x7f) as u8,
        ]);
        out.extend_from_slice(body);
        out
    }
    let dsi = descriptor(0x05, config);
    let mut dcd = vec![object_type, (stream_type << 2) | 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    dcd.extend_from_slice(&dsi);
    let dcd = descriptor(0x04, &dcd);
    let sl = descriptor(0x06, &[0x02]);
    let mut es = vec![0, 0, 0];
    es.extend_from_slice(&dcd);
    es.extend_from_slice(&sl);
    let mut out = vec![0, 0, 0, 0];
    out.extend_from_slice(&descriptor(0x03, &es));
    out
}

/// Frees a block buffer's memory: the `Bytes` handle it was made over.
unsafe extern "C-unwind" fn free_bytes(refcon: *mut c_void, _block: NonNull<c_void>, _size: usize) {
    drop(unsafe { Box::from_raw(refcon as *mut Bytes) });
}

fn cm_time(ts: i64, timebase: Timebase) -> CMTime {
    match i32::try_from(timebase.den) {
        Ok(scale) => CMTime {
            value: ts.saturating_mul(timebase.num as i64),
            timescale: scale,
            flags: CMTimeFlags::Valid,
            epoch: 0,
        },
        Err(_) => CMTime { value: timebase.to_ns(ts), timescale: 1_000_000_000, flags: CMTimeFlags::Valid, epoch: 0 },
    }
}

/// A sample buffer over the packet's bytes, kept alive by the buffer itself.
fn sample_buffer(
    format: &CMFormatDescription,
    data: Bytes,
    packet: &Packet,
    timebase: Timebase,
) -> Result<CFRetained<CMSampleBuffer>> {
    let len = data.len();
    let ptr = data.as_ptr() as *mut c_void;
    let refcon = Box::into_raw(Box::new(data)) as *mut c_void;
    let source =
        CMBlockBufferCustomBlockSource { version: 0, AllocateBlock: None, FreeBlock: Some(free_bytes), refCon: refcon };
    let mut block: *mut CMBlockBuffer = ptr::null_mut();
    let status = unsafe {
        CMBlockBuffer::create_with_memory_block(None, ptr, len, None, &source, 0, len, 0, NonNull::from(&mut block))
    };
    let Some(block) = NonNull::new(block).filter(|_| status == 0) else {
        // whether CoreMedia freed the bytes on failure isn't said: they're left (one handle)
        // rather than risk freeing them twice
        return Err(Error::Platform { what: "the packet couldn't be wrapped", status });
    };
    let block = unsafe { CFRetained::from_raw(block) };
    let timing = CMSampleTimingInfo {
        duration: if packet.duration > 0 { cm_time(packet.duration, timebase) } else { unsafe { kCMTimeInvalid } },
        presentationTimeStamp: cm_time(packet.pts, timebase),
        decodeTimeStamp: cm_time(packet.dts, timebase),
    };
    let size = len;
    let mut sample: *mut CMSampleBuffer = ptr::null_mut();
    let status = unsafe {
        CMSampleBuffer::create_ready(
            None,
            Some(&block),
            Some(format),
            1,
            1,
            &timing,
            1,
            &size,
            NonNull::from(&mut sample),
        )
    };
    match NonNull::new(sample).filter(|_| status == 0) {
        Some(raw) => Ok(unsafe { CFRetained::from_raw(raw) }),
        None => Err(Error::Platform { what: "the packet couldn't be wrapped", status }),
    }
}
