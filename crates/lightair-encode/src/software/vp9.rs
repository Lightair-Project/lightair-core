//! VP9 in software through libvpx (`lightair-vpx`), with VP9 alpha: the WebM export and the web's
//! transparent-overlay format.
//!
//! Frames come in memory ([`Frame`]); pictures reach the sink as [`EncodedVideo`] (VP9 frames,
//! superframes where libvpx packs a hidden alt-ref frame with the one that shows it). Settings
//! follow [`VideoSettings`]: `quality` is constant quality (libvpx's `--end-usage=q`, cq level
//! `(1 - quality) × 63`, under `max_bitrate_kbps` as constrained quality when one is given),
//! otherwise the bitrate is the average (variable bitrate; constant for `realtime`);
//! `allow_reordering` off means no look-ahead and no alt-ref frames (the pictures leave in the
//! frame call that fed them). Exports leave the speed at libvpx's good-quality preset 1 with row
//! multithreading ([`Options`] has the rest, and two-pass encoding).
//!
//! **Alpha** (`settings.alpha` set): the alpha plane is encoded as a second VP9 stream whose
//! luma is the alpha and whose chroma is flat, with keyframes at the same fixed interval as the
//! colour stream's, and each frame's alpha packet is handed to the alpha sink just before the
//! colour packet it belongs to reaches the sink: a WebM writer stores it in that block's
//! `BlockAdditions` (`Recorder::write_with_alpha`). `Frame::Bgra` carries straight (not
//! premultiplied) alpha for this.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

use lightair_vpx as vpx;

use crate::Error;
use crate::encoder::{EncodedVideo, VideoEncode, VideoOutput, VideoSettings, VideoSink};
use crate::format::{Color, VideoCodec, VideoFormat};
use crate::video_config::{Vp9Chroma, vp9_config};

/// One picture in memory, rows top to bottom. Strides are in bytes for 8-bit planes and in
/// samples for the `u16` ones.
#[derive(Debug, Clone, Copy)]
pub enum Frame<'a> {
    /// 8-bit 4:2:0, three planes.
    I420 { y: &'a [u8], u: &'a [u8], v: &'a [u8], y_stride: usize, uv_stride: usize },
    /// 8-bit 4:2:0 with an alpha plane at full size.
    I420A { y: &'a [u8], u: &'a [u8], v: &'a [u8], a: &'a [u8], y_stride: usize, uv_stride: usize, a_stride: usize },
    /// 8-bit 4:2:0, luma then interleaved Cb/Cr.
    Nv12 { y: &'a [u8], uv: &'a [u8], y_stride: usize, uv_stride: usize },
    /// 10-bit 4:2:0 in the high bits of 16-bit samples (what a 10-bit decoder or the GPU's last
    /// pass gives), luma then interleaved Cb/Cr.
    P010 { y: &'a [u16], uv: &'a [u16], y_stride: usize, uv_stride: usize },
    /// 10-bit 4:2:0 in the low bits of 16-bit samples, three planes.
    I42010 { y: &'a [u16], u: &'a [u16], v: &'a [u16], y_stride: usize, uv_stride: usize },
    /// 8-bit BGRA with straight alpha, converted to limited-range YCbCr with the settings'
    /// matrix (chroma averaged over 2×2 blocks); 10-bit streams get 10-bit samples.
    Bgra { data: &'a [u8], stride: usize },
}

/// libvpx knobs beyond [`VideoSettings`].
#[derive(Debug, Clone)]
pub struct Options {
    /// Speed: 0 (slowest, best) to 5 for good quality; ignored (6) for `realtime`.
    pub cpu_used: i32,
    /// Worker threads; 0: the machine's cores (at most 16).
    pub threads: u32,
    /// log2 of the tile columns.
    pub tile_columns: u8,
    /// Frames of look-ahead for alt-ref frames and rate control (0 to 25) when the settings
    /// allow reordering.
    pub lag_in_frames: u32,
    /// Two-pass: [`vpx::Pass::First`] to gather statistics ([`Encoder::take_stats`]; no packets
    /// reach the sink), then [`vpx::Pass::Last`] with them.
    pub pass: vpx::Pass,
}

impl Default for Options {
    fn default() -> Options {
        Options { cpu_used: 1, threads: 0, tile_columns: 2, lag_in_frames: 25, pass: vpx::Pass::Single }
    }
}

/// Receives a frame's alpha packet (its program time, then the VP9 frame) just before that
/// frame's colour packet reaches the sink.
pub type AlphaSink = Box<dyn FnMut(i64, Vec<u8>) + Send>;

struct Stream {
    encoder: vpx::Encoder,
    ready: VecDeque<vpx::Packet>,
}

impl Stream {
    fn new(config: vpx::EncoderConfig) -> Result<Stream, Error> {
        Ok(Stream { encoder: vpx::Encoder::new(config).map_err(unsupported)?, ready: VecDeque::new() })
    }

    fn encode(&mut self, input: &vpx::Input<'_>, index: i64, keyframe: bool) -> Result<(), Error> {
        self.encoder.encode(input, index, 1, keyframe).map_err(unsupported)?;
        while let Some(p) = self.encoder.next_packet() {
            self.ready.push_back(p);
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), Error> {
        self.encoder.flush().map_err(unsupported)?;
        while let Some(p) = self.encoder.next_packet() {
            self.ready.push_back(p);
        }
        Ok(())
    }
}

fn unsupported(e: vpx::Error) -> Error {
    match e {
        vpx::Error::Unavailable => Error::Unsupported("this build has no libvpx, so no VP9 encoder".into()),
        e => Error::Unsupported(format!("VP9 encoder: {e}")),
    }
}

struct Inner {
    colour: Stream,
    alpha: Option<Stream>,
    scratch: Scratch,
    /// The program time of each frame fed, by frame number.
    times: BTreeMap<i64, i64>,
    next_index: i64,
    format: Option<Arc<VideoFormat>>,
    /// The alpha stream's flat chroma (allocated once).
    flat: Vec<u8>,
}

pub struct Encoder {
    inner: Mutex<Inner>,
    sink: Mutex<VideoSink>,
    alpha_sink: Mutex<Option<AlphaSink>>,
    settings: VideoSettings,
    depth: u8,
    bitrate_kbps: std::sync::atomic::AtomicU32,
    keyframe_wanted: std::sync::atomic::AtomicBool,
    packets: std::sync::atomic::AtomicU64,
}

fn vp9_level(width: u32, height: u32, fps: f64) -> u8 {
    // (level × 10, max luma samples per second, max luma picture size)
    const LEVELS: [(u8, u64, u64); 14] = [
        (10, 829_440, 36_864),
        (11, 2_764_800, 73_728),
        (20, 4_608_000, 122_880),
        (21, 9_216_000, 245_760),
        (30, 20_736_000, 552_960),
        (31, 36_864_000, 983_040),
        (40, 83_558_400, 2_228_224),
        (41, 160_432_128, 2_228_224),
        (50, 311_951_360, 8_912_896),
        (51, 588_251_136, 8_912_896),
        (52, 1_176_502_272, 8_912_896),
        (60, 1_176_502_272, 35_651_584),
        (61, 2_353_004_544, 35_651_584),
        (62, 4_706_009_088, 35_651_584),
    ];
    let size = width as u64 * height as u64;
    let rate = (size as f64 * fps).ceil() as u64;
    LEVELS.iter().find(|&&(_, r, s)| rate <= r && size <= s).map_or(62, |l| l.0)
}

impl Encoder {
    /// An encoder for `settings` (VP9; even or odd sizes; 8-bit, or 10-bit when `input` is
    /// [`crate::encoder::InputFormat::P010`]); pictures go to `sink` on the thread that calls
    /// [`Encoder::encode`]. With `settings.alpha` set, `alpha_sink` takes the alpha stream's
    /// packets.
    pub fn new(
        settings: VideoSettings,
        options: Options,
        sink: VideoSink,
        alpha_sink: Option<AlphaSink>,
    ) -> Result<Encoder, Error> {
        if settings.codec != VideoCodec::Vp9 {
            return Err(Error::Unsupported(format!("the VP9 encoder makes VP9 only, not {}", settings.codec.name())));
        }
        if settings.width == 0 || settings.height == 0 {
            return Err(Error::Unsupported("an empty picture size".into()));
        }
        let with_alpha = settings.alpha.is_some();
        if with_alpha && alpha_sink.is_none() {
            return Err(Error::Unsupported("VP9 with alpha needs an alpha sink for the second stream".into()));
        }
        let depth = if settings.input == crate::encoder::InputFormat::P010 { 10 } else { 8 };
        let fps = settings.fps_num.max(1) as f64 / settings.fps_den.max(1) as f64;
        let mut config = vpx::EncoderConfig::vp9(
            settings.width,
            settings.height,
            (settings.fps_den.max(1), settings.fps_num.max(1)),
        );
        config.bit_depth = depth;
        config.matrix = settings.color.matrix as u8;
        config.full_range = settings.color.full_range;
        config.pass = options.pass.clone();
        config.cpu_used = options.cpu_used;
        config.tile_columns = options.tile_columns;
        if options.threads != 0 {
            config.threads = options.threads;
        }
        // keyframes at a fixed interval when the alpha stream must cut at the same frames
        let key_frames = crate::encoder::keyframe_frames(&settings);
        config.keyframe_max = key_frames;
        config.keyframe_min = if with_alpha { key_frames } else { 0 };
        if settings.realtime {
            config.deadline = vpx::Deadline::Realtime;
            config.cpu_used = 6;
            config.lag_in_frames = 0;
            config.auto_alt_ref = false;
            config.row_mt = true;
        } else if settings.allow_reordering {
            config.lag_in_frames = options.lag_in_frames;
            config.auto_alt_ref = options.lag_in_frames > 0;
        } else {
            config.lag_in_frames = 0;
            config.auto_alt_ref = false;
        }
        config.rate = match (settings.quality, settings.realtime) {
            (Some(q), _) => {
                let cq_level = ((1.0 - q.clamp(0.0, 1.0)) * 63.0).round() as u8;
                match settings.max_bitrate_kbps {
                    Some(kbps) => vpx::RateControl::ConstrainedQuality { kbps, cq_level },
                    None => vpx::RateControl::ConstantQuality { cq_level },
                }
            }
            (None, true) => vpx::RateControl::Cbr { kbps: settings.bitrate_kbps },
            (None, false) => vpx::RateControl::Vbr { kbps: settings.bitrate_kbps },
        };
        let alpha = if with_alpha {
            // 8-bit, full range, flat chroma; the alpha is fidelity-critical at edges and cheap
            // elsewhere, so it gets a high constant quality
            let mut a = config.clone();
            a.bit_depth = 8;
            a.matrix = 2;
            a.full_range = true;
            a.rate = match config.rate {
                vpx::RateControl::ConstantQuality { cq_level } => {
                    vpx::RateControl::ConstantQuality { cq_level: cq_level.min(16) }
                }
                _ => vpx::RateControl::ConstantQuality {
                    cq_level: settings.alpha_quality.map_or(12, |q| ((1.0 - q.clamp(0.0, 1.0)) * 63.0).round() as u8),
                },
            };
            a.pass = vpx::Pass::Single;
            Some(Stream::new(a)?)
        } else {
            None
        };
        let colour = Stream::new(config)?;
        let (w, h) = (settings.width as usize, settings.height as usize);
        let flat = vec![128u8; w.div_ceil(2) * h.div_ceil(2)];
        let _ = fps;
        Ok(Encoder {
            inner: Mutex::new(Inner {
                colour,
                alpha,
                scratch: Scratch::default(),
                times: BTreeMap::new(),
                next_index: 0,
                format: None,
                flat,
            }),
            sink: Mutex::new(sink),
            alpha_sink: Mutex::new(alpha_sink),
            bitrate_kbps: std::sync::atomic::AtomicU32::new(settings.bitrate_kbps),
            keyframe_wanted: std::sync::atomic::AtomicBool::new(true),
            packets: std::sync::atomic::AtomicU64::new(0),
            settings,
            depth,
        })
    }

    pub fn settings(&self) -> &VideoSettings {
        &self.settings
    }

    /// Encodes `frame`, shown at `pts_ns`; a keyframe when `keyframe` or one was asked for.
    /// Packets that became ready (libvpx looks ahead, so these are usually earlier frames')
    /// reach the sink before this returns.
    pub fn encode(&self, frame: Frame<'_>, pts_ns: i64, keyframe: bool) -> Result<(), Error> {
        use std::sync::atomic::Ordering;
        let force = keyframe | self.keyframe_wanted.swap(false, Ordering::AcqRel);
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let result = self.encode_locked(&mut inner, &frame, pts_ns, force);
        let out = result.and_then(|()| self.deliver(&mut inner));
        drop(inner);
        match out {
            Ok(outputs) => {
                self.send(outputs);
                Ok(())
            }
            Err(e) => {
                if force {
                    self.keyframe_wanted.store(true, Ordering::Release);
                }
                Err(e)
            }
        }
    }

    fn encode_locked(&self, inner: &mut Inner, frame: &Frame<'_>, pts_ns: i64, force: bool) -> Result<(), Error> {
        let Inner { colour, alpha, scratch, times, next_index, flat, .. } = inner;
        let want_alpha = alpha.is_some();
        let prepared = prepare(
            frame,
            scratch,
            self.settings.width as usize,
            self.settings.height as usize,
            self.depth,
            &self.settings.color,
            want_alpha,
        )?;
        let index = *next_index;
        *next_index += 1;
        times.insert(index, pts_ns);
        let input = vpx::Input { planes: prepared.planes, strides: prepared.strides };
        colour.encode(&input, index, force)?;
        if let Some(stream) = alpha {
            let (a, a_stride) = prepared.alpha.ok_or(Error::Invalid("VP9 with alpha needs a picture with alpha"))?;
            let cw = (self.settings.width as usize).div_ceil(2);
            let alpha_input = vpx::Input { planes: [a, &flat[..], &flat[..]], strides: [a_stride, cw, cw] };
            stream.encode(&alpha_input, index, force)?;
        }
        Ok(())
    }

    /// Pairs up what both streams have finished.
    fn deliver(&self, inner: &mut Inner) -> Result<Vec<Output>, Error> {
        let mut outputs = Vec::new();
        loop {
            if inner.colour.ready.is_empty() {
                break;
            }
            let alpha_data = match &mut inner.alpha {
                Some(a) => {
                    if a.ready.is_empty() {
                        break;
                    }
                    a.ready.pop_front().map(|p| p.data)
                }
                None => None,
            };
            let Some(packet) = inner.colour.ready.pop_front() else { break };
            let pts_ns = inner.times.get(&packet.pts).copied().unwrap_or(0);
            // frames before this one are done
            inner.times = inner.times.split_off(&packet.pts);
            let format = match &inner.format {
                Some(_) => None,
                None => {
                    let f = Arc::new(self.format());
                    inner.format = Some(f.clone());
                    Some(f)
                }
            };
            outputs.push(Output {
                alpha: alpha_data.map(|d| (pts_ns, d)),
                video: EncodedVideo {
                    data: packet.data,
                    pts_ns,
                    dts_ns: pts_ns,
                    keyframe: packet.keyframe,
                    codec: VideoCodec::Vp9,
                    format,
                },
            });
        }
        Ok(outputs)
    }

    fn format(&self) -> VideoFormat {
        let s = &self.settings;
        let level = vp9_level(s.width, s.height, s.fps_num.max(1) as f64 / s.fps_den.max(1) as f64);
        let profile = if self.depth > 8 { 2 } else { 0 };
        let config = vp9_config(profile, level, self.depth, Vp9Chroma::Yuv420, &s.color);
        let mut f =
            VideoFormat::with_config(VideoCodec::Vp9, s.width, s.height, (s.fps_num, s.fps_den), config, s.color);
        if s.alpha.is_some() {
            f = f.with_alpha(Vec::new());
        }
        f
    }

    fn send(&self, outputs: Vec<Output>) {
        use std::sync::atomic::Ordering;
        for out in outputs {
            if let Some((pts, data)) = out.alpha
                && let Some(sink) = self.alpha_sink.lock().unwrap_or_else(|e| e.into_inner()).as_mut()
            {
                sink(pts, data);
            }
            self.packets.fetch_add(1, Ordering::Relaxed);
            (self.sink.lock().unwrap_or_else(|e| e.into_inner()))(VideoOutput::Packet(out.video));
        }
    }

    /// The first pass's statistics, for [`vpx::Pass::Last`] (call after [`Encoder::finish`]).
    pub fn take_stats(&self) -> Vec<u8> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).colour.encoder.take_stats()
    }

    /// Encodes every frame still held; their packets reach the sink before this returns. No
    /// frames may follow.
    pub fn finish(&self) -> Result<(), Error> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.colour.flush()?;
        if let Some(a) = &mut inner.alpha {
            a.flush()?;
        }
        let outputs = self.deliver(&mut inner)?;
        drop(inner);
        self.send(outputs);
        Ok(())
    }

    pub fn request_keyframe(&self) {
        self.keyframe_wanted.store(true, std::sync::atomic::Ordering::Release);
    }

    pub fn set_bitrate(&self, kbps: u32) {
        self.bitrate_kbps.store(kbps, std::sync::atomic::Ordering::Release);
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let _ = inner.colour.encoder.set_bitrate(kbps);
    }

    pub fn bitrate_kbps(&self) -> u32 {
        self.bitrate_kbps.load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn packets(&self) -> u64 {
        self.packets.load(std::sync::atomic::Ordering::Relaxed)
    }
}

struct Output {
    alpha: Option<(i64, Vec<u8>)>,
    video: EncodedVideo,
}

impl VideoEncode for Encoder {
    fn settings(&self) -> &VideoSettings {
        Encoder::settings(self)
    }

    fn request_keyframe(&self) {
        Encoder::request_keyframe(self)
    }

    fn set_bitrate(&self, kbps: u32) {
        Encoder::set_bitrate(self, kbps)
    }

    fn bitrate_kbps(&self) -> u32 {
        Encoder::bitrate_kbps(self)
    }

    fn using_hardware(&self) -> bool {
        false
    }

    fn packets(&self) -> u64 {
        Encoder::packets(self)
    }

    fn flush(&self) {
        let _ = self.finish();
    }
}

// ---------------------------------------------------------------------------------------------
// Pictures into the planes an encoder takes (shared with the AV1 encoder)

#[derive(Default)]
pub(crate) struct Scratch {
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
    a: Vec<u8>,
}

pub(crate) struct Prepared<'a> {
    /// Y, Cb, Cr as bytes: one per sample, or two (little-endian) for 10-bit.
    pub planes: [&'a [u8]; 3],
    /// In bytes.
    pub strides: [usize; 3],
    pub alpha: Option<(&'a [u8], usize)>,
}

fn u16_bytes(s: &[u16]) -> &[u8] {
    vpx::sample_bytes(s)
}

fn check(len: usize, stride: usize, row: usize, rows: usize) -> Result<(), Error> {
    if rows > 0 && (stride < row || len < stride * (rows - 1) + row) {
        return Err(Error::Invalid("a frame's plane is smaller than its size and stride"));
    }
    Ok(())
}

/// The planes of `frame` as a `depth`-bit 4:2:0 encoder takes them, converting only what isn't
/// already in that layout.
pub(crate) fn prepare<'s>(
    frame: &Frame<'s>,
    scratch: &'s mut Scratch,
    w: usize,
    h: usize,
    depth: u8,
    color: &Color,
    want_alpha: bool,
) -> Result<Prepared<'s>, Error> {
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    let bytes = if depth > 8 { 2 } else { 1 };
    let mismatch = || Error::Invalid("the frame's format doesn't match the encoder's bit depth");
    match *frame {
        Frame::I420 { y, u, v, y_stride, uv_stride } | Frame::I420A { y, u, v, y_stride, uv_stride, .. } => {
            if depth != 8 {
                return Err(mismatch());
            }
            check(y.len(), y_stride, w, h)?;
            check(u.len(), uv_stride, cw, ch)?;
            check(v.len(), uv_stride, cw, ch)?;
            let alpha = match *frame {
                Frame::I420A { a, a_stride, .. } => {
                    check(a.len(), a_stride, w, h)?;
                    Some((a, a_stride))
                }
                _ => None,
            };
            Ok(Prepared { planes: [y, u, v], strides: [y_stride, uv_stride, uv_stride], alpha })
        }
        Frame::Nv12 { y, uv, y_stride, uv_stride } => {
            if depth != 8 {
                return Err(mismatch());
            }
            check(y.len(), y_stride, w, h)?;
            check(uv.len(), uv_stride, cw * 2, ch)?;
            scratch.u.resize(cw * ch, 0);
            scratch.v.resize(cw * ch, 0);
            for r in 0..ch {
                let src = &uv[r * uv_stride..r * uv_stride + cw * 2];
                for (x, pair) in src.as_chunks::<2>().0.iter().enumerate() {
                    scratch.u[r * cw + x] = pair[0];
                    scratch.v[r * cw + x] = pair[1];
                }
            }
            Ok(Prepared { planes: [y, &scratch.u, &scratch.v], strides: [y_stride, cw, cw], alpha: None })
        }
        Frame::P010 { y, uv, y_stride, uv_stride } => {
            if depth != 10 {
                return Err(mismatch());
            }
            check(y.len(), y_stride, w, h)?;
            check(uv.len(), uv_stride, cw * 2, ch)?;
            // 10 bits in the high bits of each sample → the low bits
            scratch.y.resize(w * h * 2, 0);
            scratch.u.resize(cw * ch * 2, 0);
            scratch.v.resize(cw * ch * 2, 0);
            for r in 0..h {
                for (x, &s) in y[r * y_stride..r * y_stride + w].iter().enumerate() {
                    let o = (r * w + x) * 2;
                    scratch.y[o..o + 2].copy_from_slice(&(s >> 6).to_le_bytes());
                }
            }
            for r in 0..ch {
                for (x, pair) in uv[r * uv_stride..r * uv_stride + cw * 2].as_chunks::<2>().0.iter().enumerate() {
                    let o = (r * cw + x) * 2;
                    scratch.u[o..o + 2].copy_from_slice(&(pair[0] >> 6).to_le_bytes());
                    scratch.v[o..o + 2].copy_from_slice(&(pair[1] >> 6).to_le_bytes());
                }
            }
            Ok(Prepared { planes: [&scratch.y, &scratch.u, &scratch.v], strides: [w * 2, cw * 2, cw * 2], alpha: None })
        }
        Frame::I42010 { y, u, v, y_stride, uv_stride } => {
            if depth != 10 {
                return Err(mismatch());
            }
            check(y.len(), y_stride, w, h)?;
            check(u.len(), uv_stride, cw, ch)?;
            check(v.len(), uv_stride, cw, ch)?;
            Ok(Prepared {
                planes: [u16_bytes(y), u16_bytes(u), u16_bytes(v)],
                strides: [y_stride * 2, uv_stride * 2, uv_stride * 2],
                alpha: None,
            })
        }
        Frame::Bgra { data, stride } => {
            check(data.len(), stride, w * 4, h)?;
            scratch.y.resize(w * h * bytes, 0);
            scratch.u.resize(cw * ch * bytes, 0);
            scratch.v.resize(cw * ch * bytes, 0);
            if want_alpha {
                scratch.a.resize(w * h, 0);
            }
            bgra_to_yuv(data, stride, w, h, depth, color, scratch, want_alpha);
            Ok(Prepared {
                planes: [&scratch.y, &scratch.u, &scratch.v],
                strides: [w * bytes, cw * bytes, cw * bytes],
                alpha: want_alpha.then_some((&scratch.a[..], w)),
            })
        }
    }
}

/// BGRA to limited-range 4:2:0 at `depth` bits with the colour's matrix, in fixed point; chroma
/// is the average of each 2×2 block (the last row and column repeat for odd sizes).
#[allow(clippy::too_many_arguments)]
fn bgra_to_yuv(
    data: &[u8],
    stride: usize,
    w: usize,
    h: usize,
    depth: u8,
    color: &Color,
    out: &mut Scratch,
    alpha: bool,
) {
    let (kr, kb) = match color.matrix {
        9 => (0.2627f64, 0.0593f64),
        5 | 6 => (0.299, 0.114),
        _ => (0.2126, 0.0722),
    };
    let kg = 1.0 - kr - kb;
    let up = 1u32 << (depth - 8);
    let (y_scale, y_off, c_scale) = if color.full_range {
        ((255 * up) as f64, 0.0, (255 * up) as f64)
    } else {
        ((219 * up) as f64, (16 * up) as f64, (224 * up) as f64)
    };
    let q = 65536.0 / 255.0;
    let (yr, yg, yb) = ((kr * y_scale * q) as i64, (kg * y_scale * q) as i64, (kb * y_scale * q) as i64);
    let cb_d = 2.0 * (1.0 - kb);
    let cr_d = 2.0 * (1.0 - kr);
    let (cbr, cbg, cbb) =
        ((-kr / cb_d * c_scale * q) as i64, (-kg / cb_d * c_scale * q) as i64, (0.5 * c_scale * q) as i64);
    let (crr, crg, crb) =
        ((0.5 * c_scale * q) as i64, (-kg / cr_d * c_scale * q) as i64, (-kb / cr_d * c_scale * q) as i64);
    let y_off = (y_off * 65536.0 + 32768.0) as i64;
    let mid = ((128 * up) as i64) << 16;
    let wide = depth > 8;
    let max = ((1u32 << depth) - 1) as i64;
    let put = |buf: &mut [u8], i: usize, v: i64| {
        let v = v.clamp(0, max);
        if wide {
            buf[i * 2..i * 2 + 2].copy_from_slice(&(v as u16).to_le_bytes());
        } else {
            buf[i] = v as u8;
        }
    };
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    for r in 0..h {
        let row = &data[r * stride..r * stride + w * 4];
        for x in 0..w {
            let (b, g, rd) = (row[x * 4] as i64, row[x * 4 + 1] as i64, row[x * 4 + 2] as i64);
            put(&mut out.y, r * w + x, (yr * rd + yg * g + yb * b + y_off) >> 16);
            if alpha {
                out.a[r * w + x] = row[x * 4 + 3];
            }
        }
    }
    for cy in 0..ch {
        for cx in 0..cw {
            let (mut sr, mut sg, mut sb) = (0i64, 0i64, 0i64);
            for (dy, dx) in [(0, 0), (0, 1), (1, 0), (1, 1)] {
                let (py, px) = ((cy * 2 + dy).min(h - 1), (cx * 2 + dx).min(w - 1));
                let at = py * stride + px * 4;
                sb += data[at] as i64;
                sg += data[at + 1] as i64;
                sr += data[at + 2] as i64;
            }
            // the sums are of four pixels: two more bits of shift
            let cb = (cbr * sr + cbg * sg + cbb * sb + mid * 4 + (1 << 17)) >> 18;
            let cr = (crr * sr + crg * sg + crb * sb + mid * 4 + (1 << 17)) >> 18;
            put(&mut out.u, cy * cw + cx, cb);
            put(&mut out.v, cy * cw + cx, cr);
        }
    }
}
