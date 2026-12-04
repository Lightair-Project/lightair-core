//! AV1 in software through rav1e (BSD-2-Clause): the export path where no GPU encodes AV1.
//! Mature and slow: [`Options::speed`] 0 is the best compression, 10 the fastest; the default
//! (6) is what an export waits for, 8 suits a quick pass.
//!
//! Frames come in memory ([`Frame`], the same type as the VP9 encoder's); pictures reach the sink
//! as [`EncodedVideo`] in decode order, each one temporal unit in the low-overhead OBU format MP4
//! and Matroska store (no temporal delimiter), the first with the stream's format: the `av1C`
//! record with the sequence header. `settings.quality` is constant quality (a quantizer from
//! `(1 - quality)`), otherwise the bitrate is the target; `allow_reordering` off makes the
//! encoder low-latency (no frame reordering: `dts = pts`). 8-bit, or 10-bit when `input` is
//! [`InputFormat::P010`]. No alpha: AV1's alpha is a second stream in its own track, which this
//! doesn't make.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use rav1e::prelude::{
    ChromaSamplePosition, ChromaSampling, ColorDescription, ColorPrimaries, Config, Context, EncoderConfig,
    EncoderStatus, FrameParameters, FrameType, FrameTypeOverride, MatrixCoefficients, PixelRange, Rational,
    SpeedSettings, TransferCharacteristics,
};

pub use super::vp9::Frame;
use super::vp9::{Scratch, prepare};
use crate::Error;
use crate::encoder::{EncodedVideo, InputFormat, VideoEncode, VideoOutput, VideoSettings, VideoSink};
use crate::format::{Color, VideoCodec, VideoFormat};
use crate::video_config::{Av1Params, av1_config};

/// rav1e knobs beyond [`VideoSettings`].
#[derive(Debug, Clone)]
pub struct Options {
    /// 0 (slowest, smallest) to 10 (fastest).
    pub speed: u8,
    /// Worker threads; 0: the machine's cores.
    pub threads: usize,
    /// Tile columns and rows (powers of two); rav1e's threads work on tiles, so one tile is one
    /// thread. `None`: chosen from the picture size.
    pub tiles: Option<(usize, usize)>,
}

/// Tiles of about 640×360 or larger, at most 4 columns and 4 rows, powers of two.
fn auto_tiles(width: u32, height: u32) -> (usize, usize) {
    let pow2 = |n: u32, max: usize| (1usize << (n.max(1).ilog2())).min(max);
    (pow2(width / 640, 4), pow2(height / 360, 4))
}

impl Default for Options {
    fn default() -> Options {
        Options { speed: 6, threads: 0, tiles: None }
    }
}

enum Ctx {
    Eight(Context<u8>),
    Ten(Context<u16>),
}

struct Inner {
    ctx: Ctx,
    scratch: Scratch,
    times: BTreeMap<u64, i64>,
    next_index: u64,
    /// Packets emitted so far, for decode times.
    emitted: u64,
    first_pts_ns: Option<i64>,
    format: Option<Arc<VideoFormat>>,
    finished: bool,
}

pub struct Encoder {
    inner: Mutex<Inner>,
    sink: Mutex<VideoSink>,
    settings: VideoSettings,
    depth: u8,
    bitrate_kbps: AtomicU32,
    keyframe_wanted: AtomicBool,
    packets: AtomicU64,
}

fn level_idx(width: u32, height: u32, fps: f64) -> u8 {
    // (seq_level_idx, max picture size, max display rate in luma samples per second)
    const LEVELS: [(u8, u64, u64); 11] = [
        (0, 147_456, 4_423_680),
        (1, 278_784, 8_363_520),
        (4, 665_856, 19_975_680),
        (5, 1_065_024, 31_950_720),
        (8, 2_359_296, 70_778_880),
        (9, 2_359_296, 141_557_760),
        (12, 8_912_896, 267_386_880),
        (13, 8_912_896, 534_773_760),
        (14, 8_912_896, 1_069_547_520),
        (15, 8_912_896, 1_069_547_520),
        (16, 35_651_584, 1_069_547_520),
    ];
    let size = width as u64 * height as u64;
    let rate = (size as f64 * fps).ceil() as u64;
    LEVELS.iter().find(|&&(_, s, r)| size <= s && rate <= r).map_or(19, |l| l.0)
}

fn colour_description(color: &Color) -> ColorDescription {
    ColorDescription {
        color_primaries: match color.primaries {
            1 => ColorPrimaries::BT709,
            5 => ColorPrimaries::BT470BG,
            6 => ColorPrimaries::BT601,
            9 => ColorPrimaries::BT2020,
            _ => ColorPrimaries::Unspecified,
        },
        transfer_characteristics: match color.transfer {
            1 => TransferCharacteristics::BT709,
            6 => TransferCharacteristics::BT601,
            13 => TransferCharacteristics::SRGB,
            16 => TransferCharacteristics::SMPTE2084,
            18 => TransferCharacteristics::HLG,
            _ => TransferCharacteristics::Unspecified,
        },
        matrix_coefficients: match color.matrix {
            0 => MatrixCoefficients::Identity,
            1 => MatrixCoefficients::BT709,
            6 => MatrixCoefficients::BT601,
            9 => MatrixCoefficients::BT2020NCL,
            _ => MatrixCoefficients::Unspecified,
        },
    }
}

fn unsupported(what: &str, e: impl std::fmt::Display) -> Error {
    Error::Unsupported(format!("AV1 encoder: {what}: {e}"))
}

impl Encoder {
    /// An encoder for `settings` (AV1, 4:2:0); pictures go to `sink` on the thread that calls
    /// [`Encoder::encode`] or [`Encoder::finish`].
    pub fn new(settings: VideoSettings, options: Options, sink: VideoSink) -> Result<Encoder, Error> {
        if settings.codec != VideoCodec::Av1 {
            return Err(Error::Unsupported(format!("the AV1 encoder makes AV1 only, not {}", settings.codec.name())));
        }
        if settings.width == 0 || settings.height == 0 {
            return Err(Error::Unsupported("an empty picture size".into()));
        }
        let depth = if settings.input == InputFormat::P010 { 10 } else { 8 };
        let fps = settings.fps_num.max(1) as f64 / settings.fps_den.max(1) as f64;
        let key_frames = crate::encoder::keyframe_frames(&settings) as u64;
        let mut enc = EncoderConfig::with_speed_preset(options.speed.min(10));
        enc.width = settings.width as usize;
        enc.height = settings.height as usize;
        enc.bit_depth = depth as usize;
        enc.chroma_sampling = ChromaSampling::Cs420;
        enc.chroma_sample_position = ChromaSamplePosition::Unknown;
        enc.time_base = Rational::new(settings.fps_den.max(1) as u64, settings.fps_num.max(1) as u64);
        enc.max_key_frame_interval = key_frames;
        enc.min_key_frame_interval = 0;
        enc.low_latency = !settings.allow_reordering || settings.realtime;
        enc.pixel_range = if settings.color.full_range { PixelRange::Full } else { PixelRange::Limited };
        enc.color_description = Some(colour_description(&settings.color));
        enc.level_idx = Some(level_idx(settings.width, settings.height, fps));
        enc.speed_settings = SpeedSettings::from_preset(options.speed.min(10));
        let (cols, rows) = options.tiles.unwrap_or_else(|| auto_tiles(settings.width, settings.height));
        enc.tile_cols = cols;
        enc.tile_rows = rows;
        match settings.quality {
            Some(q) => enc.quantizer = (20.0 + (1.0 - q.clamp(0.0, 1.0)) * 200.0).round() as usize,
            None => enc.bitrate = settings.bitrate_kbps.saturating_mul(1000).min(i32::MAX as u32) as i32,
        }
        let threads = if options.threads == 0 {
            std::thread::available_parallelism().map_or(1, |n| n.get())
        } else {
            options.threads
        };
        let config = Config::new().with_encoder_config(enc).with_threads(threads);
        let ctx = if depth > 8 {
            Ctx::Ten(config.new_context().map_err(|e| unsupported("configuration", e))?)
        } else {
            Ctx::Eight(config.new_context().map_err(|e| unsupported("configuration", e))?)
        };
        Ok(Encoder {
            inner: Mutex::new(Inner {
                ctx,
                scratch: Scratch::default(),
                times: BTreeMap::new(),
                next_index: 0,
                emitted: 0,
                first_pts_ns: None,
                format: None,
                finished: false,
            }),
            sink: Mutex::new(sink),
            bitrate_kbps: AtomicU32::new(settings.bitrate_kbps),
            keyframe_wanted: AtomicBool::new(true),
            packets: AtomicU64::new(0),
            settings,
            depth,
        })
    }

    pub fn settings(&self) -> &VideoSettings {
        &self.settings
    }

    /// Encodes `frame`, shown at `pts_ns`; a keyframe when `keyframe` or one was asked for.
    /// Packets that became ready (the encoder looks ahead and reorders) reach the sink before
    /// this returns.
    pub fn encode(&self, frame: Frame<'_>, pts_ns: i64, keyframe: bool) -> Result<(), Error> {
        let force = keyframe | self.keyframe_wanted.swap(false, Ordering::AcqRel);
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let result = self.feed(&mut inner, &frame, pts_ns, force);
        let outputs = match result {
            Ok(()) => self.collect(&mut inner),
            Err(e) => {
                if force {
                    self.keyframe_wanted.store(true, Ordering::Release);
                }
                return Err(e);
            }
        };
        drop(inner);
        self.send(outputs?);
        Ok(())
    }

    fn feed(&self, inner: &mut Inner, frame: &Frame<'_>, pts_ns: i64, force: bool) -> Result<(), Error> {
        if inner.finished {
            return Err(Error::Invalid("the AV1 encoder was finished"));
        }
        let (w, h) = (self.settings.width as usize, self.settings.height as usize);
        let Inner { ctx, scratch, times, next_index, first_pts_ns, .. } = inner;
        let prepared = prepare(frame, scratch, w, h, self.depth, &self.settings.color, false)?;
        times.insert(*next_index, pts_ns);
        *next_index += 1;
        first_pts_ns.get_or_insert(pts_ns);
        let params = FrameParameters {
            frame_type_override: if force { FrameTypeOverride::Key } else { FrameTypeOverride::No },
            ..Default::default()
        };
        macro_rules! send {
            ($c:expr, $bytes:expr) => {{
                let mut f = $c.new_frame();
                for (i, plane) in f.planes.iter_mut().enumerate() {
                    plane.copy_from_raw_u8(prepared.planes[i], prepared.strides[i], $bytes);
                }
                $c.send_frame((f, params)).map_err(|e| unsupported("a frame", e))
            }};
        }
        match ctx {
            Ctx::Eight(c) => send!(c, 1),
            Ctx::Ten(c) => send!(c, 2),
        }
    }

    /// Takes every packet the encoder has finished.
    fn collect(&self, inner: &mut Inner) -> Result<Vec<EncodedVideo>, Error> {
        let mut raw: Vec<(Vec<u8>, u64, bool)> = Vec::new();
        macro_rules! drain {
            ($c:expr) => {
                loop {
                    match $c.receive_packet() {
                        Ok(p) => raw.push((p.data, p.input_frameno, p.frame_type == FrameType::KEY)),
                        Err(EncoderStatus::Encoded) => continue,
                        Err(EncoderStatus::NeedMoreData | EncoderStatus::LimitReached) => break,
                        Err(e) => return Err(unsupported("a packet", e)),
                    }
                }
            };
        }
        match &mut inner.ctx {
            Ctx::Eight(c) => drain!(c),
            Ctx::Ten(c) => drain!(c),
        }
        let frame_ns = (self.settings.fps_den.max(1) as i64 * 1_000_000_000) / self.settings.fps_num.max(1) as i64;
        // reordered streams decode up to a mini-GOP before they show
        let lead = if self.settings.allow_reordering && !self.settings.realtime { 16 * frame_ns } else { 0 };
        let mut out = Vec::with_capacity(raw.len());
        for (data, index, keyframe) in raw {
            let pts_ns = inner.times.get(&index).copied().unwrap_or(0);
            let dts_ns = if lead == 0 {
                pts_ns
            } else {
                inner.first_pts_ns.unwrap_or(0) + inner.emitted as i64 * frame_ns - lead
            };
            inner.emitted += 1;
            let data = strip_temporal_delimiter(data);
            let format = if inner.format.is_none() {
                let seq = sequence_header(&data).ok_or(Error::Invalid("an AV1 keyframe without a sequence header"))?;
                let s = &self.settings;
                let fps = s.fps_num.max(1) as f64 / s.fps_den.max(1) as f64;
                let params = Av1Params {
                    profile: 0,
                    level: level_idx(s.width, s.height, fps),
                    high_tier: false,
                    bit_depth: self.depth,
                    monochrome: false,
                    subsampling_x: true,
                    subsampling_y: true,
                };
                let f = Arc::new(VideoFormat::with_config(
                    VideoCodec::Av1,
                    s.width,
                    s.height,
                    (s.fps_num, s.fps_den),
                    av1_config(&params, seq),
                    s.color,
                ));
                inner.format = Some(f.clone());
                Some(f)
            } else {
                None
            };
            out.push(EncodedVideo { data, pts_ns, dts_ns, keyframe, codec: VideoCodec::Av1, format });
        }
        // a frame's time is needed only until its packet is out (reordering is bounded)
        if let Some(newest) = inner.times.keys().next_back().copied() {
            inner.times = inner.times.split_off(&newest.saturating_sub(64));
        }
        Ok(out)
    }

    fn send(&self, outputs: Vec<EncodedVideo>) {
        for video in outputs {
            self.packets.fetch_add(1, Ordering::Relaxed);
            (self.sink.lock().unwrap_or_else(|e| e.into_inner()))(VideoOutput::Packet(video));
        }
    }

    /// Encodes every frame still held; their packets reach the sink before this returns. No
    /// frames may follow.
    pub fn finish(&self) -> Result<(), Error> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.finished {
            return Ok(());
        }
        inner.finished = true;
        match &mut inner.ctx {
            Ctx::Eight(c) => c.flush(),
            Ctx::Ten(c) => c.flush(),
        }
        let outputs = self.collect(&mut inner)?;
        drop(inner);
        self.send(outputs);
        Ok(())
    }

    pub fn request_keyframe(&self) {
        self.keyframe_wanted.store(true, Ordering::Release);
    }

    /// Recorded for [`Encoder::bitrate_kbps`]; rav1e's rate control is fixed when it starts.
    pub fn set_bitrate(&self, kbps: u32) {
        self.bitrate_kbps.store(kbps, Ordering::Release);
    }

    pub fn bitrate_kbps(&self) -> u32 {
        self.bitrate_kbps.load(Ordering::Acquire)
    }

    pub fn packets(&self) -> u64 {
        self.packets.load(Ordering::Relaxed)
    }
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

/// Walks the OBUs of a temporal unit: (type, the whole OBU with its header and size field).
fn obus(mut data: &[u8]) -> Vec<(u8, &[u8])> {
    let mut out = Vec::new();
    while !data.is_empty() {
        let header = data[0];
        let kind = (header >> 3) & 0xF;
        let extension = (header >> 2) & 1 == 1;
        let has_size = (header >> 1) & 1 == 1;
        let mut at = 1 + extension as usize;
        let size = if has_size {
            let mut value = 0usize;
            let mut shift = 0;
            loop {
                let Some(&b) = data.get(at) else { return out };
                at += 1;
                value |= ((b & 0x7F) as usize) << shift;
                shift += 7;
                if b & 0x80 == 0 || shift > 49 {
                    break;
                }
            }
            value
        } else {
            data.len().saturating_sub(at)
        };
        let end = (at + size).min(data.len());
        out.push((kind, &data[..end]));
        data = &data[end..];
    }
    out
}

/// A packet without its temporal delimiter OBU: MP4 and Matroska leave it out.
fn strip_temporal_delimiter(data: Vec<u8>) -> Vec<u8> {
    match obus(&data).first() {
        Some(&(2, obu)) => data[obu.len()..].to_vec(),
        _ => data,
    }
}

fn sequence_header(data: &[u8]) -> Option<&[u8]> {
    obus(data).into_iter().find(|&(kind, _)| kind == 1).map(|(_, obu)| obu)
}
