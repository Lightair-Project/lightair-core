//! H.264 for DXVA decoding (off-host VLD, short slice controls), from ITU-T H.264 and Microsoft's
//! "DirectX Video Acceleration Specification for H.264/AVC Decoding".
//!
//! Lightair parses the sequence and picture parameter sets and each slice header up to the
//! reference marking, derives picture order counts (types 0, 1 and 2), fills gaps in
//! `frame_num`, keeps the decoded picture buffer (frame stores holding frames or field pairs,
//! sliding window and adaptive marking with every memory management operation), and outputs
//! pictures by the buffer's bumping process: in order of picture order count, as soon as more
//! are waiting than the stream allows to be reordered. Frames, MBAFF frames and field pictures
//! are handled; flexible macroblock ordering (several slice groups) is refused, as DXVA's
//! H.264 profile doesn't take it.

use std::collections::HashMap;

use super::nal::{self, Framing};
use super::structs::{H264PicFlags, NO_PIC, PicParamsH264, Pod, QmatrixH264, SliceShort, pic_entry};
use super::{Bitstream, BufferKind, Codec, DecodeJob, Rect, Shown, Step, StreamFormat, Surfaces, dxgi, profile};
use crate::headers::bits::BitReader;
use crate::packet::{Colour, Packet, Track};
use crate::{Error, Result};

// ------------------------------------------------------------------------------- parameters

/// A scaling list as a parameter set states it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListState {
    NotPresent,
    /// `useDefaultScalingMatrixFlag`.
    Default,
    /// The list in zig-zag order (16 or 64 entries).
    Explicit(Vec<u8>),
}

/// A sequence parameter set: what DXVA and the picture management need.
#[derive(Debug, Clone, PartialEq)]
pub struct Sps {
    pub profile_idc: u8,
    pub constraint_flags: u8,
    pub level_idc: u8,
    pub id: u32,
    pub chroma_format_idc: u8,
    pub separate_colour_plane: bool,
    pub bit_depth_luma: u8,
    pub bit_depth_chroma: u8,
    pub qpprime_y_zero_transform_bypass: bool,
    /// `None` when `seq_scaling_matrix_present_flag` is 0.
    pub scaling: Option<Vec<ListState>>,
    pub log2_max_frame_num: u8,
    pub poc_type: u8,
    pub log2_max_poc_lsb: u8,
    pub delta_pic_order_always_zero: bool,
    pub offset_for_non_ref_pic: i32,
    pub offset_for_top_to_bottom_field: i32,
    pub offset_for_ref_frame: Vec<i32>,
    pub max_num_ref_frames: u32,
    pub gaps_in_frame_num_allowed: bool,
    pub pic_width_in_mbs: u32,
    pub pic_height_in_map_units: u32,
    pub frame_mbs_only: bool,
    pub mb_adaptive_frame_field: bool,
    pub direct_8x8_inference: bool,
    /// Cropped picture: left, right, top, bottom offsets in samples.
    pub crop: (u32, u32, u32, u32),
    pub colour: Option<Colour>,
    pub full_range: Option<bool>,
    pub max_num_reorder_frames: Option<u32>,
    pub max_dec_frame_buffering: Option<u32>,
}

impl Sps {
    pub fn frame_height_in_mbs(&self) -> u32 {
        (2 - self.frame_mbs_only as u32) * self.pic_height_in_map_units
    }

    pub fn chroma_array_type(&self) -> u8 {
        if self.separate_colour_plane { 0 } else { self.chroma_format_idc }
    }

    /// Coded size in samples.
    pub fn coded_size(&self) -> (u32, u32) {
        (self.pic_width_in_mbs * 16, self.frame_height_in_mbs() * 16)
    }

    /// The shown part of the coded picture.
    pub fn visible(&self) -> Rect {
        let (w, h) = self.coded_size();
        let (l, r, t, b) = self.crop;
        Rect { x: l, y: t, width: w.saturating_sub(l + r).max(1), height: h.saturating_sub(t + b).max(1) }
    }

    /// The decoded picture buffer's size in frames (`max_dec_frame_buffering`, or the level's
    /// MaxDpbFrames).
    pub fn dpb_frames(&self) -> u32 {
        let level_mbs = match self.level_idc {
            9 | 10 => 396,
            11 if self.constraint_flags & 0x10 != 0 && self.profile_idc == 66 => 396,
            11 => 900,
            12 | 13 | 20 => 2376,
            21 => 4752,
            22 | 30 => 8100,
            31 => 18000,
            32 => 20480,
            40 | 41 => 32768,
            42 => 34816,
            50 => 110400,
            51 | 52 => 184320,
            _ => 696320,
        };
        let frame_mbs = (self.pic_width_in_mbs * self.frame_height_in_mbs()).max(1);
        let level = (level_mbs / frame_mbs).clamp(1, 16);
        self.max_dec_frame_buffering.unwrap_or(level).max(self.max_num_ref_frames).clamp(1, 16)
    }

    /// Frames that may wait before being output.
    pub fn reorder_frames(&self) -> u32 {
        self.max_num_reorder_frames.unwrap_or_else(|| self.dpb_frames()).min(self.dpb_frames())
    }
}

fn scaling_list(r: &mut BitReader, size: usize) -> Option<ListState> {
    let mut list = vec![0u8; size];
    let mut last = 8i32;
    let mut next = 8i32;
    for (j, v) in list.iter_mut().enumerate() {
        if next != 0 {
            let delta = r.se()?;
            next = (last + delta + 256).rem_euclid(256);
            if j == 0 && next == 0 {
                return Some(ListState::Default);
            }
        }
        *v = if next == 0 { last as u8 } else { next as u8 };
        last = *v as i32;
    }
    Some(ListState::Explicit(list))
}

fn hrd(r: &mut BitReader) -> Option<()> {
    let count = r.ue()? + 1;
    r.skip(8)?;
    for _ in 0..count {
        r.ue()?;
        r.ue()?;
        r.skip(1)?;
    }
    r.skip(20)
}

/// Parses an SPS (`rbsp` without the NAL header byte).
pub fn parse_sps(rbsp: &[u8]) -> Option<Sps> {
    let mut r = BitReader::new(rbsp);
    let profile_idc = r.u8(8)?;
    let constraint_flags = r.u8(8)?;
    let level_idc = r.u8(8)?;
    let id = r.ue()?;
    if id > 31 {
        return None;
    }
    let (mut chroma_format_idc, mut separate_colour_plane, mut bit_depth_luma, mut bit_depth_chroma) = (1, false, 8, 8);
    let mut qpprime = false;
    let mut scaling = None;
    if matches!(profile_idc, 100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135) {
        chroma_format_idc = r.ue()?.min(3) as u8;
        if chroma_format_idc == 3 {
            separate_colour_plane = r.bit()?;
        }
        bit_depth_luma = 8 + r.ue()?.min(6) as u8;
        bit_depth_chroma = 8 + r.ue()?.min(6) as u8;
        qpprime = r.bit()?;
        if r.bit()? {
            let n = if chroma_format_idc != 3 { 8 } else { 12 };
            let mut lists = Vec::with_capacity(12);
            for i in 0..12 {
                lists.push(if i < n && r.bit()? {
                    scaling_list(&mut r, if i < 6 { 16 } else { 64 })?
                } else {
                    ListState::NotPresent
                });
            }
            scaling = Some(lists);
        }
    }
    let log2_max_frame_num = (r.ue()? + 4).min(16) as u8;
    let poc_type = r.ue()?.min(2) as u8;
    let mut sps = Sps {
        profile_idc,
        constraint_flags,
        level_idc,
        id,
        chroma_format_idc,
        separate_colour_plane,
        bit_depth_luma,
        bit_depth_chroma,
        qpprime_y_zero_transform_bypass: qpprime,
        scaling,
        log2_max_frame_num,
        poc_type,
        log2_max_poc_lsb: 4,
        delta_pic_order_always_zero: false,
        offset_for_non_ref_pic: 0,
        offset_for_top_to_bottom_field: 0,
        offset_for_ref_frame: Vec::new(),
        max_num_ref_frames: 0,
        gaps_in_frame_num_allowed: false,
        pic_width_in_mbs: 0,
        pic_height_in_map_units: 0,
        frame_mbs_only: true,
        mb_adaptive_frame_field: false,
        direct_8x8_inference: false,
        crop: (0, 0, 0, 0),
        colour: None,
        full_range: None,
        max_num_reorder_frames: None,
        max_dec_frame_buffering: None,
    };
    match poc_type {
        0 => sps.log2_max_poc_lsb = (r.ue()? + 4).min(16) as u8,
        1 => {
            sps.delta_pic_order_always_zero = r.bit()?;
            sps.offset_for_non_ref_pic = r.se()?;
            sps.offset_for_top_to_bottom_field = r.se()?;
            let n = r.ue()?;
            if n > 255 {
                return None;
            }
            for _ in 0..n {
                sps.offset_for_ref_frame.push(r.se()?);
            }
        }
        _ => {}
    }
    sps.max_num_ref_frames = r.ue()?.min(16);
    sps.gaps_in_frame_num_allowed = r.bit()?;
    sps.pic_width_in_mbs = r.ue()? + 1;
    sps.pic_height_in_map_units = r.ue()? + 1;
    if sps.pic_width_in_mbs > 1024 || sps.pic_height_in_map_units > 1024 {
        return None;
    }
    sps.frame_mbs_only = r.bit()?;
    if !sps.frame_mbs_only {
        sps.mb_adaptive_frame_field = r.bit()?;
    }
    sps.direct_8x8_inference = r.bit()?;
    if r.bit()? {
        let (cx, cy) = match sps.chroma_array_type() {
            1 => (2, 2),
            2 => (2, 1),
            _ => (1, 1),
        };
        let cy = cy * (2 - sps.frame_mbs_only as u32);
        let (l, rr, t, b) = (r.ue()?, r.ue()?, r.ue()?, r.ue()?);
        sps.crop = (l * cx, rr * cx, t * cy, b * cy);
    }
    if r.bit()? {
        vui(&mut r, &mut sps);
    }
    Some(sps)
}

/// The VUI: colour and the reorder limits. A VUI cut short leaves what was read.
fn vui(r: &mut BitReader, sps: &mut Sps) -> Option<()> {
    if r.bit()? && r.u8(8)? == 255 {
        r.skip(32)?;
    }
    if r.bit()? {
        r.skip(1)?;
    }
    if r.bit()? {
        r.skip(3)?;
        let full = r.bit()?;
        sps.full_range = Some(full);
        if r.bit()? {
            let (p, t, m) = (r.u8(8)?, r.u8(8)?, r.u8(8)?);
            sps.colour = Some(Colour { primaries: p, transfer: t, matrix: m, full_range: full });
        }
    }
    if r.bit()? {
        r.ue()?;
        r.ue()?;
    }
    if r.bit()? {
        r.skip(65)?;
    }
    let nal_hrd = r.bit()?;
    if nal_hrd {
        hrd(r)?;
    }
    let vcl_hrd = r.bit()?;
    if vcl_hrd {
        hrd(r)?;
    }
    if nal_hrd || vcl_hrd {
        r.skip(1)?;
    }
    r.skip(1)?;
    if r.bit()? {
        r.skip(1)?;
        for _ in 0..4 {
            r.ue()?;
        }
        sps.max_num_reorder_frames = Some(r.ue()?.min(16));
        sps.max_dec_frame_buffering = Some(r.ue()?.min(16));
    }
    Some(())
}

/// A picture parameter set.
#[derive(Debug, Clone, PartialEq)]
pub struct Pps {
    pub id: u32,
    pub sps_id: u32,
    pub entropy_coding_mode: bool,
    pub bottom_field_pic_order_in_frame_present: bool,
    pub num_slice_groups: u32,
    pub slice_group_map_type: u32,
    pub num_ref_idx_l0_default_active: u32,
    pub num_ref_idx_l1_default_active: u32,
    pub weighted_pred: bool,
    pub weighted_bipred_idc: u8,
    pub pic_init_qp_minus26: i32,
    pub pic_init_qs_minus26: i32,
    pub chroma_qp_index_offset: i32,
    pub deblocking_filter_control_present: bool,
    pub constrained_intra_pred: bool,
    pub redundant_pic_cnt_present: bool,
    pub transform_8x8_mode: bool,
    /// `None` when `pic_scaling_matrix_present_flag` is 0.
    pub scaling: Option<Vec<ListState>>,
    pub second_chroma_qp_index_offset: i32,
}

/// Parses a PPS; `chroma_format_idc` is its SPS's (it sets how many 8x8 lists there are).
pub fn parse_pps(rbsp: &[u8], chroma_format_idc: impl Fn(u32) -> u8) -> Option<Pps> {
    let mut r = BitReader::new(rbsp);
    let id = r.ue()?;
    let sps_id = r.ue()?;
    if id > 255 || sps_id > 31 {
        return None;
    }
    let entropy_coding_mode = r.bit()?;
    let bottom_field_pic_order_in_frame_present = r.bit()?;
    let num_slice_groups = r.ue()? + 1;
    let mut slice_group_map_type = 0;
    if num_slice_groups > 1 {
        slice_group_map_type = r.ue()?;
        match slice_group_map_type {
            0 => {
                for _ in 0..num_slice_groups {
                    r.ue()?;
                }
            }
            2 => {
                for _ in 1..num_slice_groups {
                    r.ue()?;
                    r.ue()?;
                }
            }
            3..=5 => {
                r.skip(1)?;
                r.ue()?;
            }
            6 => {
                let units = r.ue()? + 1;
                let bits = 32 - (num_slice_groups - 1).leading_zeros();
                r.skip((units * bits) as usize)?;
            }
            _ => {}
        }
    }
    let mut pps = Pps {
        id,
        sps_id,
        entropy_coding_mode,
        bottom_field_pic_order_in_frame_present,
        num_slice_groups,
        slice_group_map_type,
        num_ref_idx_l0_default_active: (r.ue()? + 1).min(32),
        num_ref_idx_l1_default_active: (r.ue()? + 1).min(32),
        weighted_pred: r.bit()?,
        weighted_bipred_idc: r.u8(2)?,
        pic_init_qp_minus26: r.se()?,
        pic_init_qs_minus26: r.se()?,
        chroma_qp_index_offset: r.se()?,
        deblocking_filter_control_present: r.bit()?,
        constrained_intra_pred: r.bit()?,
        redundant_pic_cnt_present: r.bit()?,
        transform_8x8_mode: false,
        scaling: None,
        second_chroma_qp_index_offset: 0,
    };
    pps.second_chroma_qp_index_offset = pps.chroma_qp_index_offset;
    if nal::more_rbsp_data(&r, rbsp) {
        pps.transform_8x8_mode = r.bit()?;
        if r.bit()? {
            let n8 = if pps.transform_8x8_mode { if chroma_format_idc(sps_id) == 3 { 6 } else { 2 } } else { 0 };
            let mut lists = Vec::with_capacity(12);
            for i in 0..12 {
                lists.push(if i < 6 + n8 && r.bit()? {
                    scaling_list(&mut r, if i < 6 { 16 } else { 64 })?
                } else {
                    ListState::NotPresent
                });
            }
            pps.scaling = Some(lists);
        }
        pps.second_chroma_qp_index_offset = r.se()?;
    }
    Some(pps)
}

const FLAT_16: [u8; 16] = [16; 16];
const FLAT_64: [u8; 64] = [16; 64];
const DEFAULT_4X4_INTRA: [u8; 16] = [6, 13, 13, 20, 20, 20, 28, 28, 28, 28, 32, 32, 32, 37, 37, 42];
const DEFAULT_4X4_INTER: [u8; 16] = [10, 14, 14, 20, 20, 20, 24, 24, 24, 24, 27, 27, 27, 30, 30, 34];
const DEFAULT_8X8_INTRA: [u8; 64] = [
    6, 10, 10, 13, 11, 13, 16, 16, 16, 16, 18, 18, 18, 18, 18, 23, 23, 23, 23, 23, 23, 25, 25, 25, 25, 25, 25, 25, 27,
    27, 27, 27, 27, 27, 27, 27, 29, 29, 29, 29, 29, 29, 29, 31, 31, 31, 31, 31, 31, 33, 33, 33, 33, 33, 36, 36, 36, 36,
    38, 38, 38, 40, 40, 42,
];
const DEFAULT_8X8_INTER: [u8; 64] = [
    9, 13, 13, 15, 13, 15, 17, 17, 17, 17, 19, 19, 19, 19, 19, 21, 21, 21, 21, 21, 21, 22, 22, 22, 22, 22, 22, 22, 24,
    24, 24, 24, 24, 24, 24, 24, 25, 25, 25, 25, 25, 25, 25, 27, 27, 27, 27, 27, 27, 28, 28, 28, 28, 28, 30, 30, 30, 30,
    32, 32, 32, 33, 33, 35,
];

fn default_list(i: usize) -> Vec<u8> {
    match i {
        0..=2 => DEFAULT_4X4_INTRA.to_vec(),
        3..=5 => DEFAULT_4X4_INTER.to_vec(),
        6 | 8 | 10 => DEFAULT_8X8_INTRA.to_vec(),
        _ => DEFAULT_8X8_INTER.to_vec(),
    }
}

/// Scaling lists as stated, with `fallback` for those not present.
fn resolve(states: &[ListState], fallback: impl Fn(usize, &[Vec<u8>]) -> Vec<u8>) -> Vec<Vec<u8>> {
    let mut out: Vec<Vec<u8>> = Vec::with_capacity(12);
    for (i, state) in states.iter().enumerate().take(12) {
        let list = match state {
            ListState::Explicit(l) => l.clone(),
            ListState::Default => default_list(i),
            ListState::NotPresent => fallback(i, &out),
        };
        out.push(list);
    }
    out
}

/// The scaling lists in use (6 of 16, 6 of 64, zig-zag order), from the SPS and PPS with the
/// fall-back rules of Table 7-2.
pub fn scaling_lists(sps: &Sps, pps: &Pps) -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
    let flat =
        || -> Vec<Vec<u8>> { (0..12).map(|i| if i < 6 { FLAT_16.to_vec() } else { FLAT_64.to_vec() }).collect() };
    // rule A: defaults for the first of each kind, the previous list for the others
    let rule_a = |i: usize, done: &[Vec<u8>]| -> Vec<u8> {
        match i {
            0 | 3 | 6 | 7 => default_list(i),
            1 | 2 | 4 | 5 => done[i - 1].clone(),
            _ => done[i - 2].clone(),
        }
    };
    let seq = match &sps.scaling {
        Some(states) => resolve(states, rule_a),
        None => flat(),
    };
    let lists = match &pps.scaling {
        None => seq,
        Some(states) if sps.scaling.is_none() => resolve(states, rule_a),
        Some(states) => {
            // rule B: the sequence's lists for the first of each kind
            let rule_b = |i: usize, done: &[Vec<u8>]| -> Vec<u8> {
                match i {
                    0 | 3 | 6 | 7 => seq[i].clone(),
                    1 | 2 | 4 | 5 => done[i - 1].clone(),
                    _ => done[i - 2].clone(),
                }
            };
            resolve(states, rule_b)
        }
    };
    let (four, eight) = lists.split_at(6);
    (four.to_vec(), eight.to_vec())
}

// ------------------------------------------------------------------------------ slice header

/// A memory management control operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mmco {
    ShortUnused { difference_of_pic_nums_minus1: u32 },
    LongUnused { long_term_pic_num: u32 },
    ShortToLong { difference_of_pic_nums_minus1: u32, long_term_frame_idx: u32 },
    MaxLongTermIdx { max_long_term_frame_idx_plus1: u32 },
    AllUnused,
    CurrentToLong { long_term_frame_idx: u32 },
}

/// A slice header, up to and including the reference marking.
#[derive(Debug, Clone, PartialEq)]
pub struct SliceHeader {
    pub nal_unit_type: u8,
    pub nal_ref_idc: u8,
    pub first_mb_in_slice: u32,
    /// 0 P, 1 B, 2 I, 3 SP, 4 SI.
    pub slice_type: u8,
    pub pps_id: u32,
    pub frame_num: u32,
    pub field_pic: bool,
    pub bottom_field: bool,
    pub idr_pic_id: u32,
    pub pic_order_cnt_lsb: u32,
    pub delta_pic_order_cnt_bottom: i32,
    pub delta_pic_order_cnt: [i32; 2],
    pub redundant_pic_cnt: u32,
    pub no_output_of_prior_pics: bool,
    pub long_term_reference: bool,
    /// `None` without adaptive marking (sliding window).
    pub mmco: Option<Vec<Mmco>>,
}

impl SliceHeader {
    pub fn idr(&self) -> bool {
        self.nal_unit_type == 5
    }

    pub fn is_intra(&self) -> bool {
        matches!(self.slice_type, 2 | 4)
    }

    pub fn has_mmco5(&self) -> bool {
        self.mmco.as_ref().is_some_and(|m| m.contains(&Mmco::AllUnused))
    }
}

fn skip_modification(r: &mut BitReader) -> Option<()> {
    if r.bit()? {
        for _ in 0..100 {
            match r.ue()? {
                0..=2 => {
                    r.ue()?;
                }
                3 => return Some(()),
                _ => return None,
            }
        }
        return None;
    }
    Some(())
}

/// Parses a slice header (`rbsp` without the NAL header byte).
pub fn parse_slice_header(
    rbsp: &[u8],
    nal_unit_type: u8,
    nal_ref_idc: u8,
    sps_of: &HashMap<u32, Sps>,
    pps_of: &HashMap<u32, Pps>,
) -> Option<SliceHeader> {
    let mut r = BitReader::new(rbsp);
    let first_mb_in_slice = r.ue()?;
    let slice_type = (r.ue()? % 5) as u8;
    let pps_id = r.ue()?;
    let pps = pps_of.get(&pps_id)?;
    let sps = sps_of.get(&pps.sps_id)?;
    if sps.separate_colour_plane {
        r.skip(2)?;
    }
    let frame_num = r.u32(sps.log2_max_frame_num as u32)?;
    let (mut field_pic, mut bottom_field) = (false, false);
    if !sps.frame_mbs_only {
        field_pic = r.bit()?;
        if field_pic {
            bottom_field = r.bit()?;
        }
    }
    let idr = nal_unit_type == 5;
    let idr_pic_id = if idr { r.ue()? } else { 0 };
    let (mut lsb, mut delta_bottom, mut delta) = (0, 0, [0, 0]);
    if sps.poc_type == 0 {
        lsb = r.u32(sps.log2_max_poc_lsb as u32)?;
        if pps.bottom_field_pic_order_in_frame_present && !field_pic {
            delta_bottom = r.se()?;
        }
    }
    if sps.poc_type == 1 && !sps.delta_pic_order_always_zero {
        delta[0] = r.se()?;
        if pps.bottom_field_pic_order_in_frame_present && !field_pic {
            delta[1] = r.se()?;
        }
    }
    let redundant_pic_cnt = if pps.redundant_pic_cnt_present { r.ue()? } else { 0 };
    let b = slice_type == 1;
    let p = matches!(slice_type, 0 | 3);
    if b {
        r.skip(1)?;
    }
    let field_factor = if field_pic { 2 } else { 1 };
    let (mut l0, mut l1) =
        (pps.num_ref_idx_l0_default_active * field_factor, pps.num_ref_idx_l1_default_active * field_factor);
    if p || b {
        if r.bit()? {
            l0 = r.ue()? + 1;
            if b {
                l1 = r.ue()? + 1;
            }
        }
        if l0 > 32 || l1 > 32 {
            return None;
        }
    }
    if !matches!(slice_type, 2 | 4) {
        skip_modification(&mut r)?;
        if b {
            skip_modification(&mut r)?;
        }
    }
    if (pps.weighted_pred && p) || (pps.weighted_bipred_idc == 1 && b) {
        let chroma = sps.chroma_array_type() != 0;
        r.ue()?;
        if chroma {
            r.ue()?;
        }
        for (list, count) in [(0, l0), (1, l1)] {
            if list == 1 && !b {
                break;
            }
            for _ in 0..count {
                if r.bit()? {
                    r.se()?;
                    r.se()?;
                }
                if chroma && r.bit()? {
                    for _ in 0..4 {
                        r.se()?;
                    }
                }
            }
        }
    }
    let (mut no_output_of_prior_pics, mut long_term_reference, mut mmco) = (false, false, None);
    if nal_ref_idc != 0 {
        if idr {
            no_output_of_prior_pics = r.bit()?;
            long_term_reference = r.bit()?;
        } else if r.bit()? {
            let mut ops = Vec::new();
            loop {
                let op = match r.ue()? {
                    0 => break,
                    1 => Mmco::ShortUnused { difference_of_pic_nums_minus1: r.ue()? },
                    2 => Mmco::LongUnused { long_term_pic_num: r.ue()? },
                    3 => Mmco::ShortToLong { difference_of_pic_nums_minus1: r.ue()?, long_term_frame_idx: r.ue()? },
                    4 => Mmco::MaxLongTermIdx { max_long_term_frame_idx_plus1: r.ue()? },
                    5 => Mmco::AllUnused,
                    6 => Mmco::CurrentToLong { long_term_frame_idx: r.ue()? },
                    _ => return None,
                };
                ops.push(op);
                if ops.len() > 66 {
                    return None;
                }
            }
            mmco = Some(ops);
        }
    }
    Some(SliceHeader {
        nal_unit_type,
        nal_ref_idc,
        first_mb_in_slice,
        slice_type,
        pps_id,
        frame_num,
        field_pic,
        bottom_field,
        idr_pic_id,
        pic_order_cnt_lsb: lsb,
        delta_pic_order_cnt_bottom: delta_bottom,
        delta_pic_order_cnt: delta,
        redundant_pic_cnt,
        no_output_of_prior_pics,
        long_term_reference,
        mmco,
    })
}

/// Whether `b` starts a new primary coded picture after `a` (H.264 7.4.1.2.4).
pub fn new_picture(a: &SliceHeader, b: &SliceHeader, poc_type: u8) -> bool {
    a.frame_num != b.frame_num
        || a.pps_id != b.pps_id
        || a.field_pic != b.field_pic
        || (a.field_pic && a.bottom_field != b.bottom_field)
        || ((a.nal_ref_idc == 0) != (b.nal_ref_idc == 0))
        || (poc_type == 0
            && (a.pic_order_cnt_lsb != b.pic_order_cnt_lsb
                || a.delta_pic_order_cnt_bottom != b.delta_pic_order_cnt_bottom))
        || (poc_type == 1 && a.delta_pic_order_cnt != b.delta_pic_order_cnt)
        || a.idr() != b.idr()
        || (a.idr() && b.idr() && a.idr_pic_id != b.idr_pic_id)
}

// ------------------------------------------------------------------------ picture management

/// How a field or frame is marked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mark {
    Unused,
    Short,
    Long,
}

/// One frame store of the decoded picture buffer: a frame, a field pair or a single field.
#[derive(Debug, Clone)]
pub struct FrameStore {
    /// `None` for a frame inferred for a gap in `frame_num` ("non-existing").
    pub surface: Option<u8>,
    pub frame_num: u32,
    pub frame_num_wrap: i32,
    pub long_term_frame_idx: u32,
    /// Top and bottom field marking.
    pub mark: [Mark; 2],
    /// Which fields are decoded.
    pub has: [bool; 2],
    pub poc: [i32; 2],
    pub output_needed: bool,
    /// A field still waiting for its pair.
    pub open_field: bool,
    pub pts: i64,
    pub duration: i64,
    /// Decoding this picture failed or it predicts from what wasn't decoded: not shown.
    pub broken: bool,
}

impl FrameStore {
    pub fn is_ref(&self) -> bool {
        self.mark.iter().any(|m| *m != Mark::Unused)
    }

    fn any(&self, m: Mark) -> bool {
        self.mark.contains(&m)
    }

    /// The frame's (or single field's) order count.
    pub fn frame_poc(&self) -> i32 {
        match self.has {
            [true, true] => self.poc[0].min(self.poc[1]),
            [false, true] => self.poc[1],
            _ => self.poc[0],
        }
    }
}

/// The structure of the picture being decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Structure {
    Frame,
    Top,
    Bottom,
}

impl Structure {
    fn parity(self) -> usize {
        if self == Structure::Bottom { 1 } else { 0 }
    }
}

/// What picture order counts need from earlier pictures.
#[derive(Debug, Clone, Default)]
struct PocState {
    prev_msb: i32,
    prev_lsb: i32,
    prev_frame_num_offset: i32,
    prev_frame_num: u32,
    prev_had_mmco5: bool,
}

/// A picture being collected from its slices.
struct Building {
    header: SliceHeader,
    bitstream: Bitstream,
    slices: Vec<SliceShort>,
    all_intra: bool,
    pts: i64,
    duration: i64,
}

/// H.264's DXVA codec.
pub struct H264 {
    framing: Framing,
    sps: HashMap<u32, Sps>,
    pps: HashMap<u32, Pps>,
    track_colour: Colour,
    format: Option<StreamFormat>,
    surfaces: Surfaces,
    dpb: Vec<FrameStore>,
    dpb_size: usize,
    reorder: usize,
    poc: PocState,
    /// `PicOrderCntMsb` and `FrameNumOffset` of the picture being decoded.
    last_msb: i32,
    last_frame_num_offset: i32,
    prev_ref_frame_num: u32,
    max_long_term_frame_idx: Option<u32>,
    /// Decoding waits for an IDR or a sync sample.
    need_sync: bool,
    /// After starting at a non-IDR picture: pictures shown before it (leading pictures that may
    /// predict from what came before) are dropped.
    start_poc: Option<i32>,
    feedback: u32,
    building: Option<Building>,
}

impl H264 {
    pub fn new(track: &Track) -> Result<H264> {
        let mut h = H264 {
            framing: Framing::AnnexB,
            sps: HashMap::new(),
            pps: HashMap::new(),
            track_colour: track.video.as_ref().map(|v| v.colour).unwrap_or_default(),
            format: None,
            surfaces: Surfaces::new(0),
            dpb: Vec::new(),
            dpb_size: 1,
            reorder: 0,
            poc: PocState::default(),
            last_msb: 0,
            last_frame_num_offset: 0,
            prev_ref_frame_num: 0,
            max_long_term_frame_idx: None,
            need_sync: true,
            start_poc: None,
            feedback: 0,
            building: None,
        };
        if !track.config.is_empty() {
            let c = crate::headers::h264::parse_avcc(&track.config)
                .ok_or_else(|| Error::Invalid("an H.264 track with a damaged avcC".into()))?;
            h.framing = Framing::Length(c.nal_length_size);
            for s in &c.sps {
                h.parameter_set(s);
            }
            for p in &c.pps {
                h.parameter_set(p);
            }
            for sps in h.sps.values() {
                supported(sps)?;
            }
        }
        Ok(h)
    }

    fn parameter_set(&mut self, unit: &[u8]) {
        let Some(&head) = unit.first() else { return };
        match head & 0x1f {
            7 => {
                if let Some(s) = parse_sps(&nal::rbsp(unit, 1, None)) {
                    self.sps.insert(s.id, s);
                }
            }
            8 => {
                let sps = &self.sps;
                if let Some(p) =
                    parse_pps(&nal::rbsp(unit, 1, None), |id| sps.get(&id).map_or(1, |s| s.chroma_format_idc))
                {
                    self.pps.insert(p.id, p);
                }
            }
            _ => {}
        }
    }

    /// Finishes the picture being collected: decodes it.
    fn finish(&mut self, steps: &mut Vec<Step>) {
        let Some(b) = self.building.take() else { return };
        if let Err(e) = self.decode_picture(b, steps) {
            tracing::debug!("H.264 picture skipped: {e}");
        }
    }

    fn decode_picture(&mut self, b: Building, steps: &mut Vec<Step>) -> Result<()> {
        let h = &b.header;
        let pps = self.pps.get(&h.pps_id).cloned().ok_or_else(|| Error::Invalid("H.264: no PPS".into()))?;
        let sps = self.sps.get(&pps.sps_id).cloned().ok_or_else(|| Error::Invalid("H.264: no SPS".into()))?;
        if pps.num_slice_groups > 1 {
            return Err(Error::NoDecoder("H.264 with several slice groups".into()));
        }
        let max_frame_num = 1u32 << sps.log2_max_frame_num;
        let structure = match (h.field_pic, h.bottom_field) {
            (false, _) => Structure::Frame,
            (true, false) => Structure::Top,
            (true, true) => Structure::Bottom,
        };
        // the second field of a pair goes into its first field's store
        let second_of = self.dpb.iter().position(|s| {
            s.open_field
                && structure != Structure::Frame
                && !s.has[structure.parity()]
                && s.frame_num == h.frame_num
                && (s.is_ref() == (h.nal_ref_idc != 0))
        });
        if second_of.is_none() {
            for s in self.dpb.iter_mut() {
                s.open_field = false;
            }
        }

        // a new sequence: the decoder made again when its layout changes
        let format = stream_format(&sps, self.track_colour);
        if self.format.as_ref().is_none_or(|f| !same_layout(f, &format)) {
            if second_of.is_some() || (!h.idr() && !b.all_intra && self.format.is_some()) {
                return Err(Error::Invalid("H.264: a new SPS without an IDR".into()));
            }
            self.output_all(steps);
            self.dpb.clear();
            self.surfaces = Surfaces::new(format.surfaces);
            steps.push(Step::Configure(format.clone()));
            self.format = Some(format);
            if !h.idr() {
                self.need_sync = true;
            }
        }
        self.dpb_size = sps.dpb_frames() as usize;
        self.reorder = sps.reorder_frames() as usize;

        if self.need_sync && !h.idr() && second_of.is_none() {
            // starting at a recovery point: no gap before it
            self.prev_ref_frame_num = (h.frame_num + max_frame_num - 1) % max_frame_num;
            self.poc.prev_frame_num = self.prev_ref_frame_num;
        }
        if h.idr() && second_of.is_none() {
            self.prev_ref_frame_num = 0;
        }

        // gaps in frame_num
        if !h.idr()
            && second_of.is_none()
            && h.frame_num != self.prev_ref_frame_num
            && h.frame_num != (self.prev_ref_frame_num + 1) % max_frame_num
        {
            self.fill_gap(&sps, h.frame_num, steps);
        }

        let (top, bottom) = self.picture_order(&sps, h, structure);
        let this_poc = match structure {
            Structure::Frame => top.min(bottom),
            Structure::Top => top,
            Structure::Bottom => bottom,
        };
        if self.need_sync {
            self.start_poc = if h.idr() { None } else { Some(this_poc) };
            self.need_sync = false;
        }
        let leading = self.start_poc.is_some_and(|s| this_poc < s);

        // room in the buffer, then a surface
        let surface = match second_of {
            Some(i) => self.dpb[i].surface.ok_or_else(|| Error::Invalid("H.264: a field of a missing frame".into()))?,
            None => {
                if h.idr() || h.has_mmco5() {
                    // every earlier picture is shown before this one
                    self.output_all(steps);
                }
                if h.idr() {
                    for s in self.dpb.iter_mut() {
                        s.mark = [Mark::Unused; 2];
                    }
                    self.drop_unused();
                }
                self.drop_unused();
                self.surfaces.take().ok_or_else(|| Error::Invalid("H.264: every surface is in use".into()))?
            }
        };
        self.update_frame_num_wrap(h.frame_num, max_frame_num);

        // picture parameters
        self.feedback = self.feedback.wrapping_add(1).max(1);
        let pp = self.pic_params(&sps, &pps, &b, structure, surface, (top, bottom));
        let (four, eight) = scaling_lists(&sps, &pps);
        let mut qm = QmatrixH264::zeroed();
        for (dst, src) in qm.b_scaling_lists_4x4.iter_mut().zip(&four) {
            dst.copy_from_slice(src);
        }
        qm.b_scaling_lists_8x8[0].copy_from_slice(&eight[0]);
        qm.b_scaling_lists_8x8[1].copy_from_slice(&eight[1]);
        let slices: Vec<u8> = b.slices.iter().flat_map(|s| s.bytes().to_vec()).collect();
        if !leading {
            steps.push(Step::Decode(DecodeJob {
                surface,
                buffers: vec![
                    (BufferKind::PictureParameters, pp.bytes().to_vec()),
                    (BufferKind::InverseQuantization, qm.bytes().to_vec()),
                    (BufferKind::SliceControl, slices),
                    (BufferKind::Bitstream, b.bitstream.finish()),
                ],
                mbs: sps.pic_width_in_mbs * sps.frame_height_in_mbs() / if h.field_pic { 2 } else { 1 },
            }));
        }

        // reference marking, then storing
        let current = match second_of {
            Some(i) => i,
            None => {
                self.dpb.push(FrameStore {
                    surface: Some(surface),
                    frame_num: h.frame_num,
                    frame_num_wrap: h.frame_num as i32,
                    long_term_frame_idx: 0,
                    mark: [Mark::Unused; 2],
                    has: [false; 2],
                    poc: [0; 2],
                    output_needed: false,
                    open_field: false,
                    pts: b.pts,
                    duration: b.duration,
                    broken: leading,
                });
                self.dpb.len() - 1
            }
        };
        {
            let s = &mut self.dpb[current];
            match structure {
                Structure::Frame => {
                    s.has = [true, true];
                    s.poc = [top, bottom];
                }
                Structure::Top => {
                    s.has[0] = true;
                    s.poc[0] = top;
                }
                Structure::Bottom => {
                    s.has[1] = true;
                    s.poc[1] = bottom;
                }
            }
            s.open_field = structure != Structure::Frame && second_of.is_none();
            if second_of.is_some() && b.pts != s.pts {
                s.duration += b.duration;
            }
        }
        if h.nal_ref_idc != 0 {
            self.mark_references(&sps, h, structure, current, second_of.is_some());
        }
        let mmco5 = h.has_mmco5();
        if mmco5 {
            let s = &mut self.dpb[current];
            let temp = match structure {
                Structure::Frame => s.poc[0].min(s.poc[1]),
                Structure::Top => s.poc[0],
                Structure::Bottom => s.poc[1],
            };
            s.poc[0] -= temp;
            s.poc[1] -= temp;
            s.frame_num = 0;
        }

        // the order count state for the next picture
        if h.nal_ref_idc != 0 {
            if mmco5 {
                self.poc.prev_msb = 0;
                self.poc.prev_lsb = if structure == Structure::Bottom { 0 } else { self.dpb[current].poc[0] };
            } else {
                let lsb = h.pic_order_cnt_lsb as i32;
                self.poc.prev_lsb = lsb;
                self.poc.prev_msb = self.last_msb;
            }
            self.prev_ref_frame_num = if mmco5 { 0 } else { h.frame_num };
        }
        self.poc.prev_had_mmco5 = mmco5;
        self.poc.prev_frame_num = if mmco5 { 0 } else { h.frame_num };
        self.poc.prev_frame_num_offset = if mmco5 { 0 } else { self.last_frame_num_offset };

        // storing (C.4.5.1, C.4.5.2), then output beyond the reorder depth
        if second_of.is_none() {
            let mut cur = self.dpb.remove(current);
            cur.output_needed = !leading;
            self.drop_unused();
            let mut stored = false;
            loop {
                if self.dpb.len() < self.dpb_size {
                    self.dpb.push(cur.clone());
                    stored = true;
                    break;
                }
                let first_out = self.dpb.iter().filter(|s| s.output_needed).all(|s| cur.frame_poc() < s.frame_poc());
                if !cur.is_ref() && !cur.open_field && first_out {
                    // a non-reference picture shown before everything waiting: out at once
                    if let (Some(surface), true) = (cur.surface, cur.output_needed && !cur.broken) {
                        steps.push(Step::Show(Shown { surface, pts: cur.pts, duration: cur.duration }));
                    }
                    break;
                }
                if !self.output_one(steps, true) {
                    // only references left: kept anyway (there are spare surfaces)
                    self.dpb.push(cur.clone());
                    stored = true;
                    break;
                }
                self.drop_unused();
            }
            if !stored && let Some(i) = cur.surface {
                self.surfaces.free(i);
            }
        }
        self.bump(steps, false);
        self.drop_unused();
        Ok(())
    }

    fn update_frame_num_wrap(&mut self, frame_num: u32, max_frame_num: u32) {
        for s in self.dpb.iter_mut() {
            if s.any(Mark::Short) {
                s.frame_num_wrap = if s.frame_num > frame_num {
                    s.frame_num as i32 - max_frame_num as i32
                } else {
                    s.frame_num as i32
                };
            }
        }
    }

    /// Picture order counts (top, bottom) of the current picture (8.2.1); the field not coded
    /// gets the other's.
    fn picture_order(&mut self, sps: &Sps, h: &SliceHeader, structure: Structure) -> (i32, i32) {
        let max_frame_num = 1i32 << sps.log2_max_frame_num;
        let frame_num = h.frame_num as i32;
        match sps.poc_type {
            0 => {
                let max_lsb = 1i32 << sps.log2_max_poc_lsb;
                let (prev_msb, prev_lsb) = if h.idr() { (0, 0) } else { (self.poc.prev_msb, self.poc.prev_lsb) };
                let lsb = h.pic_order_cnt_lsb as i32;
                let msb = if lsb < prev_lsb && prev_lsb - lsb >= max_lsb / 2 {
                    prev_msb + max_lsb
                } else if lsb > prev_lsb && lsb - prev_lsb > max_lsb / 2 {
                    prev_msb - max_lsb
                } else {
                    prev_msb
                };
                self.last_msb = msb;
                match structure {
                    Structure::Frame => (msb + lsb, msb + lsb + h.delta_pic_order_cnt_bottom),
                    _ => (msb + lsb, msb + lsb),
                }
            }
            _ => {
                let prev_offset = if self.poc.prev_had_mmco5 { 0 } else { self.poc.prev_frame_num_offset };
                let offset = if h.idr() {
                    0
                } else if self.poc.prev_frame_num as i32 > frame_num {
                    prev_offset + max_frame_num
                } else {
                    prev_offset
                };
                self.last_frame_num_offset = offset;
                if sps.poc_type == 2 {
                    let t = if h.idr() {
                        0
                    } else if h.nal_ref_idc == 0 {
                        2 * (offset + frame_num) - 1
                    } else {
                        2 * (offset + frame_num)
                    };
                    return (t, t);
                }
                let n = sps.offset_for_ref_frame.len() as i32;
                let mut abs = if n != 0 { offset + frame_num } else { 0 };
                if h.nal_ref_idc == 0 && abs > 0 {
                    abs -= 1;
                }
                let mut expected = 0i32;
                if abs > 0 {
                    let per_cycle: i32 = sps.offset_for_ref_frame.iter().sum();
                    let cycle = (abs - 1) / n;
                    let in_cycle = (abs - 1) % n;
                    expected = cycle.wrapping_mul(per_cycle)
                        + sps.offset_for_ref_frame[..=in_cycle as usize].iter().sum::<i32>();
                }
                if h.nal_ref_idc == 0 {
                    expected += sps.offset_for_non_ref_pic;
                }
                match structure {
                    Structure::Frame => {
                        let top = expected + h.delta_pic_order_cnt[0];
                        (top, top + sps.offset_for_top_to_bottom_field + h.delta_pic_order_cnt[1])
                    }
                    Structure::Top => {
                        let t = expected + h.delta_pic_order_cnt[0];
                        (t, t)
                    }
                    Structure::Bottom => {
                        let b = expected + sps.offset_for_top_to_bottom_field + h.delta_pic_order_cnt[0];
                        (b, b)
                    }
                }
            }
        }
    }

    /// Frames for the missing `frame_num`s before `frame_num` (8.2.5.2): marked short-term by
    /// the sliding window, never shown.
    fn fill_gap(&mut self, sps: &Sps, frame_num: u32, steps: &mut Vec<Step>) {
        let max = 1u32 << sps.log2_max_frame_num;
        let mut missing = (frame_num + max - self.prev_ref_frame_num - 1) % max;
        let mut next = (self.prev_ref_frame_num + 1) % max;
        let limit = sps.max_num_ref_frames.max(1);
        if missing > limit {
            // only the last ones can still be referenced
            for s in self.dpb.iter_mut() {
                for m in s.mark.iter_mut() {
                    if *m == Mark::Short {
                        *m = Mark::Unused;
                    }
                }
            }
            next = (frame_num + max - limit) % max;
            missing = limit;
        }
        tracing::debug!(missing, "H.264: a gap in frame_num");
        for _ in 0..missing {
            self.update_frame_num_wrap(next, max);
            self.sliding_window(sps, None);
            self.make_room(steps);
            self.dpb.push(FrameStore {
                surface: None,
                frame_num: next,
                frame_num_wrap: next as i32,
                long_term_frame_idx: 0,
                mark: [Mark::Short; 2],
                has: [true, true],
                poc: [0, 0],
                output_needed: false,
                open_field: false,
                pts: 0,
                duration: 0,
                broken: true,
            });
            self.prev_ref_frame_num = next;
            self.poc.prev_frame_num = next;
            next = (next + 1) % max;
        }
    }

    /// The sliding window (8.2.5.3): the oldest short-term frame goes when the references are
    /// full. `current` is left out of the count.
    fn sliding_window(&mut self, sps: &Sps, current: Option<usize>) {
        let others = || self.dpb.iter().enumerate().filter(|(i, _)| Some(*i) != current);
        let short = others().filter(|(_, s)| s.any(Mark::Short)).count();
        let long = others().filter(|(_, s)| s.any(Mark::Long)).count();
        if short > 0 && short + long >= sps.max_num_ref_frames.max(1) as usize {
            let oldest = self
                .dpb
                .iter()
                .enumerate()
                .filter(|(i, s)| Some(*i) != current && s.any(Mark::Short))
                .min_by_key(|(_, s)| s.frame_num_wrap)
                .map(|(i, _)| i);
            if let Some(i) = oldest {
                for m in self.dpb[i].mark.iter_mut() {
                    if *m == Mark::Short {
                        *m = Mark::Unused;
                    }
                }
            }
        }
    }

    /// Reference marking after decoding the current picture (8.2.5).
    fn mark_references(&mut self, sps: &Sps, h: &SliceHeader, structure: Structure, current: usize, second: bool) {
        let field = structure != Structure::Frame;
        let parity = structure.parity();
        let set_current = |dpb: &mut Vec<FrameStore>, m: Mark| match structure {
            Structure::Frame => dpb[current].mark = [m, m],
            _ => dpb[current].mark[parity] = m,
        };
        if h.idr() {
            for (i, s) in self.dpb.iter_mut().enumerate() {
                if i != current {
                    s.mark = [Mark::Unused; 2];
                }
            }
            if h.long_term_reference {
                set_current(&mut self.dpb, Mark::Long);
                self.dpb[current].long_term_frame_idx = 0;
                self.max_long_term_frame_idx = Some(0);
            } else {
                set_current(&mut self.dpb, Mark::Short);
                self.max_long_term_frame_idx = None;
            }
            return;
        }
        let curr_pic_num = if field { 2 * h.frame_num as i32 + 1 } else { h.frame_num as i32 };
        // PicNum / LongTermPicNum of a field of store `s`, parity `p`
        let pic_num = |s: &FrameStore, p: usize| -> i32 {
            if !field {
                s.frame_num_wrap
            } else if p == parity {
                2 * s.frame_num_wrap + 1
            } else {
                2 * s.frame_num_wrap
            }
        };
        let long_pic_num = |s: &FrameStore, p: usize| -> i32 {
            let idx = s.long_term_frame_idx as i32;
            if !field {
                idx
            } else if p == parity {
                2 * idx + 1
            } else {
                2 * idx
            }
        };
        let mut current_long = false;
        match &h.mmco {
            None => {
                // the second field of a pair whose first field is short-term: no window
                let first_short = second && self.dpb[current].mark[1 - parity] == Mark::Short;
                if !first_short {
                    self.sliding_window(sps, Some(current));
                }
            }
            Some(ops) => {
                for op in ops {
                    match *op {
                        Mmco::ShortUnused { difference_of_pic_nums_minus1 } => {
                            let x = curr_pic_num - (difference_of_pic_nums_minus1 as i32 + 1);
                            for (i, s) in self.dpb.iter_mut().enumerate() {
                                if i == current && !field {
                                    continue;
                                }
                                for p in 0..2 {
                                    if s.mark[p] == Mark::Short
                                        && pic_num(s, p) == x
                                        && (field || s.mark == [Mark::Short; 2])
                                    {
                                        if field {
                                            s.mark[p] = Mark::Unused;
                                        } else {
                                            s.mark = [Mark::Unused; 2];
                                        }
                                    }
                                }
                            }
                        }
                        Mmco::LongUnused { long_term_pic_num } => {
                            for (i, s) in self.dpb.iter_mut().enumerate() {
                                if i == current && !field {
                                    continue;
                                }
                                for p in 0..2 {
                                    if s.mark[p] == Mark::Long && long_pic_num(s, p) == long_term_pic_num as i32 {
                                        if field {
                                            s.mark[p] = Mark::Unused;
                                        } else {
                                            s.mark = [Mark::Unused; 2];
                                        }
                                    }
                                }
                            }
                        }
                        Mmco::ShortToLong { difference_of_pic_nums_minus1, long_term_frame_idx } => {
                            let x = curr_pic_num - (difference_of_pic_nums_minus1 as i32 + 1);
                            let target = self.dpb.iter().enumerate().find_map(|(i, s)| {
                                (0..2).find(|&p| s.mark[p] == Mark::Short && pic_num(s, p) == x).map(|p| (i, p))
                            });
                            if let Some((ti, tp)) = target {
                                for (i, s) in self.dpb.iter_mut().enumerate() {
                                    if i != ti && s.any(Mark::Long) && s.long_term_frame_idx == long_term_frame_idx {
                                        for m in s.mark.iter_mut() {
                                            if *m == Mark::Long {
                                                *m = Mark::Unused;
                                            }
                                        }
                                    }
                                }
                                let s = &mut self.dpb[ti];
                                if s.any(Mark::Long) && s.long_term_frame_idx != long_term_frame_idx {
                                    for m in s.mark.iter_mut() {
                                        if *m == Mark::Long {
                                            *m = Mark::Unused;
                                        }
                                    }
                                }
                                s.long_term_frame_idx = long_term_frame_idx;
                                if field {
                                    s.mark[tp] = Mark::Long;
                                } else {
                                    s.mark = [Mark::Long; 2];
                                }
                            }
                        }
                        Mmco::MaxLongTermIdx { max_long_term_frame_idx_plus1 } => {
                            self.max_long_term_frame_idx = max_long_term_frame_idx_plus1.checked_sub(1);
                            for s in self.dpb.iter_mut() {
                                if s.any(Mark::Long)
                                    && self.max_long_term_frame_idx.is_none_or(|m| s.long_term_frame_idx > m)
                                {
                                    for m in s.mark.iter_mut() {
                                        if *m == Mark::Long {
                                            *m = Mark::Unused;
                                        }
                                    }
                                }
                            }
                        }
                        Mmco::AllUnused => {
                            for (i, s) in self.dpb.iter_mut().enumerate() {
                                if i != current {
                                    s.mark = [Mark::Unused; 2];
                                } else {
                                    s.mark[1 - parity] = if field { s.mark[1 - parity] } else { Mark::Unused };
                                }
                            }
                            self.max_long_term_frame_idx = None;
                        }
                        Mmco::CurrentToLong { long_term_frame_idx } => {
                            for (i, s) in self.dpb.iter_mut().enumerate() {
                                if i != current && s.any(Mark::Long) && s.long_term_frame_idx == long_term_frame_idx {
                                    for m in s.mark.iter_mut() {
                                        if *m == Mark::Long {
                                            *m = Mark::Unused;
                                        }
                                    }
                                }
                            }
                            let s = &mut self.dpb[current];
                            if field && s.mark[1 - parity] == Mark::Long && s.long_term_frame_idx != long_term_frame_idx
                            {
                                s.mark[1 - parity] = Mark::Unused;
                            }
                            s.long_term_frame_idx = long_term_frame_idx;
                            set_current(&mut self.dpb, Mark::Long);
                            current_long = true;
                        }
                    }
                }
            }
        }
        if !current_long {
            set_current(&mut self.dpb, Mark::Short);
        }
    }

    fn pic_params(
        &self,
        sps: &Sps,
        pps: &Pps,
        b: &Building,
        structure: Structure,
        surface: u8,
        (top, bottom): (i32, i32),
    ) -> PicParamsH264 {
        let h = &b.header;
        let mut pp = PicParamsH264::zeroed();
        pp.w_frame_width_in_mbs_minus1 = (sps.pic_width_in_mbs - 1) as u16;
        pp.w_frame_height_in_mbs_minus1 = (sps.frame_height_in_mbs() - 1) as u16;
        pp.curr_pic = pic_entry(surface, structure == Structure::Bottom);
        pp.num_ref_frames = sps.max_num_ref_frames as u8;
        pp.w_bit_fields = H264PicFlags {
            field_pic: h.field_pic,
            mbaff_frame: sps.mb_adaptive_frame_field && !h.field_pic,
            residual_colour_transform: false,
            sp_for_switch: false,
            chroma_format_idc: sps.chroma_format_idc,
            ref_pic: h.nal_ref_idc != 0,
            constrained_intra_pred: pps.constrained_intra_pred,
            weighted_pred: pps.weighted_pred,
            weighted_bipred_idc: pps.weighted_bipred_idc,
            mbs_consecutive: true,
            frame_mbs_only: sps.frame_mbs_only,
            transform_8x8_mode: pps.transform_8x8_mode,
            min_luma_bipred_size_8x8: sps.level_idc >= 31 && !matches!(sps.profile_idc, 66 | 88),
            intra_pic: b.all_intra,
        }
        .bits();
        pp.bit_depth_luma_minus8 = sps.bit_depth_luma - 8;
        pp.bit_depth_chroma_minus8 = sps.bit_depth_chroma - 8;
        pp.reserved16_bits = 3;
        pp.status_report_feedback_number = self.feedback;
        pp.ref_frame_list = [NO_PIC; 16];
        let mut used = 0u32;
        let mut non_existing = 0u16;
        let mut i = 0;
        // the current store is only in the buffer for a second field (its first field)
        for s in self.dpb.iter() {
            if !s.is_ref() || i >= 16 {
                continue;
            }
            let long = s.any(Mark::Long);
            pp.ref_frame_list[i] = pic_entry(s.surface.unwrap_or(surface), long);
            let mut fo = [0i32; 2];
            for (p, f) in fo.iter_mut().enumerate() {
                if s.mark[p] != Mark::Unused {
                    used |= 1 << (2 * i + p);
                    *f = s.poc[p];
                }
            }
            pp.field_order_cnt_list[i] = fo;
            pp.frame_num_list[i] = if long { s.long_term_frame_idx as u16 } else { s.frame_num as u16 };
            if s.surface.is_none() {
                non_existing |= 1 << i;
            }
            i += 1;
        }
        pp.used_for_reference_flags = used;
        pp.non_existing_frame_flags = non_existing;
        pp.curr_field_order_cnt = match structure {
            Structure::Frame => [top, bottom],
            Structure::Top => [top, 0],
            Structure::Bottom => [0, bottom],
        };
        pp.pic_init_qs_minus26 = pps.pic_init_qs_minus26 as i8;
        pp.chroma_qp_index_offset = pps.chroma_qp_index_offset as i8;
        pp.second_chroma_qp_index_offset = pps.second_chroma_qp_index_offset as i8;
        pp.continuation_flag = 1;
        pp.pic_init_qp_minus26 = pps.pic_init_qp_minus26 as i8;
        pp.num_ref_idx_l0_active_minus1 = (pps.num_ref_idx_l0_default_active - 1) as u8;
        pp.num_ref_idx_l1_active_minus1 = (pps.num_ref_idx_l1_default_active - 1) as u8;
        pp.frame_num = h.frame_num as u16;
        pp.log2_max_frame_num_minus4 = sps.log2_max_frame_num - 4;
        pp.pic_order_cnt_type = sps.poc_type;
        pp.log2_max_pic_order_cnt_lsb_minus4 = if sps.poc_type == 0 { sps.log2_max_poc_lsb - 4 } else { 0 };
        pp.delta_pic_order_always_zero_flag = sps.delta_pic_order_always_zero as u8;
        pp.direct_8x8_inference_flag = sps.direct_8x8_inference as u8;
        pp.entropy_coding_mode_flag = pps.entropy_coding_mode as u8;
        pp.pic_order_present_flag = pps.bottom_field_pic_order_in_frame_present as u8;
        pp.num_slice_groups_minus1 = (pps.num_slice_groups - 1) as u8;
        pp.slice_group_map_type = pps.slice_group_map_type as u8;
        pp.deblocking_filter_control_present_flag = pps.deblocking_filter_control_present as u8;
        pp.redundant_pic_cnt_present_flag = pps.redundant_pic_cnt_present as u8;
        pp
    }

    /// Bumps (C.4.5.3) until there is a free frame store for the next picture.
    fn make_room(&mut self, steps: &mut Vec<Step>) {
        self.drop_unused();
        while self.dpb.len() >= self.dpb_size {
            if !self.output_one(steps, true) {
                break;
            }
            self.drop_unused();
        }
    }

    /// Outputs pictures while more are waiting than the stream lets be reordered.
    fn bump(&mut self, steps: &mut Vec<Step>, all: bool) {
        loop {
            let waiting = self.dpb.iter().filter(|s| s.output_needed).count();
            if waiting == 0 || (!all && waiting <= self.reorder) {
                break;
            }
            if !self.output_one(steps, all) {
                break;
            }
        }
    }

    /// Outputs the waiting picture with the lowest order count; `false` when none can go.
    fn output_one(&mut self, steps: &mut Vec<Step>, force: bool) -> bool {
        let next = self
            .dpb
            .iter()
            .enumerate()
            .filter(|(_, s)| s.output_needed && (force || !s.open_field))
            .min_by_key(|(_, s)| s.frame_poc())
            .map(|(i, _)| i);
        let Some(i) = next else { return false };
        let s = &mut self.dpb[i];
        s.output_needed = false;
        if let (Some(surface), false) = (s.surface, s.broken) {
            steps.push(Step::Show(Shown { surface, pts: s.pts, duration: s.duration }));
        }
        true
    }

    fn output_all(&mut self, steps: &mut Vec<Step>) {
        self.bump(steps, true);
        self.drop_unused();
    }

    /// Frees frame stores neither referenced nor waiting.
    fn drop_unused(&mut self) {
        let surfaces = &mut self.surfaces;
        self.dpb.retain(|s| {
            let keep = s.is_ref() || s.output_needed || s.open_field;
            if !keep && let Some(i) = s.surface {
                surfaces.free(i);
            }
            keep
        });
    }
}

/// Refuses what DXVA's H.264 profile doesn't decode.
fn supported(sps: &Sps) -> Result<()> {
    if sps.bit_depth_luma != 8 || sps.bit_depth_chroma != 8 || sps.chroma_format_idc > 1 {
        return Err(Error::NoDecoder(format!(
            "H.264 {}-bit {}",
            sps.bit_depth_luma,
            match sps.chroma_format_idc {
                2 => "4:2:2",
                3 => "4:4:4",
                _ => "4:2:0",
            }
        )));
    }
    Ok(())
}

/// Whether two formats need the same decoder and surfaces (colour aside).
fn same_layout(a: &StreamFormat, b: &StreamFormat) -> bool {
    StreamFormat { colour: b.colour, ..a.clone() } == *b
}

fn stream_format(sps: &Sps, track_colour: Colour) -> StreamFormat {
    let (w, h) = sps.coded_size();
    let mut colour = sps.colour.unwrap_or(Colour::UNSPECIFIED);
    colour.full_range = sps.full_range.unwrap_or(false) || track_colour.full_range;
    StreamFormat {
        profiles: vec![profile::H264_VLD_NOFGT],
        formats: vec![dxgi::NV12],
        bitstream_raw: 2,
        width: w,
        height: h,
        visible: sps.visible(),
        surfaces: sps.dpb_frames() + 2,
        bit_depth: 8,
        chroma_shift: (1, 1),
        colour,
    }
}

impl Codec for H264 {
    fn name(&self) -> &'static str {
        "H.264"
    }

    fn send(&mut self, packet: &Packet, steps: &mut Vec<Step>) -> Result<()> {
        // a 4-byte length of 1 can't start a packet: that is an Annex B start code
        let framing = match self.framing {
            Framing::Length(4) if packet.data.starts_with(&[0, 0, 0, 1]) => Framing::AnnexB,
            f => f,
        };
        for unit in nal::units(&packet.data, framing) {
            let kind = unit[0] & 0x1f;
            let ref_idc = (unit[0] >> 5) & 3;
            match kind {
                7 | 8 => {
                    self.finish(steps);
                    self.parameter_set(unit);
                    if kind == 7 {
                        for sps in self.sps.values() {
                            supported(sps)?;
                        }
                    }
                }
                1 | 5 => {
                    let header =
                        parse_slice_header(&nal::rbsp(unit, 1, Some(1024)), kind, ref_idc, &self.sps, &self.pps)
                            .or_else(|| {
                                parse_slice_header(&nal::rbsp(unit, 1, None), kind, ref_idc, &self.sps, &self.pps)
                            });
                    let Some(header) = header else {
                        tracing::debug!("H.264: a slice header that can't be read, skipped");
                        continue;
                    };
                    if header.redundant_pic_cnt > 0 {
                        continue;
                    }
                    if self.need_sync && !(header.idr() || (packet.keyframe && header.is_intra())) {
                        continue;
                    }
                    let poc_type =
                        self.pps.get(&header.pps_id).and_then(|p| self.sps.get(&p.sps_id)).map_or(0, |s| s.poc_type);
                    let starts = match &self.building {
                        None => true,
                        Some(b) => new_picture(&b.header, &header, poc_type),
                    };
                    if starts {
                        self.finish(steps);
                        self.building = Some(Building {
                            header: header.clone(),
                            bitstream: Bitstream::default(),
                            slices: Vec::new(),
                            all_intra: true,
                            pts: packet.pts,
                            duration: packet.duration,
                        });
                    }
                    let b = self.building.as_mut().expect("a picture is being collected");
                    b.all_intra &= header.is_intra();
                    let (at, len) = b.bitstream.push_nal(unit);
                    b.slices.push(SliceShort {
                        bs_nal_unit_data_location: at,
                        slice_bytes_in_buffer: len,
                        w_bad_slice_chopping: 0,
                    });
                }
                9..=11 => self.finish(steps),
                _ => {}
            }
        }
        self.finish(steps);
        Ok(())
    }

    fn flush(&mut self, steps: &mut Vec<Step>) {
        self.finish(steps);
        for s in self.dpb.iter_mut() {
            s.open_field = false;
        }
        self.output_all(steps);
    }

    fn initial_format(&self) -> Option<StreamFormat> {
        self.sps.values().next().map(|s| stream_format(s, self.track_colour))
    }

    fn reset(&mut self) {
        self.building = None;
        self.dpb.clear();
        self.surfaces.clear();
        self.poc = PocState::default();
        self.prev_ref_frame_num = 0;
        self.max_long_term_frame_idx = None;
        self.need_sync = true;
        self.start_poc = None;
    }
}
