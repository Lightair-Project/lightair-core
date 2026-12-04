//! AV1 for DXVA decoding (off-host VLD), from the AV1 Bitstream & Decoding Process
//! Specification and Microsoft's "DirectX Video Acceleration Specification for AV1".
//!
//! Lightair splits each temporal unit into OBUs, reads the sequence header and every frame
//! header in full (frame size with superres, references and order hints, quantisation,
//! segmentation, loop filter, CDEF, loop restoration, global motion, film grain), keeps the
//! eight reference slots with what later frames load from them (sizes, order hints, global
//! motion, loop filter deltas, segmentation features, film grain), finds each tile in the tile
//! groups, and fills `DXVA_PicParams_AV1` and one `DXVA_Tile_AV1` per tile. The GPU keeps the rest
//! itself (CDFs, motion fields, segment maps) with each surface.
//!
//! Every profile DXVA defines is described (Main 8/10-bit 4:2:0 and monochrome, High 4:4:4,
//! Professional 4:2:2 and 12-bit); the GPU's own list says which it decodes. Frames are shown in
//! decode order: a frame with `show_frame` when it is decoded, a held one with
//! `show_existing_frame` (a shown key frame refreshing every slot). Film grain is described to
//! the GPU, which adds it to the picture it outputs and keeps the picture without it as the
//! reference (DXVA AV1 §1.10). Large-scale tile decoding (tile list OBUs) isn't supported: those
//! OBUs are skipped. With several operating points, operating point 0 is decoded and only its
//! highest spatial layer shown.
//!
//! Frames smaller than the surfaces (sizes change at any frame within the sequence's maximum)
//! are decoded into their top-left corner; each shown picture's crop goes to the decoder with a
//! [`Step::Configure`] that keeps the surfaces.

use super::structs::{PicEntryAv1, PicParamsAv1, Pod, TileAv1, pack_bits};
use super::vp9::time_shown;
use super::{Bitstream, BufferKind, Codec, DecodeJob, Rect, Shown, Step, StreamFormat, Surfaces, align, dxgi, profile};
use crate::headers::bits::{BitReader, leb128};
use crate::packet::{Colour, Packet, Track};
use crate::{Error, Result};

/// OBU types.
pub mod obu {
    pub const SEQUENCE_HEADER: u8 = 1;
    pub const TEMPORAL_DELIMITER: u8 = 2;
    pub const FRAME_HEADER: u8 = 3;
    pub const TILE_GROUP: u8 = 4;
    pub const FRAME: u8 = 6;
    pub const REDUNDANT_FRAME_HEADER: u8 = 7;
}

pub const KEY_FRAME: u8 = 0;
pub const INTER_FRAME: u8 = 1;
pub const INTRA_ONLY_FRAME: u8 = 2;
pub const SWITCH_FRAME: u8 = 3;
pub const PRIMARY_REF_NONE: u8 = 7;
const NUM_REF_FRAMES: usize = 8;
const REFS_PER_FRAME: usize = 7;
/// `seq_force_screen_content_tools` / `seq_force_integer_mv`: chosen per frame.
const SELECT: u8 = 2;
const WARPEDMODEL_PREC_BITS: u32 = 16;
/// Global motion types.
const TRANSLATION: u8 = 1;
const ROTZOOM: u8 = 2;
const AFFINE: u8 = 3;
/// The surfaces a stream needs: the slots, the frame being decoded, a spare.
const SURFACES: u32 = NUM_REF_FRAMES as u32 + 2;

/// The default global motion parameters (identity).
const GM_IDENTITY: [i32; 6] = [0, 0, 1 << WARPEDMODEL_PREC_BITS, 0, 0, 1 << WARPEDMODEL_PREC_BITS];
/// Loop filter reference deltas after `setup_past_independence` (INTRA, LAST, LAST2, LAST3,
/// GOLDEN, BWDREF, ALTREF2, ALTREF).
const LF_REF_DELTAS: [i8; 8] = [1, 0, 0, 0, -1, 0, -1, -1];

/// One OBU of a temporal unit.
#[derive(Debug, Clone, Copy)]
pub struct Obu<'a> {
    pub kind: u8,
    pub extension: bool,
    pub temporal_id: u8,
    pub spatial_id: u8,
    pub payload: &'a [u8],
}

/// The OBUs of a packet (the low-overhead format MP4 and Matroska store). A damaged OBU ends
/// the list.
pub fn obus(mut data: &[u8]) -> Vec<Obu<'_>> {
    let mut out = Vec::new();
    while let Some(&head) = data.first() {
        let kind = (head >> 3) & 0xf;
        let extension = head & 4 != 0;
        let has_size = head & 2 != 0;
        let mut at = 1;
        let (mut temporal_id, mut spatial_id) = (0, 0);
        if extension {
            let Some(&e) = data.get(1) else { break };
            temporal_id = e >> 5;
            spatial_id = (e >> 3) & 3;
            at = 2;
        }
        let size = if has_size {
            let Some((s, n)) = data.get(at..).and_then(leb128) else { break };
            at += n;
            s as usize
        } else {
            data.len() - at
        };
        let Some(payload) = data.get(at..at.saturating_add(size)) else { break };
        out.push(Obu { kind, extension, temporal_id, spatial_id, payload });
        data = &data[at + size..];
    }
    out
}

// ------------------------------------------------------------------------- sequence header

/// A sequence header (AV1 specification §5.5), everything frame headers depend on.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Sequence {
    pub profile: u8,
    pub still_picture: bool,
    pub reduced_still_picture_header: bool,
    pub decoder_model_info_present: bool,
    pub equal_picture_interval: bool,
    pub buffer_removal_time_length: u32,
    pub frame_presentation_time_length: u32,
    /// `operating_point_idc` and `decoder_model_present_for_this_op` of each operating point.
    pub operating_points: Vec<(u16, bool)>,
    pub frame_width_bits: u32,
    pub frame_height_bits: u32,
    pub max_width: u32,
    pub max_height: u32,
    pub frame_id_numbers_present: bool,
    pub delta_frame_id_length: u32,
    pub additional_frame_id_length: u32,
    pub use_128x128_superblock: bool,
    pub enable_filter_intra: bool,
    pub enable_intra_edge_filter: bool,
    pub enable_interintra_compound: bool,
    pub enable_masked_compound: bool,
    pub enable_warped_motion: bool,
    pub enable_dual_filter: bool,
    pub enable_order_hint: bool,
    pub enable_jnt_comp: bool,
    pub enable_ref_frame_mvs: bool,
    pub seq_force_screen_content_tools: u8,
    pub seq_force_integer_mv: u8,
    pub order_hint_bits: u32,
    pub enable_superres: bool,
    pub enable_cdef: bool,
    pub enable_restoration: bool,
    pub bit_depth: u8,
    pub mono_chrome: bool,
    pub color_primaries: u8,
    pub transfer_characteristics: u8,
    pub matrix_coefficients: u8,
    pub color_range: bool,
    pub subsampling_x: bool,
    pub subsampling_y: bool,
    pub separate_uv_delta_q: bool,
    pub film_grain_params_present: bool,
}

impl Sequence {
    fn num_planes(&self) -> usize {
        if self.mono_chrome { 1 } else { 3 }
    }

    /// Operating point 0's `operating_point_idc`.
    fn operating_point_idc(&self) -> u16 {
        self.operating_points.first().map_or(0, |o| o.0)
    }

    /// Whether frames of two sequence headers fit the same decoder.
    fn same_layout(&self, other: &Sequence) -> bool {
        (self.profile, self.bit_depth, self.mono_chrome, self.subsampling_x, self.subsampling_y)
            == (other.profile, other.bit_depth, other.mono_chrome, other.subsampling_x, other.subsampling_y)
            && self.max_width == other.max_width
            && self.max_height == other.max_height
    }
}

/// Parses a sequence header OBU's payload.
pub fn parse_sequence(payload: &[u8]) -> Option<Sequence> {
    let mut r = BitReader::new(payload);
    let mut s = Sequence {
        profile: r.u8(3)?,
        still_picture: r.bit()?,
        reduced_still_picture_header: r.bit()?,
        ..Default::default()
    };
    if s.reduced_still_picture_header {
        r.skip(5)?; // seq_level_idx[0]
        s.operating_points.push((0, false));
    } else {
        let mut buffer_delay_length = 0;
        if r.bit()? {
            // timing_info()
            r.skip(64)?;
            s.equal_picture_interval = r.bit()?;
            if s.equal_picture_interval {
                r.uvlc()?;
            }
            s.decoder_model_info_present = r.bit()?;
            if s.decoder_model_info_present {
                buffer_delay_length = r.u32(5)? + 1;
                r.skip(32)?;
                s.buffer_removal_time_length = r.u32(5)? + 1;
                s.frame_presentation_time_length = r.u32(5)? + 1;
            }
        }
        let initial_display_delay_present = r.bit()?;
        let count = r.u32(5)? + 1;
        for _ in 0..count {
            let idc = r.u16(12)?;
            let level = r.u8(5)?;
            if level > 7 {
                r.skip(1)?; // seq_tier
            }
            let mut model = false;
            if s.decoder_model_info_present {
                model = r.bit()?;
                if model {
                    r.skip(2 * buffer_delay_length as usize + 1)?;
                }
            }
            if initial_display_delay_present && r.bit()? {
                r.skip(4)?;
            }
            s.operating_points.push((idc, model));
        }
    }
    s.frame_width_bits = r.u32(4)? + 1;
    s.frame_height_bits = r.u32(4)? + 1;
    s.max_width = r.u32(s.frame_width_bits)? + 1;
    s.max_height = r.u32(s.frame_height_bits)? + 1;
    if !s.reduced_still_picture_header {
        s.frame_id_numbers_present = r.bit()?;
    }
    if s.frame_id_numbers_present {
        s.delta_frame_id_length = r.u32(4)? + 2;
        s.additional_frame_id_length = r.u32(3)? + 1;
    }
    s.use_128x128_superblock = r.bit()?;
    s.enable_filter_intra = r.bit()?;
    s.enable_intra_edge_filter = r.bit()?;
    if s.reduced_still_picture_header {
        s.seq_force_screen_content_tools = SELECT;
        s.seq_force_integer_mv = SELECT;
    } else {
        s.enable_interintra_compound = r.bit()?;
        s.enable_masked_compound = r.bit()?;
        s.enable_warped_motion = r.bit()?;
        s.enable_dual_filter = r.bit()?;
        s.enable_order_hint = r.bit()?;
        if s.enable_order_hint {
            s.enable_jnt_comp = r.bit()?;
            s.enable_ref_frame_mvs = r.bit()?;
        }
        s.seq_force_screen_content_tools = if r.bit()? { SELECT } else { r.u8(1)? };
        s.seq_force_integer_mv =
            if s.seq_force_screen_content_tools > 0 { if r.bit()? { SELECT } else { r.u8(1)? } } else { SELECT };
        if s.enable_order_hint {
            s.order_hint_bits = r.u32(3)? + 1;
        }
    }
    s.enable_superres = r.bit()?;
    s.enable_cdef = r.bit()?;
    s.enable_restoration = r.bit()?;
    // color_config()
    let high_bitdepth = r.bit()?;
    s.bit_depth = if s.profile == 2 && high_bitdepth {
        if r.bit()? { 12 } else { 10 }
    } else if high_bitdepth {
        10
    } else {
        8
    };
    s.mono_chrome = if s.profile == 1 { false } else { r.bit()? };
    (s.color_primaries, s.transfer_characteristics, s.matrix_coefficients) = (2, 2, 2);
    if r.bit()? {
        s.color_primaries = r.u8(8)?;
        s.transfer_characteristics = r.u8(8)?;
        s.matrix_coefficients = r.u8(8)?;
    }
    if s.mono_chrome {
        s.color_range = r.bit()?;
        (s.subsampling_x, s.subsampling_y) = (true, true);
    } else if s.color_primaries == 1 && s.transfer_characteristics == 13 && s.matrix_coefficients == 0 {
        s.color_range = true;
    } else {
        s.color_range = r.bit()?;
        (s.subsampling_x, s.subsampling_y) = match s.profile {
            0 => (true, true),
            1 => (false, false),
            _ if s.bit_depth == 12 => {
                let x = r.bit()?;
                (x, if x { r.bit()? } else { false })
            }
            _ => (true, false),
        };
        if s.subsampling_x && s.subsampling_y {
            r.skip(2)?; // chroma_sample_position
        }
    }
    if !s.mono_chrome {
        s.separate_uv_delta_q = r.bit()?;
    }
    s.film_grain_params_present = r.bit()?;
    Some(s)
}

// ------------------------------------------------------------------------------ frame header

/// `film_grain_params()`, as coded or loaded from a reference.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FilmGrain {
    pub apply_grain: bool,
    pub grain_seed: u16,
    pub update_grain: bool,
    pub num_y_points: u8,
    pub point_y: [[u8; 2]; 14],
    pub chroma_scaling_from_luma: bool,
    pub num_cb_points: u8,
    pub point_cb: [[u8; 2]; 10],
    pub num_cr_points: u8,
    pub point_cr: [[u8; 2]; 10],
    pub grain_scaling_minus_8: u8,
    pub ar_coeff_lag: u8,
    /// Plus 128, as coded.
    pub ar_coeffs_y: [u8; 24],
    pub ar_coeffs_cb: [u8; 25],
    pub ar_coeffs_cr: [u8; 25],
    pub ar_coeff_shift_minus_6: u8,
    pub grain_scale_shift: u8,
    pub cb_mult: u8,
    pub cb_luma_mult: u8,
    pub cb_offset: u16,
    pub cr_mult: u8,
    pub cr_luma_mult: u8,
    pub cr_offset: u16,
    pub overlap_flag: bool,
    pub clip_to_restricted_range: bool,
}

/// A frame header (AV1 specification §5.9) with the state it loads from its references applied:
/// the loop filter deltas, segmentation features and global motion are the frame's effective
/// values.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FrameHeader {
    pub show_existing_frame: bool,
    pub frame_to_show_map_idx: u8,
    pub frame_type: u8,
    pub show_frame: bool,
    pub showable_frame: bool,
    pub error_resilient_mode: bool,
    pub disable_cdf_update: bool,
    pub allow_screen_content_tools: bool,
    pub force_integer_mv: bool,
    pub current_frame_id: u32,
    pub order_hint: u32,
    pub primary_ref_frame: u8,
    pub refresh_frame_flags: u8,
    pub ref_frame_idx: [u8; REFS_PER_FRAME],
    pub frame_width: u32,
    pub upscaled_width: u32,
    pub frame_height: u32,
    pub render_width: u32,
    pub render_height: u32,
    pub use_superres: bool,
    pub superres_denom: u32,
    pub mi_cols: u32,
    pub mi_rows: u32,
    pub allow_intrabc: bool,
    pub allow_high_precision_mv: bool,
    /// 0 EIGHTTAP, 1 EIGHTTAP_SMOOTH, 2 EIGHTTAP_SHARP, 3 BILINEAR, 4 SWITCHABLE.
    pub interpolation_filter: u8,
    pub is_motion_mode_switchable: bool,
    pub use_ref_frame_mvs: bool,
    /// Each reference's order hint (index LAST_FRAME..ALTREF_FRAME, 1 to 7).
    pub order_hints: [u32; 8],
    pub disable_frame_end_update_cdf: bool,
    // tiles
    pub tile_cols: u32,
    pub tile_rows: u32,
    pub tile_cols_log2: u32,
    pub tile_rows_log2: u32,
    pub mi_col_starts: Vec<u32>,
    pub mi_row_starts: Vec<u32>,
    pub context_update_tile_id: u32,
    pub tile_size_bytes: u32,
    // quantisation
    pub base_q_idx: u8,
    pub delta_q_y_dc: i8,
    pub delta_q_u_dc: i8,
    pub delta_q_u_ac: i8,
    pub delta_q_v_dc: i8,
    pub delta_q_v_ac: i8,
    pub using_qmatrix: bool,
    pub qm_y: u8,
    pub qm_u: u8,
    pub qm_v: u8,
    // segmentation
    pub segmentation_enabled: bool,
    pub segmentation_update_map: bool,
    pub segmentation_temporal_update: bool,
    pub segmentation_update_data: bool,
    pub feature_enabled: [[bool; 8]; 8],
    pub feature_data: [[i16; 8]; 8],
    pub delta_q_present: bool,
    pub delta_q_res: u8,
    pub delta_lf_present: bool,
    pub delta_lf_res: u8,
    pub delta_lf_multi: bool,
    pub coded_lossless: bool,
    pub all_lossless: bool,
    // loop filter
    pub loop_filter_level: [u8; 4],
    pub loop_filter_sharpness: u8,
    pub loop_filter_delta_enabled: bool,
    pub loop_filter_delta_update: bool,
    pub loop_filter_ref_deltas: [i8; 8],
    pub loop_filter_mode_deltas: [i8; 2],
    // CDEF
    pub cdef_damping_minus_3: u8,
    pub cdef_bits: u8,
    pub cdef_y_pri: [u8; 8],
    /// As coded (0 to 3; 3 means a strength of 4).
    pub cdef_y_sec: [u8; 8],
    pub cdef_uv_pri: [u8; 8],
    pub cdef_uv_sec: [u8; 8],
    // loop restoration
    /// `FrameRestorationType` per plane: 0 none, 1 Wiener, 2 self-guided, 3 switchable.
    pub frame_restoration_type: [u8; 3],
    /// log2 of `LoopRestorationSize` per plane (0 when no plane uses restoration).
    pub log2_restoration_size: [u8; 3],
    pub tx_mode: u8,
    pub reference_select: bool,
    pub skip_mode_present: bool,
    pub allow_warped_motion: bool,
    pub reduced_tx_set: bool,
    /// Per reference (index LAST_FRAME..ALTREF_FRAME, 1 to 7).
    pub gm_type: [u8; 8],
    pub gm_params: [[i32; 6]; 8],
    pub film_grain: FilmGrain,
    /// Where the uncompressed header ends, in bits from the payload's start.
    pub header_bits: usize,
}

impl FrameHeader {
    pub fn is_intra(&self) -> bool {
        self.frame_type == KEY_FRAME || self.frame_type == INTRA_ONLY_FRAME
    }

    pub fn num_tiles(&self) -> u32 {
        self.tile_cols * self.tile_rows
    }
}

/// A reference slot: the frame in it and what later frames load from it.
#[derive(Debug, Clone, Default)]
struct RefSlot {
    valid: bool,
    surface: Option<u8>,
    frame_id: u32,
    upscaled_width: u32,
    frame_height: u32,
    render_width: u32,
    render_height: u32,
    frame_type: u8,
    order_hint: u32,
    gm_params: [[i32; 6]; 8],
    lf_ref_deltas: [i8; 8],
    lf_mode_deltas: [i8; 2],
    feature_enabled: [[bool; 8]; 8],
    feature_data: [[i16; 8]; 8],
    film_grain: FilmGrain,
}

/// `su(n)`.
fn su(r: &mut BitReader, n: u32) -> Option<i32> {
    let v = r.u32(n)? as i32;
    let sign = 1i32 << (n - 1);
    Some(if v & sign != 0 { v - 2 * sign } else { v })
}

/// `ns(n)`: a value below `n` in as few bits as it takes.
fn ns(r: &mut BitReader, n: u32) -> Option<u32> {
    if n <= 1 {
        return Some(0);
    }
    let w = 32 - n.leading_zeros();
    let m = (1u32 << w) - n;
    let v = r.u32(w - 1)?;
    if v < m {
        return Some(v);
    }
    Some((v << 1) - m + r.u32(1)?)
}

fn tile_log2(blk: u32, target: u32) -> u32 {
    let mut k = 0;
    while (blk << k) < target {
        k += 1;
    }
    k
}

fn decode_subexp(r: &mut BitReader, num_syms: i32) -> Option<i32> {
    let (mut i, mut mk, k) = (0, 0i32, 3);
    loop {
        let b2 = if i > 0 { k + i - 1 } else { k };
        let a = 1i32 << b2;
        if num_syms <= mk + 3 * a {
            return Some(ns(r, (num_syms - mk) as u32)? as i32 + mk);
        }
        if r.bit()? {
            i += 1;
            mk += a;
        } else {
            return Some(r.u32(b2 as u32)? as i32 + mk);
        }
    }
}

fn inverse_recenter(r: i32, v: i32) -> i32 {
    if v > 2 * r {
        v
    } else if v & 1 != 0 {
        r - ((v + 1) >> 1)
    } else {
        r + (v >> 1)
    }
}

fn decode_signed_subexp_with_ref(r: &mut BitReader, low: i32, high: i32, reference: i32) -> Option<i32> {
    let mx = high - low;
    let rr = reference - low;
    let v = decode_subexp(r, mx)?;
    let x = if (rr << 1) <= mx { inverse_recenter(rr, v) } else { mx - 1 - inverse_recenter(mx - 1 - rr, v) };
    Some(x + low)
}

/// The header parser's view of the stream: the sequence header and the reference slots.
struct Parser<'a> {
    seq: &'a Sequence,
    slots: &'a mut [RefSlot; NUM_REF_FRAMES],
    current_frame_id: &'a mut u32,
}

impl Parser<'_> {
    fn relative_dist(&self, a: u32, b: u32) -> i32 {
        if !self.seq.enable_order_hint {
            return 0;
        }
        let bits = self.seq.order_hint_bits;
        let diff = a as i32 - b as i32;
        let m = 1i32 << (bits - 1);
        (diff & (m - 1)) - (diff & m)
    }

    fn parse(&mut self, payload: &[u8], temporal_id: u8, spatial_id: u8) -> Option<FrameHeader> {
        let seq = self.seq;
        let mut r = BitReader::new(payload);
        let mut h = FrameHeader::default();
        let id_len = seq.additional_frame_id_length + seq.delta_frame_id_length;
        let all_frames = 0xffu8;
        if seq.reduced_still_picture_header {
            h.frame_type = KEY_FRAME;
            h.show_frame = true;
        } else {
            h.show_existing_frame = r.bit()?;
            if h.show_existing_frame {
                h.frame_to_show_map_idx = r.u8(3)?;
                if seq.decoder_model_info_present && !seq.equal_picture_interval {
                    r.skip(seq.frame_presentation_time_length as usize)?;
                }
                if seq.frame_id_numbers_present {
                    r.skip(id_len as usize)?;
                }
                let slot = &self.slots[h.frame_to_show_map_idx as usize];
                h.frame_type = slot.frame_type;
                h.show_frame = true;
                if h.frame_type == KEY_FRAME {
                    h.refresh_frame_flags = all_frames;
                }
                if seq.film_grain_params_present {
                    h.film_grain = slot.film_grain.clone();
                }
                h.header_bits = r.position();
                return Some(h);
            }
            h.frame_type = r.u8(2)?;
            h.show_frame = r.bit()?;
            if h.show_frame && seq.decoder_model_info_present && !seq.equal_picture_interval {
                r.skip(seq.frame_presentation_time_length as usize)?;
            }
            h.showable_frame = if h.show_frame { h.frame_type != KEY_FRAME } else { r.bit()? };
            h.error_resilient_mode = if h.frame_type == SWITCH_FRAME || (h.frame_type == KEY_FRAME && h.show_frame) {
                true
            } else {
                r.bit()?
            };
        }
        let intra = h.is_intra();
        if h.frame_type == KEY_FRAME && h.show_frame {
            for s in self.slots.iter_mut() {
                s.valid = false;
                s.order_hint = 0;
            }
        }
        h.disable_cdf_update = r.bit()?;
        h.allow_screen_content_tools = if seq.seq_force_screen_content_tools == SELECT {
            r.bit()?
        } else {
            seq.seq_force_screen_content_tools == 1
        };
        h.force_integer_mv = if h.allow_screen_content_tools {
            if seq.seq_force_integer_mv == SELECT { r.bit()? } else { seq.seq_force_integer_mv == 1 }
        } else {
            false
        };
        if intra {
            h.force_integer_mv = true;
        }
        if seq.frame_id_numbers_present {
            h.current_frame_id = r.u32(id_len)?;
            *self.current_frame_id = h.current_frame_id;
            // mark_ref_frames()
            let diff_len = seq.delta_frame_id_length;
            let cur = h.current_frame_id;
            for s in self.slots.iter_mut() {
                if cur > (1 << diff_len) {
                    if s.frame_id > cur || s.frame_id < cur - (1 << diff_len) {
                        s.valid = false;
                    }
                } else if s.frame_id > cur && s.frame_id < (1 << id_len) + cur - (1 << diff_len) {
                    s.valid = false;
                }
            }
        }
        let frame_size_override = if h.frame_type == SWITCH_FRAME {
            true
        } else if seq.reduced_still_picture_header {
            false
        } else {
            r.bit()?
        };
        h.order_hint = r.u32(seq.order_hint_bits)?;
        h.primary_ref_frame = if intra || h.error_resilient_mode { PRIMARY_REF_NONE } else { r.u8(3)? };
        if seq.decoder_model_info_present && r.bit()? {
            // buffer_removal_time for the operating points this frame is in
            for &(idc, model) in &seq.operating_points {
                if model {
                    let in_temporal = (idc >> temporal_id) & 1 != 0;
                    let in_spatial = (idc >> (spatial_id + 8)) & 1 != 0;
                    if idc == 0 || (in_temporal && in_spatial) {
                        r.skip(seq.buffer_removal_time_length as usize)?;
                    }
                }
            }
        }
        h.refresh_frame_flags = if h.frame_type == SWITCH_FRAME || (h.frame_type == KEY_FRAME && h.show_frame) {
            all_frames
        } else {
            r.u8(8)?
        };
        if (!intra || h.refresh_frame_flags != all_frames) && h.error_resilient_mode && seq.enable_order_hint {
            for s in self.slots.iter_mut() {
                let hint = r.u32(seq.order_hint_bits)?;
                if hint != s.order_hint {
                    s.valid = false;
                    s.order_hint = hint;
                }
            }
        }

        let frame_size = |r: &mut BitReader, h: &mut FrameHeader| -> Option<()> {
            if frame_size_override {
                h.frame_width = r.u32(seq.frame_width_bits)? + 1;
                h.frame_height = r.u32(seq.frame_height_bits)? + 1;
            } else {
                (h.frame_width, h.frame_height) = (seq.max_width, seq.max_height);
            }
            Some(())
        };
        let superres = |r: &mut BitReader, h: &mut FrameHeader| -> Option<()> {
            h.use_superres = seq.enable_superres && r.bit()?;
            h.superres_denom = if h.use_superres { r.u32(3)? + 9 } else { 8 };
            h.upscaled_width = h.frame_width;
            h.frame_width = (h.upscaled_width * 8 + h.superres_denom / 2) / h.superres_denom;
            Some(())
        };
        let render_size = |r: &mut BitReader, h: &mut FrameHeader| -> Option<()> {
            if r.bit()? {
                h.render_width = r.u32(16)? + 1;
                h.render_height = r.u32(16)? + 1;
            } else {
                (h.render_width, h.render_height) = (h.upscaled_width, h.frame_height);
            }
            Some(())
        };
        if intra {
            frame_size(&mut r, &mut h)?;
            superres(&mut r, &mut h)?;
            render_size(&mut r, &mut h)?;
            if h.allow_screen_content_tools && h.upscaled_width == h.frame_width {
                h.allow_intrabc = r.bit()?;
            }
        } else {
            let short_signaling = seq.enable_order_hint && r.bit()?;
            if short_signaling {
                let last = r.u8(3)?;
                let gold = r.u8(3)?;
                h.ref_frame_idx = self.set_frame_refs(last, gold, h.order_hint);
            }
            for idx in h.ref_frame_idx.iter_mut() {
                if !short_signaling {
                    *idx = r.u8(3)?;
                }
                if seq.frame_id_numbers_present {
                    r.skip(seq.delta_frame_id_length as usize)?;
                }
            }
            if frame_size_override && !h.error_resilient_mode {
                // frame_size_with_refs()
                let mut found = false;
                for i in 0..REFS_PER_FRAME {
                    if r.bit()? {
                        let s = &self.slots[h.ref_frame_idx[i] as usize];
                        h.frame_width = s.upscaled_width;
                        h.frame_height = s.frame_height;
                        h.render_width = s.render_width;
                        h.render_height = s.render_height;
                        found = true;
                        break;
                    }
                }
                if found {
                    superres(&mut r, &mut h)?;
                } else {
                    frame_size(&mut r, &mut h)?;
                    superres(&mut r, &mut h)?;
                    render_size(&mut r, &mut h)?;
                }
            } else {
                frame_size(&mut r, &mut h)?;
                superres(&mut r, &mut h)?;
                render_size(&mut r, &mut h)?;
            }
            h.allow_high_precision_mv = if h.force_integer_mv { false } else { r.bit()? };
            h.interpolation_filter = if r.bit()? { 4 } else { r.u8(2)? };
            h.is_motion_mode_switchable = r.bit()?;
            h.use_ref_frame_mvs = if h.error_resilient_mode || !seq.enable_ref_frame_mvs { false } else { r.bit()? };
            for i in 0..REFS_PER_FRAME {
                h.order_hints[1 + i] = self.slots[h.ref_frame_idx[i] as usize].order_hint;
            }
        }
        h.mi_cols = 2 * h.frame_width.div_ceil(8);
        h.mi_rows = 2 * h.frame_height.div_ceil(8);
        h.disable_frame_end_update_cdf =
            if seq.reduced_still_picture_header || h.disable_cdf_update { true } else { r.bit()? };

        // state from the primary reference, or the defaults
        let mut prev_gm = [GM_IDENTITY; 8];
        if h.primary_ref_frame == PRIMARY_REF_NONE {
            h.loop_filter_delta_enabled = true;
            h.loop_filter_ref_deltas = LF_REF_DELTAS;
        } else {
            let prev = &self.slots[h.ref_frame_idx[h.primary_ref_frame as usize] as usize];
            prev_gm = prev.gm_params;
            h.loop_filter_ref_deltas = prev.lf_ref_deltas;
            h.loop_filter_mode_deltas = prev.lf_mode_deltas;
            h.feature_enabled = prev.feature_enabled;
            h.feature_data = prev.feature_data;
        }

        self.tile_info(&mut r, &mut h)?;

        // quantization_params()
        h.base_q_idx = r.u8(8)?;
        let delta_q = |r: &mut BitReader| -> Option<i8> { if r.bit()? { Some(su(r, 7)? as i8) } else { Some(0) } };
        h.delta_q_y_dc = delta_q(&mut r)?;
        if seq.num_planes() > 1 {
            let diff_uv_delta = seq.separate_uv_delta_q && r.bit()?;
            h.delta_q_u_dc = delta_q(&mut r)?;
            h.delta_q_u_ac = delta_q(&mut r)?;
            if diff_uv_delta {
                h.delta_q_v_dc = delta_q(&mut r)?;
                h.delta_q_v_ac = delta_q(&mut r)?;
            } else {
                h.delta_q_v_dc = h.delta_q_u_dc;
                h.delta_q_v_ac = h.delta_q_u_ac;
            }
        }
        h.using_qmatrix = r.bit()?;
        if h.using_qmatrix {
            h.qm_y = r.u8(4)?;
            h.qm_u = r.u8(4)?;
            h.qm_v = if seq.separate_uv_delta_q { r.u8(4)? } else { h.qm_u };
        }

        // segmentation_params()
        h.segmentation_enabled = r.bit()?;
        if h.segmentation_enabled {
            if h.primary_ref_frame == PRIMARY_REF_NONE {
                h.segmentation_update_map = true;
                h.segmentation_update_data = true;
            } else {
                h.segmentation_update_map = r.bit()?;
                if h.segmentation_update_map {
                    h.segmentation_temporal_update = r.bit()?;
                }
                h.segmentation_update_data = r.bit()?;
            }
            if h.segmentation_update_data {
                const BITS: [u32; 8] = [8, 6, 6, 6, 6, 3, 0, 0];
                const SIGNED: [bool; 8] = [true, true, true, true, true, false, false, false];
                const MAX: [i32; 8] = [255, 63, 63, 63, 63, 7, 0, 0];
                for i in 0..8 {
                    for j in 0..8 {
                        let enabled = r.bit()?;
                        h.feature_enabled[i][j] = enabled;
                        let mut value = 0;
                        if enabled {
                            value = if SIGNED[j] {
                                su(&mut r, 1 + BITS[j])?.clamp(-MAX[j], MAX[j])
                            } else {
                                (r.u32(BITS[j])? as i32).clamp(0, MAX[j])
                            };
                        }
                        h.feature_data[i][j] = value as i16;
                    }
                }
            }
        } else {
            h.feature_enabled = [[false; 8]; 8];
            h.feature_data = [[0; 8]; 8];
        }

        // delta_q_params(), delta_lf_params()
        if h.base_q_idx > 0 {
            h.delta_q_present = r.bit()?;
        }
        if h.delta_q_present {
            h.delta_q_res = r.u8(2)?;
            if !h.allow_intrabc {
                h.delta_lf_present = r.bit()?;
            }
            if h.delta_lf_present {
                h.delta_lf_res = r.u8(2)?;
                h.delta_lf_multi = r.bit()?;
            }
        }

        // lossless
        h.coded_lossless = (0..8).all(|seg| {
            let mut q = h.base_q_idx as i32;
            if h.segmentation_enabled && h.feature_enabled[seg][0] {
                q = (q + h.feature_data[seg][0] as i32).clamp(0, 255);
            }
            q == 0
                && h.delta_q_y_dc == 0
                && h.delta_q_u_ac == 0
                && h.delta_q_u_dc == 0
                && h.delta_q_v_ac == 0
                && h.delta_q_v_dc == 0
        });
        h.all_lossless = h.coded_lossless && h.frame_width == h.upscaled_width;

        // loop_filter_params()
        if h.coded_lossless || h.allow_intrabc {
            // no deblocking at all
            h.loop_filter_delta_enabled = false;
            h.loop_filter_ref_deltas = LF_REF_DELTAS;
            h.loop_filter_mode_deltas = [0, 0];
        } else {
            h.loop_filter_level[0] = r.u8(6)?;
            h.loop_filter_level[1] = r.u8(6)?;
            if seq.num_planes() > 1 && (h.loop_filter_level[0] != 0 || h.loop_filter_level[1] != 0) {
                h.loop_filter_level[2] = r.u8(6)?;
                h.loop_filter_level[3] = r.u8(6)?;
            }
            h.loop_filter_sharpness = r.u8(3)?;
            h.loop_filter_delta_enabled = r.bit()?;
            if h.loop_filter_delta_enabled {
                h.loop_filter_delta_update = r.bit()?;
                if h.loop_filter_delta_update {
                    for d in h.loop_filter_ref_deltas.iter_mut() {
                        if r.bit()? {
                            *d = su(&mut r, 7)? as i8;
                        }
                    }
                    for d in h.loop_filter_mode_deltas.iter_mut() {
                        if r.bit()? {
                            *d = su(&mut r, 7)? as i8;
                        }
                    }
                }
            }
        }

        // cdef_params()
        if !(h.coded_lossless || h.allow_intrabc || !seq.enable_cdef) {
            h.cdef_damping_minus_3 = r.u8(2)?;
            h.cdef_bits = r.u8(2)?;
            for i in 0..(1usize << h.cdef_bits) {
                h.cdef_y_pri[i] = r.u8(4)?;
                h.cdef_y_sec[i] = r.u8(2)?;
                if seq.num_planes() > 1 {
                    h.cdef_uv_pri[i] = r.u8(4)?;
                    h.cdef_uv_sec[i] = r.u8(2)?;
                }
            }
        }

        // lr_params()
        if !(h.all_lossless || h.allow_intrabc || !seq.enable_restoration) {
            const REMAP: [u8; 4] = [0, 3, 1, 2];
            let (mut uses_lr, mut uses_chroma_lr) = (false, false);
            for (i, t) in h.frame_restoration_type.iter_mut().enumerate().take(seq.num_planes()) {
                *t = REMAP[r.u8(2)? as usize];
                if *t != 0 {
                    uses_lr = true;
                    uses_chroma_lr |= i > 0;
                }
            }
            if uses_lr {
                let mut shift = r.u8(1)?;
                if seq.use_128x128_superblock {
                    shift += 1;
                } else if shift != 0 {
                    shift += r.u8(1)?;
                }
                let luma = 6 + shift; // RESTORATION_TILESIZE_MAX (256) >> (2 - shift)
                let uv_shift = if seq.subsampling_x && seq.subsampling_y && uses_chroma_lr { r.u8(1)? } else { 0 };
                h.log2_restoration_size = [luma, luma - uv_shift, luma - uv_shift];
            }
        }

        // read_tx_mode(): ONLY_4X4 0, TX_MODE_LARGEST 1, TX_MODE_SELECT 2
        h.tx_mode = if h.coded_lossless {
            0
        } else if r.bit()? {
            2
        } else {
            1
        };
        h.reference_select = if intra { false } else { r.bit()? };
        if self.skip_mode_allowed(&h) {
            h.skip_mode_present = r.bit()?;
        }
        h.allow_warped_motion =
            if intra || h.error_resilient_mode || !seq.enable_warped_motion { false } else { r.bit()? };
        h.reduced_tx_set = r.bit()?;

        // global_motion_params()
        h.gm_params = [GM_IDENTITY; 8];
        if !intra {
            for (rf, prev) in prev_gm.iter().enumerate().skip(1) {
                let kind = if r.bit()? {
                    if r.bit()? {
                        ROTZOOM
                    } else if r.bit()? {
                        TRANSLATION
                    } else {
                        AFFINE
                    }
                } else {
                    0
                };
                h.gm_type[rf] = kind;
                let read = |idx: usize, r: &mut BitReader, h: &mut FrameHeader| -> Option<()> {
                    let (mut abs_bits, mut prec_bits) = (12u32, 15u32);
                    if idx < 2 {
                        if kind == TRANSLATION {
                            let lower = !h.allow_high_precision_mv as u32;
                            abs_bits = 9 - lower;
                            prec_bits = 3 - lower;
                        } else {
                            abs_bits = 12;
                            prec_bits = 6;
                        }
                    }
                    let prec_diff = WARPEDMODEL_PREC_BITS - prec_bits;
                    let round = if idx % 3 == 2 { 1i32 << WARPEDMODEL_PREC_BITS } else { 0 };
                    let sub = if idx % 3 == 2 { 1i32 << prec_bits } else { 0 };
                    let mx = 1i32 << abs_bits;
                    let reference = (prev[idx] >> prec_diff) - sub;
                    h.gm_params[rf][idx] =
                        (decode_signed_subexp_with_ref(r, -mx, mx + 1, reference)? << prec_diff) + round;
                    Some(())
                };
                if kind >= ROTZOOM {
                    read(2, &mut r, &mut h)?;
                    read(3, &mut r, &mut h)?;
                    if kind == AFFINE {
                        read(4, &mut r, &mut h)?;
                        read(5, &mut r, &mut h)?;
                    } else {
                        h.gm_params[rf][4] = -h.gm_params[rf][3];
                        h.gm_params[rf][5] = h.gm_params[rf][2];
                    }
                }
                if kind >= TRANSLATION {
                    read(0, &mut r, &mut h)?;
                    read(1, &mut r, &mut h)?;
                }
            }
        }

        self.film_grain_params(&mut r, &mut h)?;
        h.header_bits = r.position();
        Some(h)
    }

    /// `set_frame_refs()` (§7.8): the references from LAST and GOLDEN alone.
    fn set_frame_refs(&self, last: u8, gold: u8, order_hint: u32) -> [u8; REFS_PER_FRAME] {
        let mut idx = [-1i32; REFS_PER_FRAME];
        idx[0] = last as i32;
        idx[3] = gold as i32; // GOLDEN_FRAME - LAST_FRAME
        let mut used = [false; NUM_REF_FRAMES];
        used[last as usize] = true;
        used[gold as usize] = true;
        let cur = 1i32 << (self.seq.order_hint_bits - 1);
        let shifted: Vec<i32> = self.slots.iter().map(|s| cur + self.relative_dist(s.order_hint, order_hint)).collect();
        let find = |used: &[bool; NUM_REF_FRAMES], backward: bool, latest: bool| -> i32 {
            let mut found = -1i32;
            let mut best = 0;
            for i in 0..NUM_REF_FRAMES {
                let hint = shifted[i];
                let side = if backward { hint >= cur } else { hint < cur };
                if used[i] || !side {
                    continue;
                }
                let better = if latest { hint >= best } else { hint < best };
                if found < 0 || better {
                    found = i as i32;
                    best = hint;
                }
            }
            found
        };
        // ALTREF: the latest backward reference; BWDREF, ALTREF2: the earliest ones
        for (slot, latest) in [(6usize, true), (4, false), (5, false)] {
            let r = find(&used, true, latest);
            if r >= 0 {
                idx[slot] = r;
                used[r as usize] = true;
            }
        }
        // LAST2, LAST3, BWDREF, ALTREF2, ALTREF: the latest forward references left
        for slot in [1usize, 2, 4, 5, 6] {
            if idx[slot] < 0 {
                let r = find(&used, false, true);
                if r >= 0 {
                    idx[slot] = r;
                    used[r as usize] = true;
                }
            }
        }
        // anything left: the earliest frame of all
        let mut earliest = -1i32;
        let mut earliest_hint = 0;
        for (i, &hint) in shifted.iter().enumerate() {
            if earliest < 0 || hint < earliest_hint {
                earliest = i as i32;
                earliest_hint = hint;
            }
        }
        idx.map(|v| if v < 0 { earliest as u8 } else { v as u8 })
    }

    fn tile_info(&self, r: &mut BitReader, h: &mut FrameHeader) -> Option<()> {
        let seq = self.seq;
        let sb_shift = if seq.use_128x128_superblock { 5 } else { 4 };
        let sb_cols = (h.mi_cols + (1 << sb_shift) - 1) >> sb_shift;
        let sb_rows = (h.mi_rows + (1 << sb_shift) - 1) >> sb_shift;
        let sb_size = sb_shift + 2;
        let max_tile_width_sb = 4096 >> sb_size;
        let mut max_tile_area_sb = (4096 * 2304) >> (2 * sb_size);
        let min_log2_cols = tile_log2(max_tile_width_sb, sb_cols);
        let max_log2_cols = tile_log2(1, sb_cols.min(64));
        let max_log2_rows = tile_log2(1, sb_rows.min(64));
        let min_log2_tiles = min_log2_cols.max(tile_log2(max_tile_area_sb, sb_rows * sb_cols));
        h.mi_col_starts.clear();
        h.mi_row_starts.clear();
        if r.bit()? {
            // uniform spacing
            h.tile_cols_log2 = min_log2_cols;
            while h.tile_cols_log2 < max_log2_cols && r.bit()? {
                h.tile_cols_log2 += 1;
            }
            let width_sb = (sb_cols + (1 << h.tile_cols_log2) - 1) >> h.tile_cols_log2;
            let mut start = 0;
            while start < sb_cols {
                h.mi_col_starts.push(start << sb_shift);
                start += width_sb;
            }
            h.tile_cols = h.mi_col_starts.len() as u32;
            h.mi_col_starts.push(h.mi_cols);
            h.tile_rows_log2 = min_log2_tiles.saturating_sub(h.tile_cols_log2);
            while h.tile_rows_log2 < max_log2_rows && r.bit()? {
                h.tile_rows_log2 += 1;
            }
            let height_sb = (sb_rows + (1 << h.tile_rows_log2) - 1) >> h.tile_rows_log2;
            let mut start = 0;
            while start < sb_rows {
                h.mi_row_starts.push(start << sb_shift);
                start += height_sb;
            }
            h.tile_rows = h.mi_row_starts.len() as u32;
            h.mi_row_starts.push(h.mi_rows);
        } else {
            let mut widest = 0;
            let mut start = 0;
            while start < sb_cols {
                h.mi_col_starts.push(start << sb_shift);
                let size = ns(r, (sb_cols - start).min(max_tile_width_sb))? + 1;
                widest = widest.max(size);
                start += size;
            }
            h.tile_cols = h.mi_col_starts.len() as u32;
            h.mi_col_starts.push(h.mi_cols);
            h.tile_cols_log2 = tile_log2(1, h.tile_cols);
            max_tile_area_sb =
                if min_log2_tiles > 0 { (sb_rows * sb_cols) >> (min_log2_tiles + 1) } else { sb_rows * sb_cols };
            let max_height_sb = (max_tile_area_sb / widest.max(1)).max(1);
            let mut start = 0;
            while start < sb_rows {
                h.mi_row_starts.push(start << sb_shift);
                start += ns(r, (sb_rows - start).min(max_height_sb))? + 1;
            }
            h.tile_rows = h.mi_row_starts.len() as u32;
            h.mi_row_starts.push(h.mi_rows);
            h.tile_rows_log2 = tile_log2(1, h.tile_rows);
        }
        if h.tile_cols > 64 || h.tile_rows > 64 {
            return None;
        }
        if h.tile_cols_log2 > 0 || h.tile_rows_log2 > 0 {
            h.context_update_tile_id = r.u32(h.tile_rows_log2 + h.tile_cols_log2)?;
            h.tile_size_bytes = r.u32(2)? + 1;
        }
        Some(())
    }

    fn skip_mode_allowed(&self, h: &FrameHeader) -> bool {
        if h.is_intra() || !h.reference_select || !self.seq.enable_order_hint {
            return false;
        }
        let hint = |i: usize| self.slots[h.ref_frame_idx[i] as usize].order_hint;
        let (mut forward, mut forward_hint) = (None, 0);
        let mut backward = None;
        let mut backward_hint = 0;
        for i in 0..REFS_PER_FRAME {
            let rh = hint(i);
            let d = self.relative_dist(rh, h.order_hint);
            if d < 0 {
                if forward.is_none() || self.relative_dist(rh, forward_hint) > 0 {
                    forward = Some(i);
                    forward_hint = rh;
                }
            } else if d > 0 && (backward.is_none() || self.relative_dist(rh, backward_hint) < 0) {
                backward = Some(i);
                backward_hint = rh;
            }
        }
        if forward.is_none() {
            return false;
        }
        if backward.is_some() {
            return true;
        }
        (0..REFS_PER_FRAME).any(|i| self.relative_dist(hint(i), forward_hint) < 0)
    }

    fn film_grain_params(&self, r: &mut BitReader, h: &mut FrameHeader) -> Option<()> {
        let seq = self.seq;
        if !seq.film_grain_params_present || (!h.show_frame && !h.showable_frame) {
            return Some(());
        }
        let mut g = FilmGrain { apply_grain: r.bit()?, ..Default::default() };
        if !g.apply_grain {
            return Some(());
        }
        g.grain_seed = r.u16(16)?;
        g.update_grain = if h.frame_type == INTER_FRAME { r.bit()? } else { true };
        if !g.update_grain {
            let from = r.u8(3)? as usize;
            let seed = g.grain_seed;
            g = self.slots[from].film_grain.clone();
            g.grain_seed = seed;
            h.film_grain = g;
            return Some(());
        }
        g.num_y_points = r.u8(4)?.min(14);
        for i in 0..g.num_y_points as usize {
            g.point_y[i] = [r.u8(8)?, r.u8(8)?];
        }
        g.chroma_scaling_from_luma = if seq.mono_chrome { false } else { r.bit()? };
        if !(seq.mono_chrome
            || g.chroma_scaling_from_luma
            || (seq.subsampling_x && seq.subsampling_y && g.num_y_points == 0))
        {
            g.num_cb_points = r.u8(4)?.min(10);
            for i in 0..g.num_cb_points as usize {
                g.point_cb[i] = [r.u8(8)?, r.u8(8)?];
            }
            g.num_cr_points = r.u8(4)?.min(10);
            for i in 0..g.num_cr_points as usize {
                g.point_cr[i] = [r.u8(8)?, r.u8(8)?];
            }
        }
        g.grain_scaling_minus_8 = r.u8(2)?;
        g.ar_coeff_lag = r.u8(2)?;
        let num_pos_luma = 2 * g.ar_coeff_lag as usize * (g.ar_coeff_lag as usize + 1);
        let num_pos_chroma = if g.num_y_points > 0 {
            for c in g.ar_coeffs_y.iter_mut().take(num_pos_luma) {
                *c = r.u8(8)?;
            }
            num_pos_luma + 1
        } else {
            num_pos_luma
        };
        if g.chroma_scaling_from_luma || g.num_cb_points > 0 {
            for c in g.ar_coeffs_cb.iter_mut().take(num_pos_chroma) {
                *c = r.u8(8)?;
            }
        }
        if g.chroma_scaling_from_luma || g.num_cr_points > 0 {
            for c in g.ar_coeffs_cr.iter_mut().take(num_pos_chroma) {
                *c = r.u8(8)?;
            }
        }
        g.ar_coeff_shift_minus_6 = r.u8(2)?;
        g.grain_scale_shift = r.u8(2)?;
        if g.num_cb_points > 0 {
            g.cb_mult = r.u8(8)?;
            g.cb_luma_mult = r.u8(8)?;
            g.cb_offset = r.u16(9)?;
        }
        if g.num_cr_points > 0 {
            g.cr_mult = r.u8(8)?;
            g.cr_luma_mult = r.u8(8)?;
            g.cr_offset = r.u16(9)?;
        }
        g.overlap_flag = r.bit()?;
        g.clip_to_restricted_range = r.bit()?;
        h.film_grain = g;
        Some(())
    }
}

/// One tile of a tile group: its number, and where its data is in the group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tile {
    pub number: u32,
    pub offset: usize,
    pub size: usize,
}

/// The tiles in a tile group (`data` from the tile group's start): the first and last tile
/// numbers, and the tiles.
pub fn tile_group(data: &[u8], h: &FrameHeader) -> Option<(u32, u32, Vec<Tile>)> {
    let num_tiles = h.num_tiles();
    let mut r = BitReader::new(data);
    let (mut start, mut end) = (0, num_tiles - 1);
    if num_tiles > 1 && r.bit()? {
        let bits = h.tile_cols_log2 + h.tile_rows_log2;
        start = r.u32(bits)?;
        end = r.u32(bits)?;
    }
    if start > end || end >= num_tiles {
        return None;
    }
    let mut at = r.position().div_ceil(8);
    let mut tiles = Vec::with_capacity((end - start + 1) as usize);
    for n in start..=end {
        let size = if n == end {
            data.len().checked_sub(at)?
        } else {
            let bytes = h.tile_size_bytes as usize;
            let field = data.get(at..at + bytes)?;
            at += bytes;
            field.iter().rev().fold(0usize, |acc, &b| (acc << 8) | b as usize) + 1
        };
        if at + size > data.len() {
            return None;
        }
        tiles.push(Tile { number: n, offset: at, size });
        at += size;
    }
    Some((start, end, tiles))
}

// ------------------------------------------------------------------------------- decoding

/// A frame whose tile groups are being gathered.
struct Building {
    header: FrameHeader,
    spatial_id: u8,
    bitstream: Bitstream,
    tiles: Vec<TileAv1>,
    next_tile: u32,
}

/// AV1's DXVA codec.
pub struct Av1 {
    seq: Option<Sequence>,
    format: Option<StreamFormat>,
    surfaces: Surfaces,
    /// Surfaces taken and not yet freed.
    held: Vec<u8>,
    slots: [RefSlot; NUM_REF_FRAMES],
    current_frame_id: u32,
    need_key: bool,
    building: Option<Building>,
    feedback: u32,
}

/// The DXVA profiles and surface formats for a sequence.
fn profiles(seq: &Sequence) -> (Vec<u128>, Vec<u32>) {
    use profile::{AV1_12BIT_PROFILE2 as P2_12, AV1_12BIT_PROFILE2_420 as P2_12_420, AV1_PROFILE0 as P0};
    use profile::{AV1_PROFILE1 as P1, AV1_PROFILE2 as P2};
    let main = if seq.profile == 0 { vec![P0, P2, P2_12] } else { vec![P2, P2_12] };
    match (seq.bit_depth, seq.subsampling_x, seq.subsampling_y) {
        (8, true, true) => (main, vec![dxgi::NV12]),
        (10, true, true) => (main, vec![dxgi::P010]),
        (_, true, true) => (vec![P2_12_420, P2_12], vec![dxgi::P016]),
        (8, true, false) => (vec![P2, P2_12], vec![dxgi::YUY2, dxgi::Y210]),
        (10, true, false) => (vec![P2, P2_12], vec![dxgi::Y210]),
        (_, true, false) => (vec![P2_12], vec![dxgi::Y216]),
        (8, ..) => (if seq.profile == 1 { vec![P1] } else { vec![P2, P2_12] }, vec![dxgi::AYUV, dxgi::Y410]),
        (10, ..) => (if seq.profile == 1 { vec![P1] } else { vec![P2, P2_12] }, vec![dxgi::Y410]),
        _ => (vec![P2_12], vec![dxgi::Y416]),
    }
}

fn stream_format(seq: &Sequence) -> StreamFormat {
    let (profiles, formats) = profiles(seq);
    StreamFormat {
        profiles,
        formats,
        bitstream_raw: 1,
        width: align(seq.max_width, 64),
        height: align(seq.max_height, 64),
        visible: Rect { x: 0, y: 0, width: seq.max_width, height: seq.max_height },
        surfaces: SURFACES,
        bit_depth: seq.bit_depth,
        chroma_shift: (seq.subsampling_x as u8, seq.subsampling_y as u8),
        colour: Colour {
            primaries: seq.color_primaries,
            transfer: seq.transfer_characteristics,
            matrix: seq.matrix_coefficients,
            full_range: seq.color_range,
        },
    }
}

impl Av1 {
    pub fn new(track: &Track) -> Result<Av1> {
        let mut a = Av1 {
            seq: None,
            format: None,
            surfaces: Surfaces::new(0),
            held: Vec::new(),
            slots: Default::default(),
            current_frame_id: 0,
            need_key: true,
            building: None,
            feedback: 0,
        };
        if let Some(c) = crate::headers::av1::parse_av1c(&track.config) {
            a.seq = obus(&c.config_obus)
                .into_iter()
                .find(|o| o.kind == obu::SEQUENCE_HEADER)
                .and_then(|o| parse_sequence(o.payload));
        }
        Ok(a)
    }

    /// Frees the surfaces no slot holds.
    fn release(&mut self) {
        let slots = &self.slots;
        let surfaces = &mut self.surfaces;
        self.held.retain(|&s| {
            let used = slots.iter().any(|slot| slot.surface == Some(s));
            if !used {
                surfaces.free(s);
            }
            used
        });
    }

    fn forget(&mut self) {
        self.slots = Default::default();
        self.building = None;
        self.release();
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

    /// Whether frames of this spatial layer are shown (only the operating point's highest).
    fn shown_layer(&self, spatial_id: u8) -> bool {
        let idc = self.seq.as_ref().map_or(0, |s| s.operating_point_idc());
        idc == 0 || (idc >> 8) >> (spatial_id + 1) == 0
    }

    fn obu(&mut self, o: Obu, steps: &mut Vec<Step>) -> Result<()> {
        // OBUs outside operating point 0 are dropped
        if let Some(seq) = &self.seq {
            let idc = seq.operating_point_idc();
            if o.kind != obu::SEQUENCE_HEADER && o.kind != obu::TEMPORAL_DELIMITER && idc != 0 && o.extension {
                let in_temporal = (idc >> o.temporal_id) & 1 != 0;
                let in_spatial = (idc >> (o.spatial_id + 8)) & 1 != 0;
                if !in_temporal || !in_spatial {
                    return Ok(());
                }
            }
        }
        match o.kind {
            obu::SEQUENCE_HEADER => {
                let seq = parse_sequence(o.payload)
                    .ok_or_else(|| Error::Invalid("AV1: a sequence header that can't be read".into()))?;
                if self.seq.as_ref().is_some_and(|s| !s.same_layout(&seq)) {
                    self.need_key = true;
                }
                self.seq = Some(seq);
            }
            obu::TEMPORAL_DELIMITER => self.building = None,
            // a copy of the frame header being decoded
            obu::REDUNDANT_FRAME_HEADER => {}
            obu::FRAME_HEADER | obu::FRAME => {
                if self.building.is_some() {
                    // a frame header while one is being decoded is its copy
                    if o.kind == obu::FRAME {
                        self.building = None;
                    } else {
                        return Ok(());
                    }
                }
                let Some(seq) = self.seq.clone() else { return Ok(()) };
                let header = Parser { seq: &seq, slots: &mut self.slots, current_frame_id: &mut self.current_frame_id }
                    .parse(o.payload, o.temporal_id, o.spatial_id);
                let Some(header) = header else {
                    self.need_key = true;
                    return Err(Error::Invalid("AV1: a frame header that can't be read".into()));
                };
                if header.show_existing_frame {
                    self.show_existing(&header, o.spatial_id, steps);
                    return Ok(());
                }
                self.building = Some(Building {
                    header,
                    spatial_id: o.spatial_id,
                    bitstream: Bitstream::default(),
                    tiles: Vec::new(),
                    next_tile: 0,
                });
                if o.kind == obu::FRAME {
                    let at = self.building.as_ref().map_or(0, |b| b.header.header_bits.div_ceil(8));
                    self.tile_group(o.payload.get(at..).unwrap_or_default(), steps)?;
                }
            }
            obu::TILE_GROUP => self.tile_group(o.payload, steps)?,
            _ => {} // metadata, padding, tile lists
        }
        Ok(())
    }

    fn tile_group(&mut self, data: &[u8], steps: &mut Vec<Step>) -> Result<()> {
        let Some(b) = self.building.as_mut() else { return Ok(()) };
        let Some((start, end, tiles)) = tile_group(data, &b.header) else {
            self.building = None;
            return Err(Error::Invalid("AV1: a tile group that can't be read".into()));
        };
        if start != b.next_tile {
            self.building = None;
            return Err(Error::Invalid("AV1: tile groups out of order".into()));
        }
        for Tile { number: n, offset: at, size } in tiles {
            let offset = b.bitstream.push_raw(&data[at..at + size]);
            b.tiles.push(TileAv1 {
                data_offset: offset,
                data_size: size as u32,
                row: (n / b.header.tile_cols) as u16,
                column: (n % b.header.tile_cols) as u16,
                reserved16_bits: 0,
                anchor_frame: 0xff,
                reserved8_bits: 0,
            });
        }
        b.next_tile = end + 1;
        if b.next_tile == b.header.num_tiles() {
            let b = self.building.take().expect("a frame being built");
            self.decode(b, steps)?;
        }
        Ok(())
    }

    /// `show_existing_frame`: the slot's picture again; a key frame also refreshes every slot.
    fn show_existing(&mut self, h: &FrameHeader, spatial_id: u8, steps: &mut Vec<Step>) {
        let slot = self.slots[h.frame_to_show_map_idx as usize].clone();
        let Some(surface) = slot.surface.filter(|_| slot.valid && !self.need_key) else { return };
        if self.shown_layer(spatial_id) {
            self.show(surface, slot.upscaled_width, slot.frame_height, steps);
        }
        if slot.frame_type == KEY_FRAME {
            for s in self.slots.iter_mut() {
                *s = slot.clone();
            }
            self.release();
        }
    }

    /// Marks the slots a frame that can't be decoded would have refreshed as unusable.
    fn drop_frame(&mut self, h: &FrameHeader) {
        for (i, s) in self.slots.iter_mut().enumerate() {
            if h.refresh_frame_flags & (1 << i) != 0 {
                *s = RefSlot::default();
            }
        }
        self.release();
    }

    fn decode(&mut self, b: Building, steps: &mut Vec<Step>) -> Result<()> {
        let h = &b.header;
        let Some(seq) = self.seq.clone() else { return Ok(()) };
        if self.need_key && h.frame_type != KEY_FRAME {
            self.drop_frame(h);
            return Ok(());
        }
        // the decoder: made again when the sequence's layout changes (at a key frame)
        let format = stream_format(&seq);
        let fits = self.format.as_ref().is_some_and(|f| {
            (&f.profiles, &f.formats, f.width, f.height)
                == (&format.profiles, &format.formats, format.width, format.height)
        });
        if !fits || self.surfaces.count() == 0 {
            if h.frame_type != KEY_FRAME {
                self.need_key = true;
                self.drop_frame(h);
                return Ok(());
            }
            self.forget();
            self.surfaces = Surfaces::new(format.surfaces);
            self.held.clear();
            steps.push(Step::Configure(format.clone()));
            self.format = Some(format);
        }
        if !h.is_intra()
            && h.ref_frame_idx
                .iter()
                .any(|&i| !self.slots[i as usize].valid || self.slots[i as usize].surface.is_none())
        {
            tracing::debug!("AV1: a frame whose references are missing, skipped");
            self.drop_frame(h);
            return Ok(());
        }
        if h.upscaled_width > seq.max_width || h.frame_height > seq.max_height {
            self.drop_frame(h);
            return Err(Error::Invalid("AV1: a frame larger than its sequence's maximum".into()));
        }
        if h.frame_type == KEY_FRAME {
            self.need_key = false;
        }

        let surface = self.surfaces.take().ok_or_else(|| Error::Invalid("AV1: every surface is in use".into()))?;
        self.held.push(surface);
        self.feedback = self.feedback.wrapping_add(1).max(1);
        let pp = self.pic_params(&seq, h, surface);
        let sb = if seq.use_128x128_superblock { 128 } else { 64 };
        let sbs = h.upscaled_width.div_ceil(sb) * h.frame_height.div_ceil(sb);
        steps.push(Step::Decode(DecodeJob {
            surface,
            buffers: vec![
                (BufferKind::PictureParameters, pp.bytes().to_vec()),
                (BufferKind::SliceControl, b.tiles.iter().flat_map(|t| t.bytes().to_vec()).collect()),
                (BufferKind::Bitstream, b.bitstream.finish()),
            ],
            mbs: sbs,
        }));

        // reference frame update process (§7.20)
        let saved = RefSlot {
            valid: true,
            surface: Some(surface),
            frame_id: h.current_frame_id,
            upscaled_width: h.upscaled_width,
            frame_height: h.frame_height,
            render_width: h.render_width,
            render_height: h.render_height,
            frame_type: h.frame_type,
            order_hint: h.order_hint,
            gm_params: h.gm_params,
            lf_ref_deltas: h.loop_filter_ref_deltas,
            lf_mode_deltas: h.loop_filter_mode_deltas,
            feature_enabled: h.feature_enabled,
            feature_data: h.feature_data,
            film_grain: h.film_grain.clone(),
        };
        for (i, s) in self.slots.iter_mut().enumerate() {
            if h.refresh_frame_flags & (1 << i) != 0 {
                *s = saved.clone();
            }
        }
        if h.show_frame && self.shown_layer(b.spatial_id) {
            self.show(surface, h.upscaled_width, h.frame_height, steps);
        }
        self.release();
        Ok(())
    }

    fn pic_params(&self, seq: &Sequence, h: &FrameHeader, surface: u8) -> PicParamsAv1 {
        let b = |v: bool| v as u32;
        let mut pp = PicParamsAv1::zeroed();
        pp.width = h.upscaled_width;
        pp.height = h.frame_height;
        pp.max_width = seq.max_width;
        pp.max_height = seq.max_height;
        pp.curr_pic_texture_index = surface;
        pp.superres_denom = h.superres_denom as u8;
        pp.bitdepth = seq.bit_depth;
        pp.seq_profile = seq.profile;

        // tiles, in superblocks
        let sb_shift = if seq.use_128x128_superblock { 5 } else { 4 };
        let to_sb = |mi: u32| (mi + (1 << sb_shift) - 1) >> sb_shift;
        pp.tile_cols = h.tile_cols as u8;
        pp.tile_rows = h.tile_rows as u8;
        pp.tile_context_update_id = h.context_update_tile_id as u16;
        for (i, w) in h.mi_col_starts.windows(2).take(64).enumerate() {
            pp.tile_widths[i] = (to_sb(w[1]) - (w[0] >> sb_shift)) as u16;
        }
        for (i, w) in h.mi_row_starts.windows(2).take(64).enumerate() {
            pp.tile_heights[i] = (to_sb(w[1]) - (w[0] >> sb_shift)) as u16;
        }

        pp.coding_param_tool_flags = pack_bits(&[
            (b(seq.use_128x128_superblock), 1),
            (b(seq.enable_intra_edge_filter), 1),
            (b(seq.enable_interintra_compound), 1),
            (b(seq.enable_masked_compound), 1),
            (b(h.allow_warped_motion), 1),
            (b(seq.enable_dual_filter), 1),
            (b(seq.enable_jnt_comp), 1),
            (b(h.allow_screen_content_tools), 1),
            (b(h.force_integer_mv), 1),
            (b(seq.enable_cdef), 1),
            (b(seq.enable_restoration), 1),
            (b(seq.film_grain_params_present), 1),
            (b(h.allow_intrabc), 1),
            (b(h.allow_high_precision_mv), 1),
            (b(h.is_motion_mode_switchable), 1),
            (b(seq.enable_filter_intra), 1),
            (b(h.disable_frame_end_update_cdf), 1),
            (b(h.disable_cdf_update), 1),
            (b(h.reference_select), 1),
            (b(h.skip_mode_present), 1),
            (b(h.reduced_tx_set), 1),
            (b(h.use_superres), 1),
            (h.tx_mode as u32, 2),
            (b(h.use_ref_frame_mvs), 1),
            (b(seq.enable_ref_frame_mvs), 1),
            // the GPU keeps this frame's state with its surface for later frames
            (1, 1),
        ]);
        pp.format_and_picture_info_flags = pack_bits(&[
            (h.frame_type as u32, 2),
            (b(h.show_frame), 1),
            (b(h.showable_frame), 1),
            (b(seq.subsampling_x), 1),
            (b(seq.subsampling_y), 1),
            (b(seq.mono_chrome), 1),
        ]) as u8;
        pp.primary_ref_frame = h.primary_ref_frame;
        pp.order_hint = h.order_hint as u8;
        pp.order_hint_bits = seq.order_hint_bits as u8;

        for i in 0..REFS_PER_FRAME {
            let mut e = PicEntryAv1 {
                width: 0,
                height: 0,
                wmmat: GM_IDENTITY,
                global_motion_flags: 0,
                index: 0xff,
                reserved16_bits: 0,
            };
            if !h.is_intra() {
                let slot = &self.slots[h.ref_frame_idx[i] as usize];
                e.width = slot.upscaled_width;
                e.height = slot.frame_height;
                e.wmmat = h.gm_params[1 + i];
                e.global_motion_flags = pack_bits(&[(0, 1), (h.gm_type[1 + i] as u32, 2)]) as u8;
                e.index = h.ref_frame_idx[i];
            }
            pp.frame_refs[i] = e;
        }
        for (i, s) in self.slots.iter().enumerate() {
            pp.ref_frame_map_texture_index[i] = s.surface.filter(|_| s.valid).unwrap_or(0xff);
        }

        pp.lf_filter_level = [h.loop_filter_level[0], h.loop_filter_level[1]];
        pp.lf_filter_level_u = h.loop_filter_level[2];
        pp.lf_filter_level_v = h.loop_filter_level[3];
        pp.lf_sharpness_level = h.loop_filter_sharpness;
        pp.lf_control_flags = pack_bits(&[
            (b(h.loop_filter_delta_enabled), 1),
            (b(h.loop_filter_delta_update), 1),
            (b(h.delta_lf_multi), 1),
            (b(h.delta_lf_present), 1),
        ]) as u8;
        pp.lf_ref_deltas = h.loop_filter_ref_deltas;
        pp.lf_mode_deltas = h.loop_filter_mode_deltas;
        pp.lf_delta_lf_res = h.delta_lf_res;
        pp.lf_frame_restoration_type = h.frame_restoration_type;
        pp.lf_log2_restoration_unit_size = h.log2_restoration_size.map(|v| v as u16);

        pp.q_control_flags = pack_bits(&[(b(h.delta_q_present), 1), (h.delta_q_res as u32, 2)]) as u8;
        pp.q_base_qindex = h.base_q_idx;
        pp.q_y_dc_delta_q = h.delta_q_y_dc;
        pp.q_u_dc_delta_q = h.delta_q_u_dc;
        pp.q_v_dc_delta_q = h.delta_q_v_dc;
        pp.q_u_ac_delta_q = h.delta_q_u_ac;
        pp.q_v_ac_delta_q = h.delta_q_v_ac;
        (pp.q_qm_y, pp.q_qm_u, pp.q_qm_v) = if h.using_qmatrix { (h.qm_y, h.qm_u, h.qm_v) } else { (0xff, 0xff, 0xff) };

        pp.cdef_control_flags = pack_bits(&[(h.cdef_damping_minus_3 as u32, 2), (h.cdef_bits as u32, 2)]) as u8;
        for i in 0..8 {
            pp.cdef_y_strengths[i] = h.cdef_y_pri[i] | (h.cdef_y_sec[i] << 6);
            pp.cdef_uv_strengths[i] = h.cdef_uv_pri[i] | (h.cdef_uv_sec[i] << 6);
        }
        pp.interp_filter = h.interpolation_filter;

        pp.seg_control_flags = pack_bits(&[
            (b(h.segmentation_enabled), 1),
            (b(h.segmentation_update_map), 1),
            (b(h.segmentation_update_data), 1),
            (b(h.segmentation_temporal_update), 1),
        ]) as u8;
        for i in 0..8 {
            pp.seg_feature_mask[i] =
                h.feature_enabled[i].iter().enumerate().fold(0, |acc, (j, &e)| acc | ((e as u8) << j));
        }
        pp.seg_feature_data = h.feature_data;

        let g = &h.film_grain;
        if seq.film_grain_params_present && g.apply_grain {
            pp.fg_control_flags = pack_bits(&[
                (1, 1),
                (g.grain_scaling_minus_8 as u32, 2),
                (b(g.chroma_scaling_from_luma), 1),
                (g.ar_coeff_lag as u32, 2),
                (g.ar_coeff_shift_minus_6 as u32, 2),
                (g.grain_scale_shift as u32, 2),
                (b(g.overlap_flag), 1),
                (b(g.clip_to_restricted_range), 1),
                (b(seq.matrix_coefficients == 0), 1),
            ]) as u16;
            pp.fg_grain_seed = g.grain_seed;
            pp.fg_scaling_points_y = g.point_y;
            pp.fg_num_y_points = g.num_y_points;
            pp.fg_scaling_points_cb = g.point_cb;
            pp.fg_num_cb_points = g.num_cb_points;
            pp.fg_scaling_points_cr = g.point_cr;
            pp.fg_num_cr_points = g.num_cr_points;
            pp.fg_ar_coeffs_y = g.ar_coeffs_y;
            pp.fg_ar_coeffs_cb = g.ar_coeffs_cb;
            pp.fg_ar_coeffs_cr = g.ar_coeffs_cr;
            pp.fg_cb_mult = g.cb_mult;
            pp.fg_cb_luma_mult = g.cb_luma_mult;
            pp.fg_cr_mult = g.cr_mult;
            pp.fg_cr_luma_mult = g.cr_luma_mult;
            pp.fg_cb_offset = g.cb_offset as i16;
            pp.fg_cr_offset = g.cr_offset as i16;
        }
        pp.status_report_feedback_number = self.feedback;
        pp
    }
}

impl Codec for Av1 {
    fn name(&self) -> &'static str {
        "AV1"
    }

    fn send(&mut self, packet: &Packet, steps: &mut Vec<Step>) -> Result<()> {
        let start = steps.len();
        for o in obus(&packet.data) {
            if let Err(e) = self.obu(o, steps) {
                tracing::debug!("AV1: {e}");
            }
        }
        // a temporal unit ends with its last frame's last tile group
        self.building = None;
        time_shown(&mut steps[start..], packet.pts, packet.duration);
        Ok(())
    }

    fn flush(&mut self, _steps: &mut Vec<Step>) {
        // every frame is shown when it's decoded or with show_existing_frame: nothing waits
        self.building = None;
    }

    fn initial_format(&self) -> Option<StreamFormat> {
        self.seq.as_ref().map(stream_format)
    }

    fn reset(&mut self) {
        self.forget();
        self.need_key = true;
    }
}
