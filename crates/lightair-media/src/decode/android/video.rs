//! Video through the system's `AMediaCodec` decoder, its output surface an `AImageReader`.
//!
//! Packets go in as the codec takes them: H.264 and HEVC samples rewritten from length prefixes to
//! Annex B, their parameter sets given in the format (`csd-0`, `csd-1`) and again in front of the
//! first key frame after a seek (a codec flushed before its first output forgets them). Times go
//! in as microseconds (offset so a leading picture's negative time stays positive) and are mapped
//! back to the packet's own on the way out.
//!
//! One output buffer is released to the reader at a time and its image taken before the next, so
//! images and times stay paired. With the GPU import on ([`super::set_gpu_buffers`]) images are
//! `PRIVATE` buffers the GPU samples (`Pixels::HardwareBuffer`); otherwise `YUV_420_888` copied
//! once into memory (`Pixels::Cpu`) and given straight back.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use ndk_sys as ffi;

use super::buffer::HardwareBufferRef;
use super::ndk::{Codec, FLAG_END_OF_STREAM, FLAG_KEY_FRAME, Format, ImageReader, Output};
use crate::decode::dxva::nal::{Framing, units};
use crate::decode::{CpuImage, Image, PixelFormat, Pixels, Plane, VideoDecoder, VideoFrame, VideoOptions};
use crate::headers::{h264, hevc};
use crate::packet::{Codec as TrackCodec, Colour, Packet, Track};
use crate::time::Timebase;
use crate::{Error, Result};

/// Microseconds, the codec's times.
const MICROS: Timebase = Timebase::per_second(1_000_000);
/// Added to every time given to the codec (µs), so negative times stay positive.
const TIME_OFFSET_US: i64 = 1 << 40;
/// Images the GPU reader can lend out at once: the reader's cache of decoded pictures, what it
/// decodes ahead, the one being drawn and the GPU's frames in flight all hold one.
const GPU_IMAGES: i32 = 20;
/// The CPU reader's images: each is copied and given back at once, but the reader's buffers are
/// also where the decoder keeps its reference pictures (a reader of 3 stalled an H.264 stream with
/// more references).
const CPU_IMAGES: i32 = 20;
/// How long an input buffer is waited for before the stream is said to be stuck.
const INPUT_WAIT: Duration = Duration::from_millis(500);
/// The longest an input buffer is waited for while the decoder's images are all held elsewhere.
const HELD_WAIT: Duration = Duration::from_secs(10);
/// How long a released picture is waited for in the reader.
const IMAGE_WAIT: Duration = Duration::from_millis(200);
/// Decoded frames held for reordering before the earliest goes out anyway.
const MOST_WAITING: usize = 6;
/// How long the last frames are waited for at the end of a stream.
const DRAIN_WAIT: Duration = Duration::from_millis(1000);

const USAGE_GPU_SAMPLED_IMAGE: u64 = 1 << 8;
const USAGE_CPU_READ_OFTEN: u64 = 3;
const FORMAT_PRIVATE: i32 = 0x22;
const FORMAT_YUV_420_888: i32 = 0x23;

/// The codec's MIME type for a track's codec.
fn mime_of(codec: &TrackCodec) -> Option<&'static str> {
    Some(match codec {
        TrackCodec::H264 => "video/avc",
        TrackCodec::Hevc => "video/hevc",
        TrackCodec::Vp8 => "video/x-vnd.on2.vp8",
        TrackCodec::Vp9 => "video/x-vnd.on2.vp9",
        TrackCodec::Av1 => "video/av01",
        TrackCodec::Mpeg2 => "video/mpeg2",
        TrackCodec::Mpeg4Part2 => "video/mp4v-es",
        _ => return None,
    })
}

fn annex_b(units: &[Bytes]) -> Vec<u8> {
    let mut out = Vec::new();
    for u in units {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(u);
    }
    out
}

/// Frames the stream shows later than they're decoded (its SPS's reorder depth): held before
/// the earliest goes out, in case a decoder hands frames out in decode order. Unknown: 2.
fn reorder_depth(track: &Track) -> usize {
    let depth = match track.codec {
        TrackCodec::H264 => h264::parse_avcc(&track.config)
            .and_then(|c| c.sps.first().and_then(|s| h264::parse_sps(s)))
            .and_then(|s| s.reorder_depth()),
        TrackCodec::Hevc => hevc::parse_hvcc(&track.config)
            .and_then(|c| c.units(hevc::NAL_SPS).next().and_then(|s| hevc::parse_sps(s)))
            .map(|s| s.max_num_reorder_pics),
        TrackCodec::Vp8 | TrackCodec::Vp9 | TrackCodec::Av1 => Some(0),
        _ => None,
    };
    (depth.unwrap_or(2) as usize).min(MOST_WAITING - 1)
}

/// The parameter sets as the codec takes them: `csd-0` and `csd-1` (H.264: SPS, then PPS;
/// HEVC: all in `csd-0`), and the NAL length size of the samples.
fn parameter_sets(track: &Track) -> (Vec<Vec<u8>>, Option<u8>) {
    match track.codec {
        TrackCodec::H264 => match h264::parse_avcc(&track.config) {
            Some(c) => (vec![annex_b(&c.sps), annex_b(&c.pps)], Some(c.nal_length_size)),
            None => (Vec::new(), None),
        },
        TrackCodec::Hevc => match hevc::parse_hvcc(&track.config) {
            Some(c) => {
                let mut all: Vec<Bytes> = c.units(hevc::NAL_VPS).cloned().collect();
                all.extend(c.units(hevc::NAL_SPS).cloned());
                all.extend(c.units(hevc::NAL_PPS).cloned());
                (vec![annex_b(&all)], Some(c.nal_length_size))
            }
            None => (Vec::new(), None),
        },
        TrackCodec::Mpeg4Part2 | TrackCodec::Mpeg2 if !track.config.is_empty() => (vec![track.config.to_vec()], None),
        _ => (Vec::new(), None),
    }
}

pub struct AndroidVideoDecoder {
    name: String,
    codec: Codec,
    reader: Arc<ImageReader>,
    gpu: bool,
    timebase: Timebase,
    colour: Colour,
    /// H.264/HEVC samples' NAL length size (`None`: sent as they are).
    nal_length: Option<u8>,
    /// The parameter sets in Annex B, put in front of the first key frame after a seek.
    in_band: Vec<u8>,
    /// Packets are dropped until a key frame (after a seek).
    need_sync: bool,
    /// The parameter sets go in front of the next key frame.
    resend_sets: bool,
    /// Packet times by the time given to the codec.
    times: HashMap<i64, (i64, i64)>,
    /// A picture released to the reader whose image hasn't been taken yet: its time and length.
    awaiting: Option<(i64, i64)>,
    ready: VecDeque<VideoFrame>,
    /// Frames held for reordering ([`reorder_depth`]).
    depth: usize,
    /// The end of the stream was sent, and seen coming out.
    draining: bool,
    ended: bool,
}

pub fn open(track: &Track, options: VideoOptions) -> Result<Box<dyn VideoDecoder>> {
    let no = || Error::NoDecoder(track.codec.name());
    let mime = mime_of(&track.codec).ok_or_else(no)?;
    let video = track.video.as_ref().ok_or_else(no)?;
    if video.alpha {
        // Android's decoders drop alpha layers: the software decoder keeps them
        return Err(no());
    }
    let (w, h) = (video.width.max(2), video.height.max(2));
    let codec = Codec::decoder(mime).ok_or_else(no)?;
    let gpu = options.gpu && super::gpu_buffers();
    let reader = if gpu {
        ImageReader::new((w, h), FORMAT_PRIVATE, USAGE_GPU_SAMPLED_IMAGE, GPU_IMAGES)?
    } else {
        ImageReader::new((w, h), FORMAT_YUV_420_888, USAGE_CPU_READ_OFTEN, CPU_IMAGES)?
    };
    let format = Format::new();
    format.set_str(c"mime", mime);
    format.set_i32(c"width", w as i32);
    format.set_i32(c"height", h as i32);
    let (sets, nal_length) = parameter_sets(track);
    for (i, set) in sets.iter().enumerate() {
        let key = if i == 0 { c"csd-0" } else { c"csd-1" };
        format.set_buffer(key, set);
    }
    // as fast as it can: an export reads ahead of real time
    format.set_i32(c"priority", 1);
    format.set_i32(c"operating-rate", i16::MAX as i32);
    if !gpu {
        // flexible YUV 4:2:0 (what the reader copies)
        format.set_i32(c"color-format", 0x7f42_0888);
    }
    // SAFETY: the reader's window lives as long as the reader, which outlives the codec
    if let Err(e) = unsafe { codec.configure(&format, reader.window(), false) } {
        tracing::debug!("{mime}: the system's decoder refused {w}×{h}: {e}");
        return Err(no());
    }
    let mut codec = codec;
    codec.start()?;
    let name = format!("MediaCodec {} ({})", track.codec.name(), codec.name());
    tracing::debug!(gpu, "{name}: decoding {w}×{h}");
    Ok(Box::new(AndroidVideoDecoder {
        name,
        codec,
        reader,
        gpu,
        timebase: track.timebase,
        colour: video.colour,
        nal_length: nal_length.filter(|_| !track.config.is_empty()),
        in_band: sets.concat(),
        need_sync: true,
        resend_sets: false,
        times: HashMap::new(),
        awaiting: None,
        ready: VecDeque::new(),
        depth: reorder_depth(track),
        draining: false,
        ended: false,
    }))
}

impl AndroidVideoDecoder {
    fn time_us(&self, pts: i64) -> i64 {
        self.timebase.rescale(pts, MICROS) + TIME_OFFSET_US
    }

    /// The next free input buffer, moving decoded pictures out meanwhile so the codec has room.
    /// Time spent waiting for a picture's image to be given back (every image held by whoever
    /// reads the frames: a slow preview) doesn't count towards the codec being stuck.
    fn input(&mut self) -> Result<usize> {
        let began = Instant::now();
        let mut stuck = Duration::ZERO;
        let mut last = began;
        loop {
            if let Some(i) = self.codec.dequeue_input(2_000) {
                return Ok(i);
            }
            let held = self.awaiting.is_some();
            self.pump(Duration::ZERO)?;
            let now = Instant::now();
            if !held {
                stuck += now - last;
            }
            last = now;
            if stuck >= INPUT_WAIT || now - began >= HELD_WAIT {
                return Err(Error::Platform { what: "the decoder stopped taking data", status: -1 });
            }
        }
    }

    /// Moves at most one decoded picture into `ready`, waiting up to `wait` for the codec. Whether
    /// anything happened.
    fn pump(&mut self, wait: Duration) -> Result<bool> {
        if let Some((pts, duration)) = self.awaiting {
            let Some(image) = self.reader.next(IMAGE_WAIT) else {
                tracing::trace!(pts, "{}: its picture hasn't reached the reader", self.name);
                return Ok(false);
            };
            self.awaiting = None;
            if let Some(frame) = self.frame(image, pts, duration) {
                self.ready.push_back(frame);
            }
            return Ok(true);
        }
        if self.ended {
            return Ok(false);
        }
        match self.codec.dequeue_output(wait.as_micros() as i64) {
            Output::Buffer { index, size, time_us, flags, .. } => {
                if flags & FLAG_END_OF_STREAM != 0 {
                    self.ended = true;
                    if size == 0 {
                        self.codec.release_output(index, false);
                        return Ok(true);
                    }
                }
                let (pts, duration) = self
                    .times
                    .remove(&time_us)
                    .unwrap_or_else(|| (MICROS.rescale(time_us - TIME_OFFSET_US, self.timebase), 0));
                tracing::trace!(pts, time_us, size, flags, "{}: out", self.name);
                self.codec.release_output(index, true);
                self.awaiting = Some((pts, duration));
                // usually there at once
                self.pump(Duration::ZERO)?;
                Ok(true)
            }
            Output::FormatChanged => {
                if let Some(f) = self.codec.output_format() {
                    tracing::debug!("{}: output {f:?}", self.name);
                }
                Ok(true)
            }
            Output::TryAgain => Ok(false),
        }
    }

    /// The index of the decoded frame shown first.
    fn earliest(&self) -> Option<usize> {
        self.ready.iter().enumerate().min_by_key(|(_, f)| f.pts).map(|(i, _)| i)
    }

    /// The decoded frame shown first, once nothing still in the codec can be shown before it and
    /// the stream's reorder depth is held behind it (some decoders hand frames out in decode
    /// order); at the end, or with too many waiting (a packet the codec dropped never comes out),
    /// regardless.
    fn next_ready(&mut self) -> Option<VideoFrame> {
        let i = self.earliest()?;
        let pts = self.ready[i].pts;
        let pending = self.times.values().map(|&(p, _)| p).min();
        let ordered = pending.is_none_or(|p| p >= pts) && self.ready.len() > self.depth;
        let due = self.ended || ordered || self.ready.len() > MOST_WAITING;
        if !due {
            return None;
        }
        // packets that would have shown before it aren't coming
        self.times.retain(|_, &mut (p, _)| p >= pts);
        self.ready.remove(i)
    }

    /// The image as a frame: the buffer itself (GPU) or its planes copied (CPU).
    fn frame(&self, image: std::ptr::NonNull<ffi::AImage>, pts: i64, duration: i64) -> Option<VideoFrame> {
        let (pixels, (width, height)) = if self.gpu {
            let b = HardwareBufferRef::new(image, self.reader.clone())?;
            let size = b.size();
            (Pixels::HardwareBuffer(b), size)
        } else {
            let copied = copy_planes(image);
            unsafe { ffi::AImage_delete(image.as_ptr()) };
            let c = copied?;
            let size = (c.width, c.height);
            (Pixels::Cpu(c), size)
        };
        Some(VideoFrame { pts, duration, image: Image { pixels, colour: self.colour, width, height } })
    }
}

/// A `YUV_420_888` image's picture (its crop) copied into memory: NV12 when its chroma is
/// interleaved Cb-first, planar 4:2:0 otherwise.
fn copy_planes(image: std::ptr::NonNull<ffi::AImage>) -> Option<CpuImage> {
    let img = image.as_ptr();
    let mut rect = ffi::AImageCropRect { left: 0, top: 0, right: 0, bottom: 0 };
    let (mut w, mut h) = (0i32, 0i32);
    unsafe {
        ffi::AImage_getWidth(img, &mut w);
        ffi::AImage_getHeight(img, &mut h);
        if ffi::AImage_getCropRect(img, &mut rect) != ffi::media_status_t::AMEDIA_OK || rect.right <= rect.left {
            rect = ffi::AImageCropRect { left: 0, top: 0, right: w, bottom: h };
        }
    }
    // even, so the chroma lines up
    let (left, top) = ((rect.left.max(0) & !1) as usize, (rect.top.max(0) & !1) as usize);
    let (cw, ch) = ((rect.right - rect.left).max(2) as usize, (rect.bottom - rect.top).max(2) as usize);
    let plane = |i: i32| -> Option<(&[u8], usize, usize)> {
        let (mut data, mut len, mut row, mut px) = (std::ptr::null_mut::<u8>(), 0i32, 0i32, 0i32);
        unsafe {
            if ffi::AImage_getPlaneData(img, i, &mut data, &mut len) != ffi::media_status_t::AMEDIA_OK || data.is_null()
            {
                return None;
            }
            ffi::AImage_getPlaneRowStride(img, i, &mut row);
            ffi::AImage_getPlanePixelStride(img, i, &mut px);
            Some((std::slice::from_raw_parts(data, len.max(0) as usize), row.max(0) as usize, px.max(1) as usize))
        }
    };
    let (y, y_row, _) = plane(0)?;
    let (u, u_row, u_px) = plane(1)?;
    let (v, v_row, v_px) = plane(2)?;
    let (cw2, ch2) = (cw.div_ceil(2), ch.div_ceil(2));
    let mut luma = Vec::with_capacity(cw * ch);
    for r in 0..ch {
        let s = (top + r) * y_row + left;
        luma.extend_from_slice(y.get(s..s + cw)?);
    }
    let interleaved = u_px == 2 && v_px == 2 && v.as_ptr() as usize == u.as_ptr() as usize + 1;
    if interleaved {
        let mut uv = Vec::with_capacity(cw2 * 2 * ch2);
        for r in 0..ch2 {
            let s = (top / 2 + r) * u_row + left;
            // the U plane's slice ends a byte before the last V sample
            let row = unsafe { std::slice::from_raw_parts(u.as_ptr().add(s), cw2 * 2) };
            if s + cw2 * 2 > u.len() + 1 {
                return None;
            }
            uv.extend_from_slice(row);
        }
        return Some(CpuImage {
            width: cw as u32,
            height: ch as u32,
            format: PixelFormat::Nv12,
            planes: vec![Plane { data: luma.into(), stride: cw }, Plane { data: uv.into(), stride: cw2 * 2 }],
        });
    }
    let chroma = |p: &[u8], row: usize, px: usize| -> Option<Vec<u8>> {
        let mut out = Vec::with_capacity(cw2 * ch2);
        for r in 0..ch2 {
            let base = (top / 2 + r) * row + (left / 2) * px;
            for c in 0..cw2 {
                out.push(*p.get(base + c * px)?);
            }
        }
        Some(out)
    };
    let (cb, cr) = (chroma(u, u_row, u_px)?, chroma(v, v_row, v_px)?);
    Some(CpuImage {
        width: cw as u32,
        height: ch as u32,
        format: PixelFormat::Yuv { depth: 8, chroma_shift: (1, 1) },
        planes: vec![
            Plane { data: luma.into(), stride: cw },
            Plane { data: cb.into(), stride: cw2 },
            Plane { data: cr.into(), stride: cw2 },
        ],
    })
}

impl VideoDecoder for AndroidVideoDecoder {
    fn name(&self) -> &str {
        &self.name
    }

    fn send(&mut self, packet: &Packet) -> Result<()> {
        if self.need_sync {
            if !packet.keyframe {
                return Ok(());
            }
            self.need_sync = false;
        }
        if packet.data.is_empty() {
            return Ok(());
        }
        let index = match self.input() {
            Ok(i) => i,
            Err(e) => {
                // a codec that holds its pictures and takes nothing more (an emulator's, on a
                // stream with a B-frame pyramid): what it had is given up and decoding starts again
                // at the next key frame, rather than every packet waiting and being lost in turn
                tracing::warn!(pts = packet.pts, "{}: {e}; starting again at the next key frame", self.name);
                self.reset()?;
                if packet.keyframe {
                    self.need_sync = false;
                    self.input()?
                } else {
                    return Ok(());
                }
            }
        };
        let time = self.time_us(packet.pts);
        let prefix = std::mem::take(&mut self.resend_sets) && packet.keyframe;
        let buf = self.codec.input_buffer(index);
        let mut at = 0usize;
        let mut put = |bytes: &[u8]| -> bool {
            let Some(dst) = buf.get_mut(at..at + bytes.len()) else { return false };
            dst.copy_from_slice(bytes);
            at += bytes.len();
            true
        };
        let mut fits = true;
        if prefix {
            fits &= put(&self.in_band);
        }
        // with a configuration record the samples are length-prefixed, whatever their first bytes
        // look like (a length of 0x1c8 begins 00 00 01, as a start code does)
        match self.nal_length {
            Some(n) => {
                for unit in units(&packet.data, Framing::Length(n)) {
                    fits &= put(&[0, 0, 0, 1]) && put(unit);
                }
            }
            _ => fits &= put(&packet.data),
        }
        if !fits {
            // give the buffer back empty; the frame is lost
            let _ = self.codec.queue_input(index, 0, time as u64, 0);
            return Err(Error::Invalid(format!(
                "a frame of {} bytes doesn't fit the decoder's buffer",
                packet.data.len()
            )));
        }
        let flags = if packet.keyframe { FLAG_KEY_FRAME } else { 0 };
        self.codec.queue_input(index, at, time as u64, flags)?;
        self.times.insert(time, (packet.pts, packet.duration));
        Ok(())
    }

    fn receive(&mut self) -> Result<Option<VideoFrame>> {
        if let Some(f) = self.next_ready() {
            return Ok(Some(f));
        }
        if self.draining {
            let deadline = Instant::now() + DRAIN_WAIT;
            loop {
                if let Some(f) = self.next_ready() {
                    return Ok(Some(f));
                }
                if (self.ended && self.awaiting.is_none()) || Instant::now() >= deadline {
                    break;
                }
                self.pump(Duration::from_millis(10))?;
            }
            // what's left, in order
            return Ok(self.earliest().map(|i| self.ready.remove(i).expect("an index in range")));
        }
        while self.pump(Duration::ZERO)? {
            if let Some(f) = self.next_ready() {
                return Ok(Some(f));
            }
        }
        Ok(self.next_ready())
    }

    fn flush(&mut self) -> Result<()> {
        if self.draining {
            return Ok(());
        }
        let index = self.input()?;
        self.codec.queue_input(index, 0, 0, FLAG_END_OF_STREAM)?;
        self.draining = true;
        Ok(())
    }

    fn reset(&mut self) -> Result<()> {
        self.codec.flush()?;
        if self.awaiting.take().is_some() {
            // a picture already on its way to the reader
            if let Some(i) = self.reader.next(Duration::from_millis(50)) {
                unsafe { ffi::AImage_delete(i.as_ptr()) };
            }
        }
        self.reader.discard_all();
        self.ready.clear();
        self.times.clear();
        self.draining = false;
        self.ended = false;
        self.need_sync = true;
        self.resend_sets = !self.in_band.is_empty();
        Ok(())
    }
}
