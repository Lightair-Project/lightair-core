//! VP8 and VP9 in software through libvpx (`lightair-vpx`), 8 and 10-bit, with VP9 alpha.
//!
//! libvpx hands out pictures in decode order, which for VP9 is presentation order (hidden
//! alt-ref frames travel inside a superframe with the frame that shows them), so every packet
//! yields at most one picture and carries its own timestamps.
//!
//! **Alpha**: a packet's `alpha` is a second VP9 frame whose luma plane is the alpha channel
//! (WebM's convention). It's decoded by a second libvpx decoder and the picture comes out as
//! [`PixelFormat::Yuva444`]: the colour planes' chroma is upsampled to full size (bilinear, the
//! 4:2:0 samples taken as centred) so the picture fits the 4:4:4 + alpha layout the compositor
//! reads. `lightair-render`'s planar kind already carries a chroma subsampling next to its alpha
//! flag, so a `YuvaPlanar` format would skip that upsampling: left to whoever owns the enum.

use std::collections::VecDeque;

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
    if let Some(t) = threads {
        config.threads = t;
    }
    let colour = track.video.as_ref().map(|v| v.colour).unwrap_or_default();
    Ok(Box::new(VpxDecoder {
        name: if codec == VpxCodec::Vp8 { "libvpx VP8" } else { "libvpx VP9" },
        config,
        colour_decoder: new_decoder(config)?,
        alpha_decoder: None,
        track_colour: colour,
        keep_depth: options.keep_depth,
        out: VecDeque::new(),
    }))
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
}

impl VideoDecoder for VpxDecoder {
    fn name(&self) -> &str {
        self.name
    }

    fn send(&mut self, packet: &Packet) -> Result<()> {
        self.colour_decoder.decode(&packet.data).map_err(|e| Error::Invalid(format!("VP9 packet: {e}")))?;
        let alpha_plane = match &packet.alpha {
            Some(alpha) if !alpha.is_empty() => {
                if self.alpha_decoder.is_none() {
                    self.alpha_decoder = Some(new_decoder(self.config)?);
                }
                let decoder = self.alpha_decoder.as_mut().expect("just made");
                decoder.decode(alpha).map_err(|e| Error::Invalid(format!("VP9 alpha packet: {e}")))?;
                decoder.next_picture().map(|p| {
                    let (data, stride) = p.plane(0);
                    AlphaPlane {
                        width: p.width() as usize,
                        height: p.height() as usize,
                        depth: p.bit_depth(),
                        wide: p.sample_bytes() == 2,
                        data: data.to_vec(),
                        stride,
                    }
                })
            }
            _ => None,
        };
        while let Some(picture) = self.colour_decoder.next_picture() {
            let image = convert(&picture, alpha_plane.as_ref(), self.track_colour, self.keep_depth);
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

struct AlphaPlane {
    width: usize,
    height: usize,
    depth: u8,
    wide: bool,
    data: Vec<u8>,
    stride: usize,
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

/// Copies a libvpx picture into Lightair's, with the alpha plane when there is one.
fn convert(picture: &Picture<'_>, alpha: Option<&AlphaPlane>, track: Colour, keep_depth: bool) -> Image {
    let (w, h) = (picture.width() as usize, picture.height() as usize);
    let src_depth = picture.bit_depth();
    let wide = picture.sample_bytes() == 2;
    let out_depth = if keep_depth { src_depth } else { 8 };
    let shift = picture.chroma_shift();
    let colour = colour_of(picture, track);
    let read = |plane: usize| -> (Vec<u16>, usize, usize) {
        let (data, stride) = picture.plane(plane);
        let (sx, sy) = if plane == 0 { (0, 0) } else { (shift.0 as usize, shift.1 as usize) };
        let (cols, rows) = (w.div_ceil(1 << sx), h.div_ceil(1 << sy));
        let mut samples = Vec::with_capacity(cols * rows);
        for r in 0..rows {
            let row = &data[r * stride..];
            if wide {
                samples.extend(row[..cols * 2].as_chunks::<2>().0.iter().map(|b| u16::from_le_bytes(*b)));
            } else {
                samples.extend(row[..cols].iter().map(|&b| b as u16));
            }
        }
        (samples, cols, rows)
    };

    let (format, planes) = if let Some(alpha) = alpha {
        // 4:4:4 + alpha: chroma upsampled, alpha scaled to the colour's depth
        let mut planes = Vec::with_capacity(4);
        for p in 0..3 {
            let (samples, cols, rows) = read(p);
            let full = if p == 0 || shift == (0, 0) { samples } else { upsample(&samples, cols, rows, w, h, shift) };
            planes.push(pack(&full, w, h, src_depth, out_depth));
        }
        planes.push(alpha_plane(alpha, w, h, out_depth));
        (PixelFormat::Yuva444 { depth: out_depth }, planes)
    } else {
        let planes = (0..3)
            .map(|p| {
                if out_depth == src_depth {
                    return copy_plane(picture, p);
                }
                let (samples, cols, rows) = read(p);
                pack(&samples, cols, rows, src_depth, out_depth)
            })
            .collect();
        (PixelFormat::Yuv { depth: out_depth, chroma_shift: shift }, planes)
    };
    Image {
        pixels: Pixels::Cpu(CpuImage { width: w as u32, height: h as u32, format, planes }),
        colour,
        width: w as u32,
        height: h as u32,
    }
}

/// A plane's rows copied as they are into a tightly packed plane (no change of depth).
fn copy_plane(picture: &Picture<'_>, index: usize) -> Plane {
    let (data, stride) = picture.plane(index);
    let (sx, sy) = if index == 0 { (0, 0) } else { picture.chroma_shift() };
    let row_bytes = (picture.width() as usize).div_ceil(1 << sx) * picture.sample_bytes();
    let rows = (picture.height() as usize).div_ceil(1 << sy);
    let mut out = Vec::with_capacity(row_bytes * rows);
    for r in 0..rows {
        out.extend_from_slice(&data[r * stride..r * stride + row_bytes]);
    }
    Plane { data: Bytes::from(out), stride: row_bytes }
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

fn alpha_plane(alpha: &AlphaPlane, w: usize, h: usize, out_depth: u8) -> Plane {
    let mut samples = Vec::with_capacity(w * h);
    for r in 0..h {
        for c in 0..w {
            // a missing row or column (an alpha picture smaller than the colour's) is opaque
            let v = if r < alpha.height && c < alpha.width {
                let row = &alpha.data[r * alpha.stride..];
                if alpha.wide { u16::from_le_bytes([row[c * 2], row[c * 2 + 1]]) } else { row[c] as u16 }
            } else {
                ((1u32 << alpha.depth) - 1) as u16
            };
            // rescale to the colour's depth by the full-range ratio
            let max_in = (1u32 << alpha.depth) - 1;
            let max_out = (1u32 << out_depth) - 1;
            samples.push(if max_in == max_out { v } else { ((v as u32 * max_out + max_in / 2) / max_in) as u16 });
        }
    }
    pack(&samples, w, h, out_depth, out_depth)
}

/// Chroma to full size: bilinear, the subsampled samples sitting between the pixels they cover
/// (weights 3/4 and 1/4 toward the nearer sample on each subsampled axis).
fn upsample(src: &[u16], cols: usize, rows: usize, w: usize, h: usize, shift: (u8, u8)) -> Vec<u16> {
    let at = |x: usize, y: usize| src[y.min(rows - 1) * cols + x.min(cols - 1)] as u32;
    let mut out = vec![0u16; w * h];
    for y in 0..h {
        let (y0, y1, wy) = tap(y, shift.1);
        for x in 0..w {
            let (x0, x1, wx) = tap(x, shift.0);
            // weights in quarters, so the two multiplied are in sixteenths
            let top = at(x0, y0) * (4 - wx) + at(x1, y0) * wx;
            let bottom = at(x0, y1) * (4 - wx) + at(x1, y1) * wx;
            out[y * w + x] = ((top * (4 - wy) + bottom * wy + 8) >> 4) as u16;
        }
    }
    out
}

/// The two source samples around output position `p` along an axis subsampled by `shift`, and
/// the weight (in quarters) of the second: a pixel sits a quarter of a sample pair from the
/// nearer sample.
fn tap(p: usize, shift: u8) -> (usize, usize, u32) {
    if shift == 0 {
        return (p, p, 0);
    }
    let c = p >> 1;
    if p & 1 == 0 { (c.saturating_sub(1), c, 3) } else { (c, c + 1, 1) }
}
