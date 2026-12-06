//! H.264 and HEVC through the system's `AMediaCodec` encoder, from its input surface or, where
//! nothing can draw into that (no Vulkan), from Y′CbCr written into its input buffers.
//!
//! The renderer draws each picture into [`VideoEncoder::window`] with the picture's time as the
//! buffer's timestamp ([`VideoEncoder::new`]), or hands NV12 to [`VideoEncoder::encode_nv12`]
//! ([`VideoEncoder::with_buffers`]); the encoder's output is taken on a thread of its own and sent
//! to the sink:
//! parameter sets (the codec-config buffer) become the stream's [`VideoFormat`], pictures are
//! rewritten from Annex B to 4-byte lengths. Times come back as given (nanoseconds); there is no
//! reordering (B-frames off), so decode times are presentation times.

use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::thread::JoinHandle;

use lightair_media::decode::android::ndk::{
    Codec, FLAG_CODEC_CONFIG, FLAG_END_OF_STREAM, FLAG_KEY_FRAME, Format, Output,
};
use ndk_sys as ffi;
use parking_lot::Mutex;

use crate::Error;
use crate::encoder::{EncodedVideo, VideoOutput, VideoSettings, VideoSink};
use crate::format::{Color, VideoCodec, VideoFormat};
use crate::nal::{self, NalLayout};

/// `COLOR_FormatSurface`, `COLOR_FormatYUV420SemiPlanar` (NV12), `COLOR_FormatYUV420Planar`.
const COLOR_FORMAT_SURFACE: i32 = 0x7F00_0789;
const COLOR_FORMAT_NV12: i32 = 21;
const COLOR_FORMAT_I420: i32 = 19;
/// How long a free input buffer is waited for.
const INPUT_WAIT_US: i64 = 2_000_000;
/// `BITRATE_MODE_VBR`, `BITRATE_MODE_CBR`.
const BITRATE_VBR: i32 = 1;
const BITRATE_CBR: i32 = 2;
/// Added to every time handed to the surface: a buffer timestamp of 0 means "none" to Android.
pub const TIME_OFFSET_NS: i64 = 1_000_000_000;

struct Shared {
    codec: Codec,
    sink: Mutex<VideoSink>,
    packets: AtomicU64,
    kbps: AtomicU32,
    stop: AtomicBool,
}

/// What the encoder's pictures come in through.
enum Input {
    Surface(NonNull<ffi::ANativeWindow>),
    /// Its input buffers: Y′ rows `stride` apart over `slice` rows, then the chroma, interleaved
    /// (NV12) or in two planes (I420) at half the stride.
    Buffers {
        stride: usize,
        slice: usize,
        planar: bool,
    },
}

pub struct VideoEncoder {
    shared: Arc<Shared>,
    input: Input,
    settings: VideoSettings,
    name: String,
    drain: Mutex<Option<JoinHandle<()>>>,
}

unsafe impl Send for VideoEncoder {}
unsafe impl Sync for VideoEncoder {}

fn mime_of(codec: VideoCodec) -> Result<&'static str, Error> {
    match codec {
        VideoCodec::H264 => Ok("video/avc"),
        VideoCodec::Hevc { .. } => Ok("video/hevc"),
        c => Err(Error::Unsupported(format!("{} has no encoder on Android", c.name()))),
    }
}

impl VideoEncoder {
    /// An encoder for `settings` (H.264 or HEVC; its input is the surface, whatever
    /// `settings.input` says), sending what it makes to `sink`.
    pub fn new(settings: VideoSettings, sink: VideoSink) -> Result<VideoEncoder, Error> {
        Self::open(settings, sink, true)
    }

    /// An encoder taking its pictures as NV12 in memory ([`VideoEncoder::encode_nv12`]): for a
    /// GPU that can't draw into the encoder's surface. The file says the colour the pictures were
    /// converted with (`settings.color`).
    pub fn with_buffers(settings: VideoSettings, sink: VideoSink) -> Result<VideoEncoder, Error> {
        Self::open(settings, sink, false)
    }

    fn open(settings: VideoSettings, sink: VideoSink, surface: bool) -> Result<VideoEncoder, Error> {
        let mime = mime_of(settings.codec)?;
        let codec =
            Codec::encoder(mime).ok_or_else(|| Error::Unsupported(format!("this phone has no {mime} encoder")))?;
        let f = Format::new();
        f.set_str(c"mime", mime);
        f.set_i32(c"width", settings.width as i32);
        f.set_i32(c"height", settings.height as i32);
        f.set_i32(c"color-format", if surface { COLOR_FORMAT_SURFACE } else { COLOR_FORMAT_NV12 });
        f.set_i32(c"bitrate", (settings.bitrate_kbps.max(100) * 1000) as i32);
        f.set_i32(c"bitrate-mode", if settings.constant_bitrate { BITRATE_CBR } else { BITRATE_VBR });
        let fps = settings.fps_num.max(1) as f32 / settings.fps_den.max(1) as f32;
        f.set_f32(c"frame-rate", fps);
        f.set_f32(c"i-frame-interval", settings.keyframe_interval_s.max(0.1));
        f.set_i32(c"max-bframes", 0);
        if settings.codec == VideoCodec::H264 {
            // High (8), level 4.2 or 5.1 by size
            f.set_i32(c"profile", 8);
            let level = if settings.width as u64 * settings.height as u64 > 2_228_224 { 0x4000 } else { 0x2000 };
            f.set_i32(c"level", level);
        }
        if let VideoCodec::Hevc { main10 } = settings.codec {
            f.set_i32(c"profile", if main10 { 2 } else { 1 });
        }
        let (standard, range, transfer) = super::colour_keys(settings.color);
        f.set_i32(c"color-standard", standard);
        f.set_i32(c"color-range", range);
        f.set_i32(c"color-transfer", transfer);
        if !settings.realtime {
            // as fast as it can: an export runs ahead of real time
            f.set_i32(c"priority", 1);
        } else {
            f.set_i32(c"priority", 0);
        }
        let configured = unsafe { codec.configure(&f, std::ptr::null_mut(), true) };
        let mut planar = false;
        if configured.is_err() && !surface {
            // an encoder without NV12 input: planar 4:2:0
            f.set_i32(c"color-format", COLOR_FORMAT_I420);
            planar = true;
            unsafe { codec.configure(&f, std::ptr::null_mut(), true) }
                .map_err(|e| Error::Unsupported(e.to_string()))?;
        } else {
            configured.map_err(|e| Error::Unsupported(e.to_string()))?;
        }
        let input = if surface {
            Input::Surface(codec.create_input_surface().map_err(|e| Error::Unsupported(e.to_string()))?)
        } else {
            let fmt = codec.input_format();
            let get = |key: &std::ffi::CStr| fmt.as_ref().and_then(|f| f.i32(key)).filter(|v| *v > 0);
            let stride = get(c"stride").unwrap_or(settings.width as i32).max(settings.width as i32) as usize;
            let slice = get(c"slice-height").unwrap_or(settings.height as i32).max(settings.height as i32) as usize;
            Input::Buffers { stride, slice, planar }
        };
        let mut codec = codec;
        codec.start().map_err(|e| Error::Unsupported(e.to_string()))?;
        let name = format!("MediaCodec {} ({})", settings.codec.name(), codec.name());
        tracing::info!("{name}: encoding {}×{} at {} kb/s", settings.width, settings.height, settings.bitrate_kbps);
        let shared = Arc::new(Shared {
            codec,
            sink: Mutex::new(sink),
            packets: AtomicU64::new(0),
            kbps: AtomicU32::new(settings.bitrate_kbps),
            stop: AtomicBool::new(false),
        });
        let drain = {
            let shared = shared.clone();
            let settings = settings.clone();
            std::thread::Builder::new()
                .name("lightair-encode-android".into())
                .spawn(move || drain(&shared, &settings, surface))
                .map_err(Error::Io)?
        };
        Ok(VideoEncoder { shared, input, settings, name, drain: Mutex::new(Some(drain)) })
    }

    /// The encoder's input surface (the encoder's: acquire a reference to keep it); null for one
    /// taking buffers.
    pub fn window(&self) -> *mut ffi::ANativeWindow {
        match &self.input {
            Input::Surface(w) => w.as_ptr(),
            Input::Buffers { .. } => std::ptr::null_mut(),
        }
    }

    /// One picture shown at `pts_ns` (rising, from 0) as NV12 of the encoder's size: `y` with rows
    /// `y_stride` bytes apart, `uv` (Cb and Cr interleaved, half the size) with rows `uv_stride`
    /// apart. Waits for a free input buffer. An encoder made with [`VideoEncoder::with_buffers`].
    pub fn encode_nv12(
        &self,
        pts_ns: i64,
        y: &[u8],
        y_stride: usize,
        uv: &[u8],
        uv_stride: usize,
    ) -> Result<(), Error> {
        let Input::Buffers { stride, slice, planar } = self.input else {
            return Err(Error::Unsupported("this encoder takes its pictures through its surface".into()));
        };
        let codec = &self.shared.codec;
        let index = codec
            .dequeue_input(INPUT_WAIT_US)
            .ok_or(Error::Platform { what: "the encoder took no more pictures", status: -1 })?;
        let buf = codec.input_buffer(index);
        let (w, h) = (self.settings.width as usize, self.settings.height as usize);
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        let luma = stride * slice;
        let half = stride / 2;
        // what the last chroma sample needs, and the whole picture as the codec lays it out
        let last = if planar { half * slice.div_ceil(2) + half * (ch - 1) + cw } else { stride * (ch - 1) + cw * 2 };
        let need =
            (luma + if planar { 2 * half * slice.div_ceil(2) } else { stride * slice.div_ceil(2) }).min(buf.len());
        if buf.len() < luma + last || y.len() < y_stride * (h - 1) + w || uv.len() < uv_stride * (ch - 1) + cw * 2 {
            let _ = codec.queue_input(index, 0, 0, 0);
            return Err(Error::Invalid("a picture doesn't fit the encoder's buffer"));
        }
        for r in 0..h {
            buf[r * stride..r * stride + w].copy_from_slice(&y[r * y_stride..r * y_stride + w]);
        }
        if planar {
            let u_at = luma;
            let v_at = luma + half * slice.div_ceil(2);
            for r in 0..ch {
                let row = &uv[r * uv_stride..r * uv_stride + cw * 2];
                for c in 0..cw {
                    buf[u_at + r * half + c] = row[2 * c];
                    buf[v_at + r * half + c] = row[2 * c + 1];
                }
            }
        } else {
            for r in 0..ch {
                let at = luma + r * stride;
                buf[at..at + cw * 2].copy_from_slice(&uv[r * uv_stride..r * uv_stride + cw * 2]);
            }
        }
        let time_us = ((pts_ns.max(0) + TIME_OFFSET_NS) / 1000) as u64;
        codec
            .queue_input(index, need, time_us, 0)
            .map_err(|_| Error::Platform { what: "the encoder refused a picture", status: -1 })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn settings(&self) -> &VideoSettings {
        &self.settings
    }
}

/// Takes the encoder's output until the end of the stream (or until it's stopped).
fn drain(shared: &Shared, settings: &VideoSettings, surface: bool) {
    let hevc = matches!(settings.codec, VideoCodec::Hevc { .. });
    let fps = (settings.fps_num, settings.fps_den);
    let mut format: Option<Arc<VideoFormat>> = None;
    let mut fresh = false;
    let make_format = |sets: Vec<Vec<u8>>| -> Option<Arc<VideoFormat>> {
        // the colour the encoder converted to, as its SPS says: the phone's encoder may not take
        // the one asked for (an A50s's writes BT.601 whatever it's told), and the file must say
        // what its pictures are
        // (pictures written as buffers are in the colour they were converted with)
        let color = if surface { encoded_colour(&sets, hevc).unwrap_or(settings.color) } else { settings.color };
        if color != settings.color {
            tracing::info!(?color, asked = ?settings.color, "the encoder's own colour");
        }
        match VideoFormat::new(settings.codec, settings.width, settings.height, fps, sets, color) {
            Ok(f) => Some(Arc::new(f)),
            Err(e) => {
                tracing::warn!("the encoder's parameter sets didn't parse: {e}");
                None
            }
        }
    };
    loop {
        match shared.codec.dequeue_output(20_000) {
            Output::Buffer { index, offset, size, time_us, flags } => {
                let data = shared.codec.output_buffer(index).get(offset..offset + size).unwrap_or(&[]);
                if flags & FLAG_CODEC_CONFIG != 0 {
                    let sets = nal::split(data, NalLayout::AnnexB).into_iter().map(<[u8]>::to_vec).collect();
                    if let Some(f) = make_format(sets) {
                        format = Some(f);
                        fresh = true;
                    }
                } else if size > 0 {
                    let keyframe = flags & FLAG_KEY_FRAME != 0;
                    if format.is_none() || (keyframe && !fresh) {
                        // parameter sets sent with the picture
                        let sets = nal::parameter_sets_in(data, NalLayout::AnnexB, hevc);
                        if !sets.is_empty()
                            && let Some(f) = make_format(sets)
                        {
                            fresh = format.as_deref() != Some(&*f);
                            format = Some(f);
                        }
                    }
                    let sample = nal::to_sample(data, NalLayout::AnnexB, hevc);
                    let pts_ns = time_us * 1000 - TIME_OFFSET_NS;
                    let packet = EncodedVideo {
                        data: sample,
                        pts_ns,
                        dts_ns: pts_ns,
                        keyframe,
                        codec: settings.codec,
                        format: if fresh { format.clone() } else { None },
                    };
                    fresh = false;
                    shared.packets.fetch_add(1, Ordering::Relaxed);
                    (shared.sink.lock())(VideoOutput::Packet(packet));
                }
                shared.codec.release_output(index, false);
                if flags & FLAG_END_OF_STREAM != 0 {
                    return;
                }
            }
            Output::FormatChanged => {
                if let Some(f) = shared.codec.output_format() {
                    tracing::debug!("encoder output {f:?}");
                    let mut sets = Vec::new();
                    for key in [c"csd-0", c"csd-1", c"csd-2"] {
                        if let Some(b) = f.buffer(key) {
                            sets.extend(nal::split(&b, NalLayout::AnnexB).into_iter().map(<[u8]>::to_vec));
                        }
                    }
                    if !sets.is_empty()
                        && let Some(f) = make_format(sets)
                    {
                        format = Some(f);
                        fresh = true;
                    }
                }
            }
            Output::TryAgain => {
                if shared.stop.load(Ordering::Acquire) {
                    return;
                }
            }
        }
    }
}

/// The colour an SPS says its pictures are in, when it says.
fn encoded_colour(sets: &[Vec<u8>], hevc: bool) -> Option<Color> {
    use lightair_media::headers::{h264, hevc as h265};
    let colour = sets.iter().find_map(|u| {
        let ty = if hevc { (u.first()? >> 1) & 0x3F } else { u.first()? & 0x1F };
        match (hevc, ty) {
            (false, 7) => h264::parse_sps(u)?.colour,
            (true, 33) => h265::parse_sps(u)?.colour,
            _ => None,
        }
    })?;
    if colour.matrix == 2 && colour.primaries == 2 {
        return None;
    }
    Some(Color {
        primaries: colour.primaries as u16,
        transfer: colour.transfer as u16,
        matrix: colour.matrix as u16,
        full_range: colour.full_range,
    })
}

impl crate::encoder::VideoEncode for VideoEncoder {
    fn settings(&self) -> &VideoSettings {
        &self.settings
    }

    fn request_keyframe(&self) {
        let f = Format::new();
        f.set_i32(c"request-sync", 0);
        self.shared.codec.set_parameters(&f);
    }

    fn set_bitrate(&self, kbps: u32) {
        let f = Format::new();
        f.set_i32(c"video-bitrate", (kbps.max(100) * 1000) as i32);
        self.shared.codec.set_parameters(&f);
        self.shared.kbps.store(kbps, Ordering::Relaxed);
    }

    fn bitrate_kbps(&self) -> u32 {
        self.shared.kbps.load(Ordering::Relaxed)
    }

    fn using_hardware(&self) -> bool {
        !self.name.contains("c2.android.") && !self.name.contains("OMX.google.")
    }

    fn packets(&self) -> u64 {
        self.shared.packets.load(Ordering::Relaxed)
    }

    /// Ends the input (every picture drawn so far is encoded) and waits for the last packet.
    fn flush(&self) {
        let Some(handle) = self.drain.lock().take() else { return };
        let ended = match self.input {
            Input::Surface(_) => self.shared.codec.signal_end_of_input().map_err(|e| e.to_string()),
            Input::Buffers { .. } => match self.shared.codec.dequeue_input(INPUT_WAIT_US) {
                Some(i) => self.shared.codec.queue_input(i, 0, 0, FLAG_END_OF_STREAM).map_err(|e| e.to_string()),
                None => Err("no buffer for the end of the stream".into()),
            },
        };
        if let Err(e) = ended {
            tracing::warn!("{}: {e}", self.name);
            self.shared.stop.store(true, Ordering::Release);
        }
        let _ = handle.join();
    }
}

impl Drop for VideoEncoder {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(h) = self.drain.lock().take() {
            let _ = h.join();
        }
        if let Input::Surface(w) = self.input {
            unsafe { ffi::ANativeWindow_release(w.as_ptr()) };
        }
    }
}
