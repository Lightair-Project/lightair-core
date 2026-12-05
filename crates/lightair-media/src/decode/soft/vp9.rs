//! VP8 and VP9 in software through libvpx (`lightair-vpx`), 8 and 10-bit, with VP9 alpha.
//!
//! libvpx hands out pictures in decode order, which for VP9 is presentation order (hidden
//! alt-ref frames travel inside a superframe with the frame that shows them), so every packet
//! yields at most one picture and carries its own timestamps.
//!
//! **Alpha**: a packet's `alpha` is a second VP9 frame whose luma plane is the alpha channel
//! (WebM's convention). It's decoded by a second libvpx decoder and the picture comes out as
//! [`PixelFormat::YuvaPlanar`]: the colour planes as libvpx made them (chroma still subsampled)
//! and the alpha decoder's luma plane as the fourth, each lent straight out of libvpx's own
//! buffers (they stay out of its use until the picture is let go; rows are libvpx's stride apart)
//! and nothing else done to them (an alpha picture of another size or depth than the colour's is
//! fitted to it, the rare case). A plane that needs its depth changed, and VP8's, are copied.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use lightair_vpx::{Codec as VpxCodec, Decoder, DecoderConfig, Picture};

use crate::decode::{CpuImage, Image, PixelFormat, Pixels, Plane, VideoDecoder, VideoFrame, VideoOptions};
use crate::packet::{Codec, Colour, Packet, Track};
use crate::{Error, Result};

/// The decoder for a VP8 or VP9 track; `NoDecoder` when libvpx isn't linked into this build.
pub fn decoder(track: &Track, options: VideoOptions) -> Result<Box<dyn VideoDecoder>> {
    decoder_with_threads(track, options, None)
}

/// As [`decoder`] with a thread count (`None`: the machine's cores, at most 16).
pub fn decoder_with_threads(
    track: &Track,
    options: VideoOptions,
    threads: Option<u32>,
) -> Result<Box<dyn VideoDecoder>> {
    let codec = match track.codec {
        Codec::Vp8 => VpxCodec::Vp8,
        Codec::Vp9 => VpxCodec::Vp9,
        _ => return Err(Error::NoDecoder(track.codec.name())),
    };
    if !lightair_vpx::AVAILABLE {
        return Err(Error::NoDecoder(track.codec.name()));
    }
    let mut config = DecoderConfig::new(codec);
    let colour = track.video.as_ref().map(|v| v.colour).unwrap_or_default();
    match threads {
        Some(t) => config.threads = t,
        None => {
            if let Some(v) = &track.video {
                config.threads = config.threads.min(threads_for(v.width as u64 * v.height as u64));
            }
        }
    }
    Ok(Box::new(VpxDecoder {
        name: if codec == VpxCodec::Vp8 { "libvpx VP8" } else { "libvpx VP9" },
        config,
        colour_decoder: new_decoder(config)?,
        alpha_decoder: None,
        track_colour: colour,
        keep_depth: options.keep_depth,
        out: VecDeque::new(),
        pool: PlanePool::default(),
    }))
}

/// Worker threads worth having for a picture of `pixels`: libvpx's thread hand-offs cost more
/// than they save on a picture up to 1080p (a 1080p60 stream with alpha took about 60 % more
/// CPU on 14 threads than on one, and each thread holds its own buffers), and they pay off
/// from there on.
fn threads_for(pixels: u64) -> u32 {
    match pixels {
        0..=2_300_000 => 1,
        2_300_001..=4_200_000 => 2,
        4_200_001..=9_000_000 => 4,
        _ => 8,
    }
}

fn new_decoder(config: DecoderConfig) -> Result<Decoder> {
    Decoder::new(config).map_err(|e| Error::Invalid(format!("libvpx decoder: {e}")))
}

struct VpxDecoder {
    name: &'static str,
    config: DecoderConfig,
    colour_decoder: Decoder,
    /// Made when the first packet with alpha arrives.
    alpha_decoder: Option<Decoder>,
    track_colour: Colour,
    keep_depth: bool,
    out: VecDeque<VideoFrame>,
    /// Plane buffers of pictures that have been let go, written again by the next pictures.
    pool: PlanePool,
}

impl VideoDecoder for VpxDecoder {
    fn name(&self) -> &str {
        self.name
    }

    fn send(&mut self, packet: &Packet) -> Result<()> {
        self.colour_decoder.decode(&packet.data).map_err(|e| Error::Invalid(format!("VP9 packet: {e}")))?;
        let with_alpha = match &packet.alpha {
            Some(alpha) if !alpha.is_empty() => {
                if self.alpha_decoder.is_none() {
                    self.alpha_decoder = Some(new_decoder(self.config)?);
                }
                let decoder = self.alpha_decoder.as_mut().expect("just made");
                decoder.decode(alpha).map_err(|e| Error::Invalid(format!("VP9 alpha packet: {e}")))?;
                true
            }
            _ => false,
        };
        // (the alpha picture is read straight from its decoder's buffer, as the colour's is)
        let alpha = match (with_alpha, self.alpha_decoder.as_mut()) {
            (true, Some(d)) => d.next_picture(),
            _ => None,
        };
        while let Some(picture) = self.colour_decoder.next_picture() {
            let image = convert(&picture, alpha.as_ref(), self.track_colour, self.keep_depth, &self.pool);
            self.out.push_back(VideoFrame { pts: packet.pts, duration: packet.duration, image });
        }
        Ok(())
    }

    fn receive(&mut self) -> Result<Option<VideoFrame>> {
        Ok(self.out.pop_front())
    }

    fn flush(&mut self) -> Result<()> {
        // nothing is held back: every packet's picture came out of `send`
        Ok(())
    }

    fn reset(&mut self) -> Result<()> {
        // the next packet is a keyframe, which starts the references afresh
        self.out.clear();
        Ok(())
    }
}

fn colour_of(picture: &Picture<'_>, track: Colour) -> Colour {
    let (primaries, matrix) = match picture.colour_space() {
        1 => (6, 6),
        2 => (1, 1),
        3 => (6, 6),
        4 => (7, 7),
        5 => (9, 9),
        7 => (1, 0),
        _ => (2, 2),
    };
    let from_stream = Colour { primaries, transfer: 2, matrix, full_range: picture.full_range() };
    let merged = Colour {
        primaries: if track.primaries != 2 { track.primaries } else { from_stream.primaries },
        transfer: track.transfer,
        matrix: if track.matrix != 2 { track.matrix } else { from_stream.matrix },
        full_range: from_stream.full_range || track.full_range,
    };
    merged.or_default_for(picture.width(), picture.height())
}

/// Copies a libvpx picture into Lightair's, with the alpha picture's luma as a fourth plane when
/// there is one.
fn convert(
    picture: &Picture<'_>,
    alpha: Option<&Picture<'_>>,
    track: Colour,
    keep_depth: bool,
    pool: &PlanePool,
) -> Image {
    let (w, h) = (picture.width() as usize, picture.height() as usize);
    let src_depth = picture.bit_depth();
    let out_depth = if keep_depth { src_depth } else { 8 };
    let shift = picture.chroma_shift();
    let colour = colour_of(picture, track);
    let mut planes: Vec<Plane> = (0..3)
        .map(|p| {
            if out_depth == src_depth {
                return copy_plane(picture, p, pool);
            }
            let (samples, cols, rows) = read(picture, p);
            pack(&samples, cols, rows, src_depth, out_depth)
        })
        .collect();
    let format = match alpha {
        Some(alpha) => {
            planes.push(alpha_plane(alpha, w, h, out_depth, pool));
            PixelFormat::YuvaPlanar { depth: out_depth, chroma_shift: shift }
        }
        None => PixelFormat::Yuv { depth: out_depth, chroma_shift: shift },
    };
    Image {
        pixels: Pixels::Cpu(CpuImage { width: w as u32, height: h as u32, format, planes }),
        colour,
        width: w as u32,
        height: h as u32,
    }
}

/// The buffers behind a decoder's planes. A 1080p60 stream makes about 300 MB of planes a
/// second; allocating each afresh left the allocator's free lists holding dozens of megabytes,
/// so a plane's buffer goes back here when its last picture is let go.
#[derive(Clone, Default)]
struct PlanePool(Arc<Mutex<Vec<Vec<u8>>>>);

/// The most idle buffers kept (a picture has up to four planes, and a few are in flight).
const POOL_KEEPS: usize = 24;

impl PlanePool {
    /// An empty buffer with room for `len` bytes.
    fn take(&self, len: usize) -> Vec<u8> {
        let mut idle = self.0.lock().unwrap_or_else(|e| e.into_inner());
        match idle.iter().position(|b| b.capacity() == len) {
            Some(i) => {
                let mut b = idle.swap_remove(i);
                b.clear();
                b
            }
            None => Vec::with_capacity(len),
        }
    }

    /// `buffer` as plane data that comes back to the pool when it's let go.
    fn share(&self, buffer: Vec<u8>) -> Bytes {
        Bytes::from_owner(Pooled { data: buffer, pool: self.0.clone() })
    }
}

struct Pooled {
    data: Vec<u8>,
    pool: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl AsRef<[u8]> for Pooled {
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}

impl Drop for Pooled {
    fn drop(&mut self) {
        let data = std::mem::take(&mut self.data);
        let mut idle = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        if idle.len() < POOL_KEEPS {
            idle.push(data);
        }
    }
}

/// A plane's samples, tightly packed, and its size in samples.
fn read(picture: &Picture<'_>, plane: usize) -> (Vec<u16>, usize, usize) {
    let (data, stride) = picture.plane(plane);
    let (sx, sy) = if plane == 0 { (0, 0) } else { picture.chroma_shift() };
    let (cols, rows) = ((picture.width() as usize).div_ceil(1 << sx), (picture.height() as usize).div_ceil(1 << sy));
    let mut samples = Vec::with_capacity(cols * rows);
    for r in 0..rows {
        let row = &data[r * stride..];
        if picture.sample_bytes() == 2 {
            samples.extend(row[..cols * 2].as_chunks::<2>().0.iter().map(|b| u16::from_le_bytes(*b)));
        } else {
            samples.extend(row[..cols].iter().map(|&b| b as u16));
        }
    }
    (samples, cols, rows)
}

/// A plane as it is (no change of depth): libvpx's own buffer lent to the picture, rows `stride`
/// bytes apart, nothing copied; or, when the decoder's buffers aren't lendable (VP8), its rows
/// copied into a tightly packed plane.
fn copy_plane(picture: &Picture<'_>, index: usize, pool: &PlanePool) -> Plane {
    let (data, stride) = picture.plane(index);
    if let Some(retained) = picture.retain_plane(index) {
        return Plane { data: Bytes::from_owner(retained), stride };
    }
    let (sx, sy) = if index == 0 { (0, 0) } else { picture.chroma_shift() };
    let row_bytes = (picture.width() as usize).div_ceil(1 << sx) * picture.sample_bytes();
    let rows = (picture.height() as usize).div_ceil(1 << sy);
    let mut out = pool.take(row_bytes * rows);
    for r in 0..rows {
        out.extend_from_slice(&data[r * stride..r * stride + row_bytes]);
    }
    Plane { data: pool.share(out), stride: row_bytes }
}

/// Samples to a plane of `out_depth` bits (one byte each, or two little-endian), rescaling when
/// the depth changes.
fn pack(samples: &[u16], cols: usize, rows: usize, src_depth: u8, out_depth: u8) -> Plane {
    let reduce = src_depth.saturating_sub(out_depth) as u32;
    let max = (1u32 << out_depth) - 1;
    let scale =
        |v: u16| -> u16 { if reduce == 0 { v } else { ((v as u32 + (1 << (reduce - 1))) >> reduce).min(max) as u16 } };
    let data: Vec<u8> = if out_depth > 8 {
        samples.iter().flat_map(|&v| scale(v).to_le_bytes()).collect()
    } else {
        samples.iter().map(|&v| scale(v) as u8).collect()
    };
    let stride = cols * if out_depth > 8 { 2 } else { 1 };
    debug_assert_eq!(data.len(), stride * rows);
    Plane { data: Bytes::from(data), stride }
}

/// The alpha picture's luma as a plane of the colour's size (`w`×`h`) and depth `out_depth`:
/// copied as it is when it matches (the usual case), else fitted (a missing row or column
/// opaque, the samples rescaled by the full-range ratio).
fn alpha_plane(alpha: &Picture<'_>, w: usize, h: usize, out_depth: u8, pool: &PlanePool) -> Plane {
    let (aw, ah) = (alpha.width() as usize, alpha.height() as usize);
    let depth = alpha.bit_depth();
    let out_bytes = if out_depth > 8 { 2 } else { 1 };
    if (aw, ah) == (w, h) && depth == out_depth && alpha.sample_bytes() == out_bytes {
        return copy_plane(alpha, 0, pool);
    }
    let (data, stride) = alpha.plane(0);
    let wide = alpha.sample_bytes() == 2;
    let max_in = (1u32 << depth) - 1;
    let max_out = (1u32 << out_depth) - 1;
    let mut samples = Vec::with_capacity(w * h);
    for r in 0..h {
        for c in 0..w {
            let v = if r < ah && c < aw {
                let row = &data[r * stride..];
                if wide { u16::from_le_bytes([row[c * 2], row[c * 2 + 1]]) as u32 } else { row[c] as u32 }
            } else {
                max_in
            };
            samples.push(if max_in == max_out { v } else { (v * max_out + max_in / 2) / max_in } as u16);
        }
    }
    pack(&samples, w, h, out_depth, out_depth)
}
