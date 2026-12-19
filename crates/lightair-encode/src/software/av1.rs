//! AV1 in software through SVT-AV1 (`lightair-svtav1`): the export path where no GPU encodes
//! AV1. [`Options::speed`] is the library's preset: 0 is the best compression and the slowest,
//! 13 the fastest; the default (6) is what an export waits for, 8 suits a quick pass and 10 and
//! up a live stream.
//!
//! Frames come in memory ([`Frame`], the same type as the VP9 encoder's); pictures reach the sink
//! as [`EncodedVideo`] in decode order, each one temporal unit in the low-overhead OBU format MP4
//! and Matroska store (no temporal delimiter), the first with the stream's format: the `av1C`
//! record with the sequence header. `settings.quality` is constant quality (a CRF from
//! `(1 - quality)`), otherwise the bitrate is the target; `allow_reordering` off makes the
//! encoder low-delay (no look-ahead or hidden frames, one packet per picture). Packets leave in
//! display order either way (`dts = pts`). 8-bit, or 10-bit when `input` is
//! [`InputFormat::P010`]. No alpha: AV1's alpha is a second stream in its own track, which this
//! doesn't make.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use lightair_svtav1 as svt;
pub use svt::Tune;

pub use super::vp9::Frame;
use super::vp9::{Scratch, prepare};
use crate::Error;
use crate::encoder::{EncodedVideo, InputFormat, VideoEncode, VideoOutput, VideoSettings, VideoSink};
use crate::format::{VideoCodec, VideoFormat};
use crate::video_config::{Av1Params, av1_config};

/// Whether this build has SVT-AV1 (the library is found or built when the crate is compiled).
pub const AVAILABLE: bool = svt::AVAILABLE;

/// SVT-AV1 knobs beyond [`VideoSettings`].
#[derive(Debug, Clone)]
pub struct Options {
    /// The preset: 0 (slowest, smallest) to 13 (fastest).
    pub speed: u8,
    /// Parallelism, 1 to 6 (about that many threads' worth, more for larger pictures); 0: by the
    /// machine's cores.
    pub threads: usize,
    /// Tile columns and rows (powers of two). `None`: the library's choice.
    pub tiles: Option<(usize, usize)>,
    /// What the encoder's decisions favour.
    pub tune: Tune,
    /// Film-grain denoising and synthesis strength (0 off, the default).
    pub film_grain: u32,
}

impl Default for Options {
    fn default() -> Options {
        Options { speed: 6, threads: 0, tiles: None, tune: Tune::Psnr, film_grain: 0 }
    }
}

struct Inner {
    enc: svt::Encoder,
    scratch: Scratch,
    times: BTreeMap<u64, i64>,
    next_index: u64,
    format: Option<Arc<VideoFormat>>,
    finished: bool,
}

pub struct Encoder {
    inner: Mutex<Inner>,
    sink: Mutex<VideoSink>,
    settings: VideoSettings,
    depth: u8,
    low_delay: bool,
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

/// The CRF for a quality of 0.0 (smallest) to 1.0 (best): 55 down to 10.
fn crf_for(quality: f32) -> u32 {
    (10.0 + (1.0 - quality.clamp(0.0, 1.0)) * 45.0).round() as u32
}

fn unsupported(what: &str, e: impl std::fmt::Display) -> Error {
    Error::Unsupported(format!("AV1 encoder: {what}: {e}"))
}

fn log2_floor(n: usize) -> u8 {
    n.max(1).ilog2() as u8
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
        let low_delay = !settings.allow_reordering || settings.realtime;
        let mut config = svt::Config::new(settings.width, settings.height, settings.fps_num, settings.fps_den);
        config.bit_depth = depth;
        config.preset = options.speed.min(13) as i8;
        config.keyframe_interval = Some(crate::encoder::keyframe_frames(&settings));
        config.low_delay = low_delay;
        config.tune = options.tune;
        config.film_grain = options.film_grain;
        config.parallelism = options.threads.min(u32::MAX as usize) as u32;
        config.tiles_log2 = options.tiles.map(|(c, r)| (log2_floor(c), log2_floor(r)));
        config.primaries = settings.color.primaries.min(255) as u8;
        config.transfer = settings.color.transfer.min(255) as u8;
        config.matrix = settings.color.matrix.min(255) as u8;
        config.full_range = settings.color.full_range;
        config.rate = match settings.quality {
            Some(q) => svt::Rate::Crf(crf_for(q)),
            None if settings.realtime => svt::Rate::Cbr(settings.bitrate_kbps),
            None => svt::Rate::Vbr(settings.bitrate_kbps),
        };
        let enc = svt::Encoder::new(config).map_err(|e| unsupported("configuration", e))?;
        Ok(Encoder {
            inner: Mutex::new(Inner {
                enc,
                scratch: Scratch::default(),
                times: BTreeMap::new(),
                next_index: 0,
                format: None,
                finished: false,
            }),
            sink: Mutex::new(sink),
            bitrate_kbps: AtomicU32::new(settings.bitrate_kbps),
            keyframe_wanted: AtomicBool::new(true),
            packets: AtomicU64::new(0),
            settings,
            depth,
            low_delay,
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
            Ok(()) => self.collect(&mut inner, false),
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
        let Inner { enc, scratch, times, next_index, .. } = inner;
        let prepared = prepare(frame, scratch, w, h, self.depth, &self.settings.color, false)?;
        let input = svt::Input { planes: prepared.planes, strides: prepared.strides };
        enc.send(&input, *next_index as i64, force).map_err(|e| unsupported("a frame", e))?;
        times.insert(*next_index, pts_ns);
        *next_index += 1;
        Ok(())
    }

    /// Takes every packet the encoder has finished (`done`: waits for all of them, after the
    /// last picture).
    fn collect(&self, inner: &mut Inner, done: bool) -> Result<Vec<EncodedVideo>, Error> {
        let mut raw: Vec<svt::Packet> = Vec::new();
        if done {
            while let Some(p) = inner.enc.receive(true).map_err(|e| unsupported("a packet", e))? {
                let last = p.last;
                raw.push(p);
                if last {
                    break;
                }
            }
        } else if self.low_delay {
            // the library waits for the picture just sent: one packet per picture
            if let Some(p) = inner.enc.receive(false).map_err(|e| unsupported("a packet", e))? {
                raw.push(p);
            }
        } else {
            while let Some(p) = inner.enc.receive(false).map_err(|e| unsupported("a packet", e))? {
                raw.push(p);
            }
        }
        let mut out = Vec::with_capacity(raw.len());
        let mut shown: Option<u64> = None;
        for p in raw {
            if p.data.is_empty() {
                continue;
            }
            shown = shown.max(Some(p.pts.max(0) as u64));
            let pts_ns = inner.times.get(&(p.pts.max(0) as u64)).copied().unwrap_or(0);
            // the library emits temporal units in display order (hidden frames travel with the
            // frame that shows them), so decoding order is presentation order
            let dts_ns = pts_ns;
            let data = strip_temporal_delimiter(p.data);
            let format = if inner.format.is_none() {
                let header = inner.enc.sequence_header();
                let seq = sequence_header(header)
                    .or_else(|| sequence_header(&data))
                    .ok_or(Error::Invalid("an AV1 stream without a sequence header"))?;
                let s = &self.settings;
                let fps = s.fps_num.max(1) as f64 / s.fps_den.max(1) as f64;
                let (level, high_tier) =
                    level_and_tier(seq).unwrap_or_else(|| (level_idx(s.width, s.height, fps), false));
                let params = Av1Params {
                    profile: 0,
                    level,
                    high_tier,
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
            out.push(EncodedVideo { data, pts_ns, dts_ns, keyframe: p.keyframe, codec: VideoCodec::Av1, format });
        }
        // a frame's time is needed only until its packet is out; packets come out in step with
        // their display order, so what lies well behind the newest one is done
        if let Some(newest) = shown {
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
        inner.enc.finish().map_err(|e| unsupported("the end of the stream", e))?;
        let outputs = self.collect(&mut inner, true)?;
        drop(inner);
        self.send(outputs);
        Ok(())
    }

    pub fn request_keyframe(&self) {
        self.keyframe_wanted.store(true, Ordering::Release);
    }

    /// Recorded for [`Encoder::bitrate_kbps`]; the rate control is fixed when the encoder starts.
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

/// The sequence header's `seq_level_idx` of the first operating point and its tier, when the
/// header has no timing or decoder-model fields in front of them (the library writes none).
fn level_and_tier(obu: &[u8]) -> Option<(u8, bool)> {
    let header = *obu.first()?;
    let mut at = 1 + ((header >> 2) & 1) as usize;
    if (header >> 1) & 1 == 1 {
        while *obu.get(at)? & 0x80 != 0 {
            at += 1;
        }
        at += 1;
    }
    let payload = obu.get(at..)?;
    let mut bits = 0usize;
    let mut read = |n: usize| -> Option<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            let byte = *payload.get(bits / 8)?;
            v = (v << 1) | ((byte >> (7 - bits % 8)) & 1) as u32;
            bits += 1;
        }
        Some(v)
    };
    read(3)?; // seq_profile
    read(1)?; // still_picture
    if read(1)? == 1 {
        // reduced_still_picture_header: seq_level_idx follows directly
        return Some((read(5)? as u8, false));
    }
    if read(1)? == 1 {
        return None; // timing_info_present_flag
    }
    read(1)?; // initial_display_delay_present_flag
    read(5)?; // operating_points_cnt_minus_1
    read(12)?; // operating_point_idc[0]
    let level = read(5)? as u8;
    let tier = if level > 7 { read(1)? == 1 } else { false };
    Some((level, tier))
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
