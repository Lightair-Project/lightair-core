//! VP9 for DXVA decoding (off-host VLD), from the VP9 Bitstream & Decoding Process
//! Specification and Microsoft's "DirectX Video Acceleration Specification for VP8 and VP9".
//!
//! Lightair splits superframes, reads each frame's uncompressed header, keeps the eight
//! reference slots and the state VP9 carries from frame to frame (loop filter deltas,
//! segmentation features), and fills `DXVA_PicParams_VP9`. The GPU reads the compressed header
//! and the tiles itself: the bitstream buffer holds the whole frame from its first byte, with the
//! uncompressed header's size and the compressed header's size in the picture parameters.
//!
//! Profile 0 (8-bit 4:2:0) and profile 2 at 10 bits are what DXVA defines; profiles 1 and 3
//! (4:2:2, 4:4:0, 4:4:4) and 12-bit streams have no DXVA profile and are refused, as are streams
//! with alpha (the alpha plane is a second VP9 stream; libvpx decodes those).
//!
//! Frames are shown in decode order (VP9 doesn't reorder): a frame with `show_frame` when it is
//! decoded, an earlier one again with `show_existing_frame`. Frames smaller than the decoder's
//! surfaces are decoded into their top-left corner (the DXVA specification's way of changing
//! resolution, references scaled by the GPU); each shown picture's crop goes to the decoder
//! with a [`Step::Configure`] that keeps the surfaces (same profile, format, size and count).

use super::structs::{NO_PIC, PicParamsVp9, Pod, SegmentationVp9, SliceShort, pack_bits, pic_entry};
use super::{Bitstream, BufferKind, Codec, DecodeJob, Rect, Shown, Step, StreamFormat, Surfaces, align, dxgi, profile};
use crate::headers::bits::BitReader;
use crate::packet::{Colour, Packet, Track};
use crate::{Error, Result};

/// `frame_type` of a key frame.
pub const KEY_FRAME: u8 = 0;
/// `color_space` of an RGB stream.
const CS_RGB: u8 = 7;
/// `interpolation_filter` meaning "chosen per block".
pub const SWITCHABLE: u8 = 4;
/// Reference slots, and the surfaces a stream needs: the slots, the frame being decoded, a spare.
const SLOTS: usize = 8;
const SURFACES: u32 = SLOTS as u32 + 2;

/// The frames of a packet: a superframe's (VP9 specification, Annex B), or the packet itself.
pub fn split_superframe(data: &[u8]) -> Vec<&[u8]> {
    let whole = vec![data];
    let Some(&last) = data.last() else { return Vec::new() };
    if last & 0xe0 != 0xc0 {
        return whole;
    }
    let size_bytes = ((last >> 3) & 3) as usize + 1;
    let frames = (last & 7) as usize + 1;
    let index = 2 + frames * size_bytes;
    if data.len() < index || data[data.len() - index] != last {
        return whole;
    }
    let mut sizes = &data[data.len() - index + 1..data.len() - 1];
    let mut out = Vec::with_capacity(frames);
    let mut at = 0usize;
    let end = data.len() - index;
    for _ in 0..frames {
        let size = sizes[..size_bytes].iter().rev().fold(0usize, |acc, &b| (acc << 8) | b as usize);
        sizes = &sizes[size_bytes..];
        // a size of zero is allowed and carries no frame
        if size == 0 {
            continue;
        }
        let Some(frame) = data.get(at..at + size).filter(|_| at + size <= end) else { return whole };
        out.push(frame);
        at += size;
    }
    out
}

// ---------------------------------------------------------------------------------- header

/// Colour, depth and chroma layout (`color_config()`), carried from the last key frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColorConfig {
    pub bit_depth: u8,
    pub color_space: u8,
    pub color_range: bool,
    pub subsampling_x: bool,
    pub subsampling_y: bool,
}

/// `segmentation_params()` as coded in one frame.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SegmentationParams {
    pub enabled: bool,
    pub update_map: bool,
    pub tree_probs: [u8; 7],
    pub temporal_update: bool,
    pub pred_probs: [u8; 3],
    pub update_data: bool,
    pub abs_or_delta_update: bool,
    /// When `update_data`: each segment's features, `None` where not enabled.
    pub features: [[Option<i16>; 4]; 8],
}

/// A frame's uncompressed header (VP9 specification §6.2), with the values derived from it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FrameHeader {
    pub profile: u8,
    pub show_existing_frame: bool,
    pub frame_to_show_map_idx: u8,
    pub frame_type: u8,
    pub show_frame: bool,
    pub error_resilient_mode: bool,
    pub intra_only: bool,
    pub reset_frame_context: u8,
    /// Key frames and intra-only frames of profiles above 0 say it; others take the stream's.
    pub color: Option<ColorConfig>,
    pub refresh_frame_flags: u8,
    pub ref_frame_idx: [u8; 3],
    /// For LAST, GOLDEN and ALTREF (index 1 to 3).
    pub ref_frame_sign_bias: [bool; 4],
    pub width: u32,
    pub height: u32,
    pub render_width: u32,
    pub render_height: u32,
    pub allow_high_precision_mv: bool,
    /// The specification's numbering: 0 EIGHTTAP, 1 EIGHTTAP_SMOOTH, 2 EIGHTTAP_SHARP,
    /// 3 BILINEAR, 4 SWITCHABLE (the same as DXVA's).
    pub interpolation_filter: u8,
    pub refresh_frame_context: bool,
    pub frame_parallel_decoding_mode: bool,
    /// As coded.
    pub frame_context_idx: u8,
    pub loop_filter_level: u8,
    pub loop_filter_sharpness: u8,
    pub loop_filter_delta_enabled: bool,
    pub loop_filter_delta_update: bool,
    pub loop_filter_ref_deltas: [Option<i8>; 4],
    pub loop_filter_mode_deltas: [Option<i8>; 2],
    pub base_q_idx: u8,
    pub delta_q_y_dc: i8,
    pub delta_q_uv_dc: i8,
    pub delta_q_uv_ac: i8,
    pub segmentation: SegmentationParams,
    pub tile_cols_log2: u8,
    pub tile_rows_log2: u8,
    pub header_size_in_bytes: u16,
    /// The uncompressed header's size in bytes (with its trailing bits).
    pub uncompressed_header_size: usize,
}

impl FrameHeader {
    pub fn is_intra(&self) -> bool {
        self.frame_type == KEY_FRAME || self.intra_only
    }
}

/// `s(n)`: a magnitude, then a sign bit.
fn signed(r: &mut BitReader, n: u32) -> Option<i32> {
    let v = r.u32(n)? as i32;
    Some(if r.bit()? { -v } else { v })
}

fn read_prob(r: &mut BitReader) -> Option<u8> {
    if r.bit()? { r.u8(8) } else { Some(255) }
}

fn color_config(r: &mut BitReader, profile: u8) -> Option<ColorConfig> {
    let bit_depth = if profile >= 2 { if r.bit()? { 12 } else { 10 } } else { 8 };
    let color_space = r.u8(3)?;
    let (color_range, subsampling_x, subsampling_y);
    if color_space != CS_RGB {
        color_range = r.bit()?;
        if profile == 1 || profile == 3 {
            subsampling_x = r.bit()?;
            subsampling_y = r.bit()?;
            r.skip(1)?;
        } else {
            (subsampling_x, subsampling_y) = (true, true);
        }
    } else {
        color_range = true;
        (subsampling_x, subsampling_y) = (false, false);
        if profile == 1 || profile == 3 {
            r.skip(1)?;
        }
    }
    Some(ColorConfig { bit_depth, color_space, color_range, subsampling_x, subsampling_y })
}

/// Reads a frame's uncompressed header. `ref_sizes` are the reference slots' frame sizes, for
/// frames that take their size from a reference.
pub fn parse_header(frame: &[u8], ref_sizes: &[(u32, u32); SLOTS]) -> Option<FrameHeader> {
    let mut r = BitReader::new(frame);
    let mut h = FrameHeader::default();
    if r.u8(2)? != 2 {
        return None; // frame_marker
    }
    let low = r.u8(1)?;
    let high = r.u8(1)?;
    h.profile = (high << 1) | low;
    if h.profile == 3 {
        r.skip(1)?;
    }
    h.show_existing_frame = r.bit()?;
    if h.show_existing_frame {
        h.frame_to_show_map_idx = r.u8(3)?;
        h.show_frame = true;
        return Some(h);
    }
    h.frame_type = r.u8(1)?;
    h.show_frame = r.bit()?;
    h.error_resilient_mode = r.bit()?;
    let frame_size = |r: &mut BitReader, h: &mut FrameHeader| -> Option<()> {
        h.width = r.u32(16)? + 1;
        h.height = r.u32(16)? + 1;
        Some(())
    };
    let render_size = |r: &mut BitReader, h: &mut FrameHeader| -> Option<()> {
        if r.bit()? {
            h.render_width = r.u32(16)? + 1;
            h.render_height = r.u32(16)? + 1;
        } else {
            (h.render_width, h.render_height) = (h.width, h.height);
        }
        Some(())
    };
    let sync = |r: &mut BitReader| -> Option<()> { (r.u32(24)? == 0x49_83_42).then_some(()) };
    if h.frame_type == KEY_FRAME {
        sync(&mut r)?;
        h.color = Some(color_config(&mut r, h.profile)?);
        frame_size(&mut r, &mut h)?;
        render_size(&mut r, &mut h)?;
        h.refresh_frame_flags = 0xff;
    } else {
        h.intra_only = if h.show_frame { false } else { r.bit()? };
        h.reset_frame_context = if h.error_resilient_mode { 0 } else { r.u8(2)? };
        if h.intra_only {
            sync(&mut r)?;
            h.color = Some(if h.profile > 0 {
                color_config(&mut r, h.profile)?
            } else {
                ColorConfig {
                    bit_depth: 8,
                    color_space: 1, // BT.601
                    color_range: false,
                    subsampling_x: true,
                    subsampling_y: true,
                }
            });
            h.refresh_frame_flags = r.u8(8)?;
            frame_size(&mut r, &mut h)?;
            render_size(&mut r, &mut h)?;
        } else {
            h.refresh_frame_flags = r.u8(8)?;
            for i in 0..3 {
                h.ref_frame_idx[i] = r.u8(3)?;
                h.ref_frame_sign_bias[1 + i] = r.bit()?;
            }
            // frame_size_with_refs()
            let mut found = false;
            for i in 0..3 {
                if r.bit()? {
                    (h.width, h.height) = ref_sizes[h.ref_frame_idx[i] as usize];
                    found = true;
                    break;
                }
            }
            if !found {
                frame_size(&mut r, &mut h)?;
            }
            render_size(&mut r, &mut h)?;
            h.allow_high_precision_mv = r.bit()?;
            h.interpolation_filter = if r.bit()? {
                SWITCHABLE
            } else {
                // literal_to_type: EIGHTTAP_SMOOTH, EIGHTTAP, EIGHTTAP_SHARP, BILINEAR
                [1, 0, 2, 3][r.u8(2)? as usize]
            };
        }
    }
    if !h.error_resilient_mode {
        h.refresh_frame_context = r.bit()?;
        h.frame_parallel_decoding_mode = r.bit()?;
    } else {
        h.frame_parallel_decoding_mode = true;
    }
    h.frame_context_idx = r.u8(2)?;

    // loop_filter_params()
    h.loop_filter_level = r.u8(6)?;
    h.loop_filter_sharpness = r.u8(3)?;
    h.loop_filter_delta_enabled = r.bit()?;
    if h.loop_filter_delta_enabled {
        h.loop_filter_delta_update = r.bit()?;
        if h.loop_filter_delta_update {
            for d in h.loop_filter_ref_deltas.iter_mut() {
                if r.bit()? {
                    *d = Some(signed(&mut r, 6)? as i8);
                }
            }
            for d in h.loop_filter_mode_deltas.iter_mut() {
                if r.bit()? {
                    *d = Some(signed(&mut r, 6)? as i8);
                }
            }
        }
    }

    // quantization_params()
    h.base_q_idx = r.u8(8)?;
    let delta_q = |r: &mut BitReader| -> Option<i8> { if r.bit()? { Some(signed(r, 4)? as i8) } else { Some(0) } };
    h.delta_q_y_dc = delta_q(&mut r)?;
    h.delta_q_uv_dc = delta_q(&mut r)?;
    h.delta_q_uv_ac = delta_q(&mut r)?;

    // segmentation_params()
    let s = &mut h.segmentation;
    s.tree_probs = [255; 7];
    s.pred_probs = [255; 3];
    s.enabled = r.bit()?;
    if s.enabled {
        s.update_map = r.bit()?;
        if s.update_map {
            for p in s.tree_probs.iter_mut() {
                *p = read_prob(&mut r)?;
            }
            s.temporal_update = r.bit()?;
            if s.temporal_update {
                for p in s.pred_probs.iter_mut() {
                    *p = read_prob(&mut r)?;
                }
            }
        }
        s.update_data = r.bit()?;
        if s.update_data {
            s.abs_or_delta_update = r.bit()?;
            const BITS: [u32; 4] = [8, 6, 2, 0];
            const SIGNED: [bool; 4] = [true, true, false, false];
            for seg in s.features.iter_mut() {
                for (j, f) in seg.iter_mut().enumerate() {
                    if r.bit()? {
                        let mut v = r.u32(BITS[j])? as i16;
                        if SIGNED[j] && r.bit()? {
                            v = -v;
                        }
                        *f = Some(v);
                    }
                }
            }
        }
    }

    // tile_info()
    let sb64_cols = h.width.div_ceil(8).div_ceil(8);
    let mut min_log2 = 0;
    while (64u32 << min_log2) < sb64_cols {
        min_log2 += 1;
    }
    let mut max_log2 = 1;
    while (sb64_cols >> max_log2) >= 4 {
        max_log2 += 1;
    }
    max_log2 -= 1;
    h.tile_cols_log2 = min_log2;
    while h.tile_cols_log2 < max_log2 {
        if r.bit()? {
            h.tile_cols_log2 += 1;
        } else {
            break;
        }
    }
    h.tile_rows_log2 = r.u8(1)?;
    if h.tile_rows_log2 == 1 {
        h.tile_rows_log2 += r.u8(1)?;
    }
    h.header_size_in_bytes = r.u16(16)?;
    h.uncompressed_header_size = r.position().div_ceil(8);
    Some(h)
}

// ------------------------------------------------------------------------------- decoding

/// A reference slot: the surface its frame is in, and the frame's size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Slot {
    surface: u8,
    width: u32,
    height: u32,
}

/// What VP9 carries from frame to frame besides the references (reset by intra-only,
/// key and error-resilient frames: `setup_past_independence`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Carried {
    ref_deltas: [i8; 4],
    mode_deltas: [i8; 2],
    feature_enabled: [[bool; 4]; 8],
    feature_data: [[i16; 4]; 8],
    abs_delta: bool,
}

impl Carried {
    fn independent() -> Carried {
        Carried {
            ref_deltas: [1, 0, -1, -1],
            mode_deltas: [0, 0],
            feature_enabled: [[false; 4]; 8],
            feature_data: [[0; 4]; 8],
            abs_delta: false,
        }
    }
}

/// VP9's DXVA codec.
pub struct Vp9 {
    /// The container's picture size: the decoder's surfaces are made at least this large.
    track_size: (u32, u32),
    color: Option<ColorConfig>,
    format: Option<StreamFormat>,
    surfaces: Surfaces,
    slots: [Option<Slot>; SLOTS],
    /// Surfaces taken and not yet freed.
    held: Vec<u8>,
    carried: Carried,
    /// The last decoded frame's size and `show_frame`: whether its motion vectors may be used.
    last: Option<(u32, u32, bool)>,
    need_key: bool,
    feedback: u32,
}

/// The DXVA profiles and surface formats for a VP9 stream, or why there are none.
fn profiles(profile: u8, c: &ColorConfig) -> Result<(Vec<u128>, Vec<u32>)> {
    match (profile, c.bit_depth, c.subsampling_x, c.subsampling_y) {
        (0, 8, true, true) => Ok((vec![profile::VP9_PROFILE0], vec![dxgi::NV12])),
        (2, 10, true, true) => Ok((vec![profile::VP9_10BIT_PROFILE2], vec![dxgi::P010])),
        (2, 12, ..) => Err(Error::NoDecoder("VP9 at 12 bits".into())),
        _ => Err(Error::NoDecoder(format!("VP9 profile {profile} (4:2:2 and 4:4:4)"))),
    }
}

/// Colour as H.273 code points from VP9's `color_space` and `color_range`.
fn colour(c: &ColorConfig) -> Colour {
    let (primaries, transfer, matrix) = match c.color_space {
        1 | 3 => (6, 6, 6),
        2 => (1, 1, 1),
        4 => (7, 7, 7),
        5 => (9, if c.bit_depth >= 12 { 15 } else { 14 }, 9),
        CS_RGB => (1, 13, 0),
        _ => (2, 2, 2),
    };
    Colour { primaries, transfer, matrix, full_range: c.color_range }
}

impl Vp9 {
    pub fn new(track: &Track) -> Result<Vp9> {
        let video = track.video.as_ref();
        if video.is_some_and(|v| v.alpha) {
            return Err(Error::NoDecoder("VP9 with alpha".into()));
        }
        let mut v = Vp9 {
            track_size: video.map_or((0, 0), |v| (v.width, v.height)),
            color: None,
            format: None,
            surfaces: Surfaces::new(0),
            slots: [None; SLOTS],
            held: Vec::new(),
            carried: Carried::independent(),
            last: None,
            need_key: true,
            feedback: 0,
        };
        // a vpcC record (MP4, or Matroska's codec private data) says the profile, depth and
        // chroma before the first frame; without one the container's picture is the guess, so
        // a GPU without VP9 decoding is found out when the decoder is made, not at a frame
        let (profile, color) = match crate::headers::vp9::parse_vpcc(&track.config) {
            Some(c) => (
                c.profile,
                ColorConfig {
                    bit_depth: c.bit_depth,
                    color_space: 0,
                    color_range: c.colour.full_range,
                    subsampling_x: c.chroma_shift().0 == 1,
                    subsampling_y: c.chroma_shift().1 == 1,
                },
            ),
            None => {
                let depth = video.map_or(8, |v| v.bit_depth);
                let shift = video.map_or((1, 1), |v| v.chroma_shift);
                let color = ColorConfig {
                    bit_depth: depth,
                    color_space: 0,
                    color_range: false,
                    subsampling_x: shift.0 == 1,
                    subsampling_y: shift.1 == 1,
                };
                (if depth > 8 { 2 } else { 0 }, color)
            }
        };
        profiles(profile, &color)?;
        if v.track_size.0 > 0 && v.track_size.1 > 0 {
            v.format = Some(v.stream_format(profile, &color, v.track_size)?);
        }
        Ok(v)
    }

    fn stream_format(&self, profile: u8, c: &ColorConfig, size: (u32, u32)) -> Result<StreamFormat> {
        let (profiles, formats) = profiles(profile, c)?;
        let width = size.0.max(self.track_size.0);
        let height = size.1.max(self.track_size.1);
        Ok(StreamFormat {
            profiles,
            formats,
            bitstream_raw: 1,
            width: align(width, 64),
            height: align(height, 64),
            visible: Rect { x: 0, y: 0, width: size.0, height: size.1 },
            surfaces: SURFACES,
            bit_depth: c.bit_depth,
            chroma_shift: (c.subsampling_x as u8, c.subsampling_y as u8),
            colour: colour(c),
        })
    }

    /// Frees the surfaces no slot holds (`keep`: one more to hold on to).
    fn release(&mut self, keep: Option<u8>) {
        let slots = self.slots;
        let surfaces = &mut self.surfaces;
        self.held.retain(|&s| {
            let used = Some(s) == keep || slots.iter().flatten().any(|slot| slot.surface == s);
            if !used {
                surfaces.free(s);
            }
            used
        });
    }

    fn forget(&mut self) {
        self.slots = [None; SLOTS];
        self.release(None);
        self.last = None;
    }

    /// Shows a surface, first telling the decoder the picture's crop when it changed.
    fn show(&mut self, surface: u8, width: u32, height: u32, steps: &mut Vec<Step>) {
        if let Some(f) = self.format.as_mut() {
            let visible = Rect { x: 0, y: 0, width, height };
            if f.visible != visible {
                f.visible = visible;
                steps.push(Step::Configure(f.clone()));
            }
        }
        steps.push(Step::Show(Shown { surface, pts: 0, duration: 0 }));
    }

    /// One frame (of a superframe).
    fn frame(&mut self, data: &[u8], steps: &mut Vec<Step>) -> Result<()> {
        let sizes = self.slots.map(|s| s.map_or((0, 0), |s| (s.width, s.height)));
        let Some(h) = parse_header(data, &sizes) else {
            self.need_key = true;
            return Err(Error::Invalid("VP9: a frame header that can't be read".into()));
        };
        if h.show_existing_frame {
            if let Some(slot) = self.slots[h.frame_to_show_map_idx as usize]
                && !self.need_key
            {
                self.show(slot.surface, slot.width, slot.height, steps);
            }
            return Ok(());
        }
        if self.need_key && h.frame_type != KEY_FRAME {
            return Ok(());
        }
        if h.header_size_in_bytes == 0 {
            return Err(Error::Invalid("VP9: a frame without a compressed header".into()));
        }
        if let Some(c) = h.color {
            self.color = Some(c);
        }
        let Some(color) = self.color else { return Ok(()) };

        // the decoder: made again when the profile or format changes or the frame doesn't fit
        let fits = self.format.as_ref().is_some_and(|f| {
            profiles(h.profile, &color).is_ok_and(|(p, fm)| p == f.profiles && fm == f.formats)
                && h.width <= f.width
                && h.height <= f.height
        });
        if !fits || self.surfaces.count() == 0 {
            let format = self.stream_format(h.profile, &color, (h.width, h.height))?;
            self.forget();
            self.surfaces = Surfaces::new(format.surfaces);
            self.held.clear();
            steps.push(Step::Configure(format.clone()));
            self.format = Some(format);
            if !h.is_intra() {
                self.need_key = true;
                return Ok(());
            }
        }
        // an inter frame needs its three references
        if !h.is_intra() && h.ref_frame_idx.iter().any(|&i| self.slots[i as usize].is_none()) {
            tracing::debug!("VP9: a frame whose references are missing, skipped");
            for (i, slot) in self.slots.iter_mut().enumerate() {
                if h.refresh_frame_flags & (1 << i) != 0 {
                    *slot = None;
                }
            }
            self.release(None);
            return Ok(());
        }
        if h.frame_type == KEY_FRAME {
            self.need_key = false;
        }

        // state carried between frames
        if h.is_intra() || h.error_resilient_mode {
            self.carried = Carried::independent();
        }
        let c = &mut self.carried;
        for (d, u) in c.ref_deltas.iter_mut().zip(h.loop_filter_ref_deltas) {
            if let Some(u) = u {
                *d = u;
            }
        }
        for (d, u) in c.mode_deltas.iter_mut().zip(h.loop_filter_mode_deltas) {
            if let Some(u) = u {
                *d = u;
            }
        }
        let s = &h.segmentation;
        if s.enabled && s.update_data {
            c.abs_delta = s.abs_or_delta_update;
            for (i, seg) in s.features.iter().enumerate() {
                for (j, f) in seg.iter().enumerate() {
                    c.feature_enabled[i][j] = f.is_some();
                    c.feature_data[i][j] = f.unwrap_or(0);
                }
            }
        }
        let use_prev = self.last.is_some_and(|(w, ht, shown)| w == h.width && ht == h.height && shown)
            && !h.error_resilient_mode
            && !h.is_intra();
        self.last = Some((h.width, h.height, h.show_frame));

        let surface = self.surfaces.take().ok_or_else(|| Error::Invalid("VP9: every surface is in use".into()))?;
        self.held.push(surface);
        self.feedback = self.feedback.wrapping_add(1).max(1);
        let pp = self.pic_params(&h, &color, surface, use_prev);
        let slice = SliceShort {
            bs_nal_unit_data_location: 0,
            slice_bytes_in_buffer: data.len() as u32,
            w_bad_slice_chopping: 0,
        };
        let mut bitstream = Bitstream::default();
        bitstream.push_raw(data);
        let sb64 = h.width.div_ceil(64) * h.height.div_ceil(64);
        steps.push(Step::Decode(DecodeJob {
            surface,
            buffers: vec![
                (BufferKind::PictureParameters, pp.bytes().to_vec()),
                (BufferKind::SliceControl, slice.bytes().to_vec()),
                (BufferKind::Bitstream, bitstream.finish()),
            ],
            mbs: sb64,
        }));

        // reference update, then the picture shown
        for (i, slot) in self.slots.iter_mut().enumerate() {
            if h.refresh_frame_flags & (1 << i) != 0 {
                *slot = Some(Slot { surface, width: h.width, height: h.height });
            }
        }
        if h.show_frame {
            self.show(surface, h.width, h.height, steps);
        }
        self.release(None);
        Ok(())
    }

    fn pic_params(&self, h: &FrameHeader, color: &ColorConfig, surface: u8, use_prev: bool) -> PicParamsVp9 {
        let mut pp = PicParamsVp9::zeroed();
        let intra = h.is_intra();
        let b = |v: bool| v as u32;
        pp.curr_pic = pic_entry(surface, false);
        pp.profile = h.profile;
        // after setup_past_independence the frame context index is 0
        let context_idx = if intra || h.error_resilient_mode { 0 } else { h.frame_context_idx };
        pp.w_format_and_picture_info_flags = pack_bits(&[
            (h.frame_type as u32, 1),
            (b(h.show_frame), 1),
            (b(h.error_resilient_mode), 1),
            (b(color.subsampling_x), 1),
            (b(color.subsampling_y), 1),
            (0, 1), // extra_plane
            (b(h.refresh_frame_context), 1),
            (b(h.frame_parallel_decoding_mode), 1),
            (b(h.intra_only), 1),
            (context_idx as u32, 2),
            (h.reset_frame_context as u32, 2),
            (b(h.allow_high_precision_mv && !intra), 1),
        ]) as u16;
        pp.width = h.width;
        pp.height = h.height;
        pp.bit_depth_minus8_luma = color.bit_depth - 8;
        pp.bit_depth_minus8_chroma = color.bit_depth - 8;
        pp.interp_filter = if intra { 0 } else { h.interpolation_filter };
        for (i, slot) in self.slots.iter().enumerate() {
            match slot {
                Some(s) => {
                    pp.ref_frame_map[i] = pic_entry(s.surface, false);
                    pp.ref_frame_coded_width[i] = s.width;
                    pp.ref_frame_coded_height[i] = s.height;
                }
                None => pp.ref_frame_map[i] = NO_PIC,
            }
        }
        pp.frame_refs = [NO_PIC; 3];
        if !intra {
            for i in 0..3 {
                pp.frame_refs[i] =
                    self.slots[h.ref_frame_idx[i] as usize].map_or(NO_PIC, |s| pic_entry(s.surface, false));
                pp.ref_frame_sign_bias[1 + i] = h.ref_frame_sign_bias[1 + i] as i8;
            }
        }
        pp.filter_level = h.loop_filter_level as i8;
        pp.sharpness_level = h.loop_filter_sharpness as i8;
        pp.w_control_info_flags =
            pack_bits(&[(b(h.loop_filter_delta_enabled), 1), (b(h.loop_filter_delta_update), 1), (b(use_prev), 1)])
                as u8;
        let c = &self.carried;
        pp.ref_deltas = c.ref_deltas;
        pp.mode_deltas = c.mode_deltas;
        pp.base_qindex = h.base_q_idx as i16;
        pp.y_dc_delta_q = h.delta_q_y_dc;
        pp.uv_dc_delta_q = h.delta_q_uv_dc;
        pp.uv_ac_delta_q = h.delta_q_uv_ac;
        let s = &h.segmentation;
        let mut seg = SegmentationVp9 {
            w_segment_info_flags: pack_bits(&[
                (b(s.enabled), 1),
                (b(s.update_map), 1),
                (b(s.temporal_update), 1),
                (b(c.abs_delta), 1),
            ]) as u8,
            tree_probs: s.tree_probs,
            pred_probs: s.pred_probs,
            feature_data: c.feature_data,
            feature_mask: [0; 8],
        };
        for (m, enabled) in seg.feature_mask.iter_mut().zip(&c.feature_enabled) {
            *m = enabled.iter().enumerate().fold(0, |acc, (j, &e)| acc | ((e as u8) << j));
        }
        pp.segments = seg;
        pp.log2_tile_cols = h.tile_cols_log2;
        pp.log2_tile_rows = h.tile_rows_log2;
        pp.uncompressed_header_size_byte_aligned = h.uncompressed_header_size as u16;
        pp.first_partition_size = h.header_size_in_bytes;
        pp.status_report_feedback_number = self.feedback;
        pp
    }
}

/// Gives a packet's shown pictures its time: the first at the packet's, any others after it,
/// the packet's duration shared between them.
pub(crate) fn time_shown(steps: &mut [Step], pts: i64, duration: i64) {
    let n = steps.iter().filter(|s| matches!(s, Step::Show(_))).count() as i64;
    if n == 0 {
        return;
    }
    let each = duration / n;
    let mut k = 0;
    for s in steps.iter_mut() {
        if let Step::Show(shown) = s {
            shown.pts = pts + k * each;
            shown.duration = if k == n - 1 { duration - k * each } else { each };
            k += 1;
        }
    }
}

impl Codec for Vp9 {
    fn name(&self) -> &'static str {
        "VP9"
    }

    fn send(&mut self, packet: &Packet, steps: &mut Vec<Step>) -> Result<()> {
        let start = steps.len();
        let mut result = Ok(());
        for frame in split_superframe(&packet.data) {
            if let Err(e) = self.frame(frame, steps) {
                match e {
                    Error::NoDecoder(_) => {
                        result = Err(e);
                        break;
                    }
                    e => tracing::debug!("VP9 frame skipped: {e}"),
                }
            }
        }
        time_shown(&mut steps[start..], packet.pts, packet.duration);
        result
    }

    fn flush(&mut self, _steps: &mut Vec<Step>) {
        // every frame is shown when it's decoded or not at all: nothing waits
    }

    fn initial_format(&self) -> Option<StreamFormat> {
        self.format.clone()
    }

    fn reset(&mut self) {
        self.forget();
        self.carried = Carried::independent();
        self.need_key = true;
    }
}
