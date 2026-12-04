//! HEVC for DXVA decoding (off-host VLD, short slice controls), from ITU-T H.265 and Microsoft's
//! "DirectX Video Acceleration Specification for High Efficiency Video Coding".
//!
//! Lightair parses the sequence and picture parameter sets (with the range extensions) and each
//! slice segment header up to the reference picture set, derives picture order counts, applies
//! the short- and long-term reference picture sets to the decoded picture buffer, skips the
//! RASL pictures of a CRA it starts at, and outputs pictures by the buffer's bumping process
//! (reorder depth, latency and fullness). Main, Main 10 and, where the GPU offers the profile,
//! 12-bit, 4:2:2 and 4:4:4 (range extensions) are described to the decoder.

use std::collections::HashMap;

use super::nal::{self, Framing};
use super::structs::{
    HevcPictureFlags, HevcRangeFlags, HevcToolFlags, NO_PIC, PicParamsHevc, PicParamsHevcRangeExt, Pod, QmatrixHevc,
    SliceShort, hevc_format_flags, pic_entry,
};
use super::{Bitstream, BufferKind, Codec, DecodeJob, Rect, Shown, Step, StreamFormat, Surfaces, align, dxgi, profile};
use crate::headers::bits::BitReader;
use crate::packet::{Colour, Packet, Track};
use crate::{Error, Result};

/// HEVC NAL unit types used here.
pub mod nut {
    pub const RADL_N: u8 = 6;
    pub const RADL_R: u8 = 7;
    pub const RASL_N: u8 = 8;
    pub const RASL_R: u8 = 9;
    pub const BLA_W_LP: u8 = 16;
    pub const BLA_N_LP: u8 = 18;
    pub const IDR_W_RADL: u8 = 19;
    pub const IDR_N_LP: u8 = 20;
    pub const CRA: u8 = 21;
    pub const VPS: u8 = 32;
    pub const SPS: u8 = 33;
    pub const PPS: u8 = 34;
    pub const AUD: u8 = 35;
    pub const EOS: u8 = 36;
    pub const EOB: u8 = 37;
}

// ------------------------------------------------------------------------------- parameters

/// A short-term reference picture set: POC deltas before and after the picture, and whether
/// each is used by the picture itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StRps {
    pub s0: Vec<(i32, bool)>,
    pub s1: Vec<(i32, bool)>,
}

impl StRps {
    pub fn num_delta_pocs(&self) -> usize {
        self.s0.len() + self.s1.len()
    }
}

/// Parses `st_ref_pic_set(idx)` (7.3.7, 7.4.8); `sets` are the SPS's sets before it.
pub fn parse_st_rps(r: &mut BitReader, idx: usize, num_sets: usize, sets: &[StRps]) -> Option<StRps> {
    let inter = idx != 0 && r.bit()?;
    if inter {
        let delta_idx = if idx == num_sets { r.ue()? as usize + 1 } else { 1 };
        let reference = sets.get(idx.checked_sub(delta_idx)?)?;
        let sign = r.bit()?;
        let abs = r.ue()? as i32 + 1;
        let delta_rps = if sign { -abs } else { abs };
        let n = reference.num_delta_pocs();
        let mut used = Vec::with_capacity(n + 1);
        let mut use_delta = Vec::with_capacity(n + 1);
        for _ in 0..=n {
            let u = r.bit()?;
            used.push(u);
            use_delta.push(if u { true } else { r.bit()? });
        }
        let neg = reference.s0.len();
        let mut s0 = Vec::new();
        for j in (0..reference.s1.len()).rev() {
            let d = reference.s1[j].0 + delta_rps;
            if d < 0 && use_delta[neg + j] {
                s0.push((d, used[neg + j]));
            }
        }
        if delta_rps < 0 && use_delta[n] {
            s0.push((delta_rps, used[n]));
        }
        for j in 0..neg {
            let d = reference.s0[j].0 + delta_rps;
            if d < 0 && use_delta[j] {
                s0.push((d, used[j]));
            }
        }
        let mut s1 = Vec::new();
        for j in (0..neg).rev() {
            let d = reference.s0[j].0 + delta_rps;
            if d > 0 && use_delta[j] {
                s1.push((d, used[j]));
            }
        }
        if delta_rps > 0 && use_delta[n] {
            s1.push((delta_rps, used[n]));
        }
        for j in 0..reference.s1.len() {
            let d = reference.s1[j].0 + delta_rps;
            if d > 0 && use_delta[neg + j] {
                s1.push((d, used[neg + j]));
            }
        }
        if s0.len() > 16 || s1.len() > 16 {
            return None;
        }
        Some(StRps { s0, s1 })
    } else {
        let neg = r.ue()? as usize;
        let pos = r.ue()? as usize;
        if neg > 16 || pos > 16 {
            return None;
        }
        let mut rps = StRps::default();
        let mut poc = 0;
        for _ in 0..neg {
            poc -= r.ue()? as i32 + 1;
            rps.s0.push((poc, r.bit()?));
        }
        poc = 0;
        for _ in 0..pos {
            poc += r.ue()? as i32 + 1;
            rps.s1.push((poc, r.bit()?));
        }
        Some(rps)
    }
}

/// Scaling lists: `lists[sizeId][matrixId]` in coded order, with the DC values of sizes 2 and 3.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScalingLists {
    pub lists: [[Vec<u8>; 6]; 4],
    pub dc: [[u8; 6]; 2],
}

const DEFAULT_8X8_INTRA: [u8; 64] = [
    16, 16, 16, 16, 16, 16, 16, 16, 16, 16, 17, 16, 17, 16, 17, 18, 17, 18, 18, 17, 18, 21, 19, 20, 21, 20, 19, 21, 24,
    22, 22, 24, 24, 22, 22, 24, 25, 25, 27, 30, 27, 25, 25, 29, 31, 35, 35, 31, 29, 36, 41, 44, 41, 36, 47, 54, 54, 47,
    65, 70, 65, 88, 88, 115,
];
const DEFAULT_8X8_INTER: [u8; 64] = [
    16, 16, 16, 16, 16, 16, 16, 16, 16, 16, 17, 17, 17, 17, 17, 18, 18, 18, 18, 18, 18, 20, 20, 20, 20, 20, 20, 20, 24,
    24, 24, 24, 24, 24, 24, 24, 25, 25, 25, 25, 25, 25, 25, 28, 28, 28, 28, 28, 28, 33, 33, 33, 33, 33, 41, 41, 41, 41,
    54, 54, 54, 71, 71, 91,
];

fn default_list(size: usize, matrix: usize) -> Vec<u8> {
    if size == 0 {
        vec![16; 16]
    } else if matrix < 3 {
        DEFAULT_8X8_INTRA.to_vec()
    } else {
        DEFAULT_8X8_INTER.to_vec()
    }
}

impl ScalingLists {
    /// The default lists (Tables 7-5 and 7-6).
    pub fn default_lists() -> ScalingLists {
        ScalingLists {
            lists: std::array::from_fn(|size| std::array::from_fn(|matrix| default_list(size, matrix))),
            dc: [[16; 6]; 2],
        }
    }
}

/// Parses `scaling_list_data()` (7.3.4).
pub fn parse_scaling_lists(r: &mut BitReader) -> Option<ScalingLists> {
    let mut s = ScalingLists::default_lists();
    for size in 0..4 {
        let step = if size == 3 { 3 } else { 1 };
        let mut matrix = 0;
        while matrix < 6 {
            if !r.bit()? {
                let delta = r.ue()? as usize * step;
                if delta == 0 {
                    s.lists[size][matrix] = default_list(size, matrix);
                    if size > 1 {
                        s.dc[size - 2][matrix] = 16;
                    }
                } else {
                    let from = matrix.checked_sub(delta)?;
                    s.lists[size][matrix] = s.lists[size][from].clone();
                    if size > 1 {
                        s.dc[size - 2][matrix] = s.dc[size - 2][from];
                    }
                }
            } else {
                let count = 64.min(1 << (4 + (size << 1)));
                let mut next = 8i32;
                if size > 1 {
                    next = r.se()? + 8;
                    s.dc[size - 2][matrix] = next.clamp(1, 255) as u8;
                }
                let mut list = vec![0u8; count];
                for v in list.iter_mut() {
                    next = (next + r.se()? + 256).rem_euclid(256);
                    *v = next as u8;
                }
                s.lists[size][matrix] = list;
            }
            matrix += step;
        }
    }
    // 4:4:4's chroma 32x32 lists are the 16x16 ones (not sent to DXVA, kept consistent)
    for m in [1, 2, 4, 5] {
        s.lists[3][m] = s.lists[2][m].clone();
        s.dc[1][m] = s.dc[0][m];
    }
    Some(s)
}

/// A sequence parameter set.
#[derive(Debug, Clone, PartialEq)]
pub struct Sps {
    pub id: u32,
    pub max_sub_layers: u8,
    pub profile_idc: u8,
    pub chroma_format_idc: u8,
    pub separate_colour_plane: bool,
    pub width: u32,
    pub height: u32,
    /// Conformance window: left, right, top, bottom in samples.
    pub window: (u32, u32, u32, u32),
    pub bit_depth_luma: u8,
    pub bit_depth_chroma: u8,
    pub log2_max_poc_lsb: u8,
    /// For the highest sub-layer.
    pub max_dec_pic_buffering: u32,
    pub max_num_reorder_pics: u32,
    pub max_latency_increase_plus1: u32,
    pub log2_min_cb: u8,
    pub log2_diff_max_min_cb: u8,
    pub log2_min_tb: u8,
    pub log2_diff_max_min_tb: u8,
    pub max_transform_hierarchy_depth_inter: u8,
    pub max_transform_hierarchy_depth_intra: u8,
    pub scaling_list_enabled: bool,
    /// The SPS's own lists (`None`: the defaults, when enabled).
    pub scaling: Option<ScalingLists>,
    pub amp: bool,
    pub sao: bool,
    pub pcm: Option<Pcm>,
    pub st_rps: Vec<StRps>,
    pub long_term_ref_pics_present: bool,
    pub lt_ref_pic_poc_lsb_sps: Vec<(u32, bool)>,
    pub temporal_mvp: bool,
    pub strong_intra_smoothing: bool,
    pub colour: Option<Colour>,
    pub full_range: Option<bool>,
    pub range: HevcRangeFlags,
}

/// PCM settings of an SPS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pcm {
    pub bit_depth_luma: u8,
    pub bit_depth_chroma: u8,
    pub log2_min_cb_minus3: u8,
    pub log2_diff_max_min_cb: u8,
    pub loop_filter_disabled: bool,
}

impl Sps {
    pub fn log2_ctb(&self) -> u32 {
        (self.log2_min_cb + self.log2_diff_max_min_cb) as u32
    }

    pub fn pic_size_in_ctbs(&self) -> u32 {
        let ctb = 1 << self.log2_ctb();
        self.width.div_ceil(ctb) * self.height.div_ceil(ctb)
    }

    pub fn visible(&self) -> Rect {
        let (l, r, t, b) = self.window;
        Rect {
            x: l,
            y: t,
            width: self.width.saturating_sub(l + r).max(1),
            height: self.height.saturating_sub(t + b).max(1),
        }
    }

    pub fn uses_range_extensions(&self) -> bool {
        self.range.bits() != 0 || self.chroma_format_idc > 1 || self.bit_depth_luma > 10 || self.bit_depth_chroma > 10
    }
}

fn profile_tier_level(r: &mut BitReader, max_sub_layers_minus1: u8) -> Option<u8> {
    r.skip(3)?;
    let profile_idc = r.u8(5)?;
    r.skip(32 + 4 + 43 + 1 + 8)?;
    let mut present = Vec::new();
    for _ in 0..max_sub_layers_minus1 {
        present.push((r.bit()?, r.bit()?));
    }
    if max_sub_layers_minus1 > 0 {
        for _ in max_sub_layers_minus1..8 {
            r.skip(2)?;
        }
    }
    for (profile, level) in present {
        if profile {
            r.skip(88)?;
        }
        if level {
            r.skip(8)?;
        }
    }
    Some(profile_idc)
}

fn sub_layer_hrd(r: &mut BitReader, cpb_count: u32, sub_pic: bool) -> Option<()> {
    for _ in 0..cpb_count {
        r.ue()?;
        r.ue()?;
        if sub_pic {
            r.ue()?;
            r.ue()?;
        }
        r.skip(1)?;
    }
    Some(())
}

fn hrd_parameters(r: &mut BitReader, max_sub_layers_minus1: u8) -> Option<()> {
    let nal = r.bit()?;
    let vcl = r.bit()?;
    let mut sub_pic = false;
    if nal || vcl {
        sub_pic = r.bit()?;
        if sub_pic {
            r.skip(8 + 5 + 1 + 5)?;
        }
        r.skip(8)?;
        if sub_pic {
            r.skip(4)?;
        }
        r.skip(15)?;
    }
    for _ in 0..=max_sub_layers_minus1 {
        let general = r.bit()?;
        let within = if !general { r.bit()? } else { true };
        let mut low_delay = false;
        if within {
            r.ue()?;
        } else {
            low_delay = r.bit()?;
        }
        let cpb_count = if !low_delay { r.ue()? + 1 } else { 1 };
        if cpb_count > 32 {
            return None;
        }
        if nal {
            sub_layer_hrd(r, cpb_count, sub_pic)?;
        }
        if vcl {
            sub_layer_hrd(r, cpb_count, sub_pic)?;
        }
    }
    Some(())
}

fn vui(r: &mut BitReader, sps: &mut Sps, max_sub_layers_minus1: u8) -> Option<()> {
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
    r.skip(3)?;
    if r.bit()? {
        for _ in 0..4 {
            r.ue()?;
        }
    }
    if r.bit()? {
        r.skip(64)?;
        if r.bit()? {
            r.ue()?;
        }
        if r.bit()? {
            hrd_parameters(r, max_sub_layers_minus1)?;
        }
    }
    if r.bit()? {
        r.skip(3)?;
        for _ in 0..5 {
            r.ue()?;
        }
    }
    Some(())
}

/// Parses an SPS (`rbsp` without the 2-byte NAL header).
pub fn parse_sps(rbsp: &[u8]) -> Option<Sps> {
    let mut r = BitReader::new(rbsp);
    r.skip(4)?;
    let max_sub_layers_minus1 = r.u8(3)?;
    r.skip(1)?;
    let profile_idc = profile_tier_level(&mut r, max_sub_layers_minus1)?;
    let id = r.ue()?;
    if id > 15 {
        return None;
    }
    let chroma_format_idc = r.ue()?.min(3) as u8;
    let separate_colour_plane = chroma_format_idc == 3 && r.bit()?;
    let width = r.ue()?;
    let height = r.ue()?;
    if width == 0 || height == 0 || width > 16888 || height > 16888 {
        return None;
    }
    let mut window = (0, 0, 0, 0);
    if r.bit()? {
        let (sx, sy) = match (chroma_format_idc, separate_colour_plane) {
            (1, false) => (2, 2),
            (2, false) => (2, 1),
            _ => (1, 1),
        };
        window = (r.ue()? * sx, r.ue()? * sx, r.ue()? * sy, r.ue()? * sy);
    }
    let bit_depth_luma = (r.ue()? + 8).min(16) as u8;
    let bit_depth_chroma = (r.ue()? + 8).min(16) as u8;
    let log2_max_poc_lsb = (r.ue()? + 4).min(16) as u8;
    let ordering_all = r.bit()?;
    let (mut dpb, mut reorder, mut latency) = (1, 0, 0);
    for _ in (if ordering_all { 0 } else { max_sub_layers_minus1 })..=max_sub_layers_minus1 {
        dpb = r.ue()? + 1;
        reorder = r.ue()?;
        latency = r.ue()?;
    }
    let mut sps = Sps {
        id,
        max_sub_layers: max_sub_layers_minus1 + 1,
        profile_idc,
        chroma_format_idc,
        separate_colour_plane,
        width,
        height,
        window,
        bit_depth_luma,
        bit_depth_chroma,
        log2_max_poc_lsb,
        max_dec_pic_buffering: dpb.min(16),
        max_num_reorder_pics: reorder.min(16),
        max_latency_increase_plus1: latency,
        log2_min_cb: (r.ue()? + 3).min(6) as u8,
        log2_diff_max_min_cb: r.ue()?.min(3) as u8,
        log2_min_tb: (r.ue()? + 2).min(5) as u8,
        log2_diff_max_min_tb: r.ue()?.min(3) as u8,
        max_transform_hierarchy_depth_inter: r.ue()?.min(4) as u8,
        max_transform_hierarchy_depth_intra: r.ue()?.min(4) as u8,
        scaling_list_enabled: false,
        scaling: None,
        amp: false,
        sao: false,
        pcm: None,
        st_rps: Vec::new(),
        long_term_ref_pics_present: false,
        lt_ref_pic_poc_lsb_sps: Vec::new(),
        temporal_mvp: false,
        strong_intra_smoothing: false,
        colour: None,
        full_range: None,
        range: HevcRangeFlags::default(),
    };
    sps.scaling_list_enabled = r.bit()?;
    if sps.scaling_list_enabled && r.bit()? {
        sps.scaling = Some(parse_scaling_lists(&mut r)?);
    }
    sps.amp = r.bit()?;
    sps.sao = r.bit()?;
    if r.bit()? {
        sps.pcm = Some(Pcm {
            bit_depth_luma: r.u8(4)? + 1,
            bit_depth_chroma: r.u8(4)? + 1,
            log2_min_cb_minus3: r.ue()?.min(3) as u8,
            log2_diff_max_min_cb: r.ue()?.min(3) as u8,
            loop_filter_disabled: r.bit()?,
        });
    }
    let num_sets = r.ue()? as usize;
    if num_sets > 64 {
        return None;
    }
    for i in 0..num_sets {
        let rps = parse_st_rps(&mut r, i, num_sets, &sps.st_rps)?;
        sps.st_rps.push(rps);
    }
    sps.long_term_ref_pics_present = r.bit()?;
    if sps.long_term_ref_pics_present {
        let n = r.ue()?;
        if n > 32 {
            return None;
        }
        for _ in 0..n {
            sps.lt_ref_pic_poc_lsb_sps.push((r.u32(log2_max_poc_lsb as u32)?, r.bit()?));
        }
    }
    sps.temporal_mvp = r.bit()?;
    sps.strong_intra_smoothing = r.bit()?;
    if r.bit()? && vui(&mut r, &mut sps, max_sub_layers_minus1).is_none() {
        // a VUI that can't be read: what came before it stands, the extensions are unknown
        return Some(sps);
    }
    if r.bit()? {
        let range = r.bit()?;
        r.skip(7)?;
        if range {
            sps.range = HevcRangeFlags {
                transform_skip_rotation_enabled: r.bit()?,
                transform_skip_context_enabled: r.bit()?,
                implicit_rdpcm_enabled: r.bit()?,
                explicit_rdpcm_enabled: r.bit()?,
                extended_precision_processing: r.bit()?,
                intra_smoothing_disabled: r.bit()?,
                high_precision_offsets_enabled: r.bit()?,
                persistent_rice_adaptation_enabled: r.bit()?,
                cabac_bypass_alignment_enabled: r.bit()?,
                ..HevcRangeFlags::default()
            };
        }
    }
    Some(sps)
}

/// A picture parameter set.
#[derive(Debug, Clone, PartialEq)]
pub struct Pps {
    pub id: u32,
    pub sps_id: u32,
    pub dependent_slice_segments_enabled: bool,
    pub output_flag_present: bool,
    pub num_extra_slice_header_bits: u8,
    pub sign_data_hiding: bool,
    pub cabac_init_present: bool,
    pub num_ref_idx_l0_default_active: u32,
    pub num_ref_idx_l1_default_active: u32,
    pub init_qp_minus26: i32,
    pub constrained_intra_pred: bool,
    pub transform_skip_enabled: bool,
    pub cu_qp_delta_enabled: bool,
    pub diff_cu_qp_delta_depth: u32,
    pub cb_qp_offset: i32,
    pub cr_qp_offset: i32,
    pub slice_chroma_qp_offsets_present: bool,
    pub weighted_pred: bool,
    pub weighted_bipred: bool,
    pub transquant_bypass: bool,
    pub tiles_enabled: bool,
    pub entropy_coding_sync: bool,
    pub num_tile_columns: u32,
    pub num_tile_rows: u32,
    pub uniform_spacing: bool,
    pub column_width_minus1: Vec<u32>,
    pub row_height_minus1: Vec<u32>,
    pub loop_filter_across_tiles: bool,
    pub loop_filter_across_slices: bool,
    pub deblocking_override_enabled: bool,
    pub deblocking_disabled: bool,
    pub beta_offset_div2: i32,
    pub tc_offset_div2: i32,
    pub scaling: Option<ScalingLists>,
    pub lists_modification_present: bool,
    pub log2_parallel_merge_level: u32,
    pub slice_segment_header_extension_present: bool,
    pub log2_max_transform_skip_block_size_minus2: u32,
    pub cross_component_prediction: bool,
    pub chroma_qp_offset_list_enabled: bool,
    pub diff_cu_chroma_qp_offset_depth: u32,
    pub cb_qp_offset_list: Vec<i32>,
    pub cr_qp_offset_list: Vec<i32>,
    pub log2_sao_offset_scale_luma: u32,
    pub log2_sao_offset_scale_chroma: u32,
}

/// Parses a PPS (`rbsp` without the 2-byte NAL header).
pub fn parse_pps(rbsp: &[u8]) -> Option<Pps> {
    let mut r = BitReader::new(rbsp);
    let id = r.ue()?;
    let sps_id = r.ue()?;
    if id > 63 || sps_id > 15 {
        return None;
    }
    let mut p = Pps {
        id,
        sps_id,
        dependent_slice_segments_enabled: r.bit()?,
        output_flag_present: r.bit()?,
        num_extra_slice_header_bits: r.u8(3)?,
        sign_data_hiding: r.bit()?,
        cabac_init_present: r.bit()?,
        num_ref_idx_l0_default_active: (r.ue()? + 1).min(15),
        num_ref_idx_l1_default_active: (r.ue()? + 1).min(15),
        init_qp_minus26: r.se()?,
        constrained_intra_pred: r.bit()?,
        transform_skip_enabled: r.bit()?,
        cu_qp_delta_enabled: false,
        diff_cu_qp_delta_depth: 0,
        cb_qp_offset: 0,
        cr_qp_offset: 0,
        slice_chroma_qp_offsets_present: false,
        weighted_pred: false,
        weighted_bipred: false,
        transquant_bypass: false,
        tiles_enabled: false,
        entropy_coding_sync: false,
        num_tile_columns: 1,
        num_tile_rows: 1,
        uniform_spacing: true,
        column_width_minus1: Vec::new(),
        row_height_minus1: Vec::new(),
        loop_filter_across_tiles: true,
        loop_filter_across_slices: false,
        deblocking_override_enabled: false,
        deblocking_disabled: false,
        beta_offset_div2: 0,
        tc_offset_div2: 0,
        scaling: None,
        lists_modification_present: false,
        log2_parallel_merge_level: 2,
        slice_segment_header_extension_present: false,
        log2_max_transform_skip_block_size_minus2: 0,
        cross_component_prediction: false,
        chroma_qp_offset_list_enabled: false,
        diff_cu_chroma_qp_offset_depth: 0,
        cb_qp_offset_list: Vec::new(),
        cr_qp_offset_list: Vec::new(),
        log2_sao_offset_scale_luma: 0,
        log2_sao_offset_scale_chroma: 0,
    };
    p.cu_qp_delta_enabled = r.bit()?;
    if p.cu_qp_delta_enabled {
        p.diff_cu_qp_delta_depth = r.ue()?.min(3);
    }
    p.cb_qp_offset = r.se()?;
    p.cr_qp_offset = r.se()?;
    p.slice_chroma_qp_offsets_present = r.bit()?;
    p.weighted_pred = r.bit()?;
    p.weighted_bipred = r.bit()?;
    p.transquant_bypass = r.bit()?;
    p.tiles_enabled = r.bit()?;
    p.entropy_coding_sync = r.bit()?;
    if p.tiles_enabled {
        p.num_tile_columns = r.ue()? + 1;
        p.num_tile_rows = r.ue()? + 1;
        if p.num_tile_columns > 20 || p.num_tile_rows > 22 {
            return None;
        }
        p.uniform_spacing = r.bit()?;
        if !p.uniform_spacing {
            for _ in 1..p.num_tile_columns {
                p.column_width_minus1.push(r.ue()?);
            }
            for _ in 1..p.num_tile_rows {
                p.row_height_minus1.push(r.ue()?);
            }
        }
        p.loop_filter_across_tiles = r.bit()?;
    }
    p.loop_filter_across_slices = r.bit()?;
    if r.bit()? {
        p.deblocking_override_enabled = r.bit()?;
        p.deblocking_disabled = r.bit()?;
        if !p.deblocking_disabled {
            p.beta_offset_div2 = r.se()?;
            p.tc_offset_div2 = r.se()?;
        }
    }
    if r.bit()? {
        p.scaling = Some(parse_scaling_lists(&mut r)?);
    }
    p.lists_modification_present = r.bit()?;
    p.log2_parallel_merge_level = r.ue()? + 2;
    p.slice_segment_header_extension_present = r.bit()?;
    if r.bit()? {
        let range = r.bit()?;
        r.skip(7)?;
        if range {
            if p.transform_skip_enabled {
                p.log2_max_transform_skip_block_size_minus2 = r.ue()?;
            }
            p.cross_component_prediction = r.bit()?;
            p.chroma_qp_offset_list_enabled = r.bit()?;
            if p.chroma_qp_offset_list_enabled {
                p.diff_cu_chroma_qp_offset_depth = r.ue()?;
                let n = r.ue()? + 1;
                if n > 6 {
                    return None;
                }
                for _ in 0..n {
                    p.cb_qp_offset_list.push(r.se()?);
                    p.cr_qp_offset_list.push(r.se()?);
                }
            }
            p.log2_sao_offset_scale_luma = r.ue()?;
            p.log2_sao_offset_scale_chroma = r.ue()?;
        }
    }
    Some(p)
}

// ------------------------------------------------------------------------------ slice header

/// A slice segment header, up to the reference picture set.
#[derive(Debug, Clone, PartialEq)]
pub struct SliceHeader {
    pub nal_unit_type: u8,
    pub temporal_id: u8,
    pub first_slice_segment_in_pic: bool,
    pub no_output_of_prior_pics: bool,
    pub pps_id: u32,
    pub dependent: bool,
    /// 0 B, 1 P, 2 I (the independent segment's, for a dependent one).
    pub slice_type: u8,
    pub pic_output: bool,
    pub poc_lsb: u32,
    /// The picture's short-term set (from the SPS or the header).
    pub st_rps: StRps,
    /// Coded in the header: its size in bits and `NumDeltaPocs[RefRpsIdx]` for DXVA.
    pub st_rps_bits: u32,
    pub st_rps_ref_delta_pocs: u32,
    /// Long-term entries: POC (LSBs, or the full POC when the MSB is present), whether the MSB is
    /// present, whether the picture uses it.
    pub lt: Vec<(i32, bool, bool)>,
}

impl SliceHeader {
    pub fn is_irap(&self) -> bool {
        (16..=23).contains(&self.nal_unit_type)
    }

    pub fn is_idr(&self) -> bool {
        matches!(self.nal_unit_type, nut::IDR_W_RADL | nut::IDR_N_LP)
    }

    pub fn is_rasl(&self) -> bool {
        matches!(self.nal_unit_type, nut::RASL_N | nut::RASL_R)
    }

    pub fn is_radl(&self) -> bool {
        matches!(self.nal_unit_type, nut::RADL_N | nut::RADL_R)
    }

    /// A sub-layer non-reference picture.
    pub fn is_slnr(&self) -> bool {
        self.nal_unit_type <= 14 && self.nal_unit_type.is_multiple_of(2)
    }
}

fn ceil_log2(v: u32) -> u32 {
    if v <= 1 { 0 } else { 32 - (v - 1).leading_zeros() }
}

/// Parses a slice segment header (`rbsp` without the 2-byte NAL header). A dependent segment
/// keeps only what it states (the rest is its picture's).
pub fn parse_slice_header(
    rbsp: &[u8],
    nal_unit_type: u8,
    temporal_id: u8,
    sps_of: &HashMap<u32, Sps>,
    pps_of: &HashMap<u32, Pps>,
) -> Option<SliceHeader> {
    let mut r = BitReader::new(rbsp);
    let first = r.bit()?;
    let no_output_of_prior_pics = if (16..=23).contains(&nal_unit_type) { r.bit()? } else { false };
    let pps_id = r.ue()?;
    let pps = pps_of.get(&pps_id)?;
    let sps = sps_of.get(&pps.sps_id)?;
    let mut h = SliceHeader {
        nal_unit_type,
        temporal_id,
        first_slice_segment_in_pic: first,
        no_output_of_prior_pics,
        pps_id,
        dependent: false,
        slice_type: 2,
        pic_output: true,
        poc_lsb: 0,
        st_rps: StRps::default(),
        st_rps_bits: 0,
        st_rps_ref_delta_pocs: 0,
        lt: Vec::new(),
    };
    if !first {
        if pps.dependent_slice_segments_enabled {
            h.dependent = r.bit()?;
        }
        r.skip(ceil_log2(sps.pic_size_in_ctbs()) as usize)?;
    }
    if h.dependent {
        return Some(h);
    }
    r.skip(pps.num_extra_slice_header_bits as usize)?;
    h.slice_type = r.ue()?.min(2) as u8;
    if pps.output_flag_present {
        h.pic_output = r.bit()?;
    }
    if sps.separate_colour_plane {
        r.skip(2)?;
    }
    if !h.is_idr() {
        h.poc_lsb = r.u32(sps.log2_max_poc_lsb as u32)?;
        if !r.bit()? {
            let start = r.position();
            let num = sps.st_rps.len();
            h.st_rps = parse_st_rps(&mut r, num, num, &sps.st_rps)?;
            h.st_rps_bits = (r.position() - start) as u32;
            // NumDeltaPocs of the set it was predicted from (0 when not predicted)
            h.st_rps_ref_delta_pocs = st_rps_ref_delta_pocs(rbsp, start, num, &sps.st_rps);
        } else {
            let idx = if sps.st_rps.len() > 1 { r.u32(ceil_log2(sps.st_rps.len() as u32))? as usize } else { 0 };
            h.st_rps = sps.st_rps.get(idx)?.clone();
        }
        if sps.long_term_ref_pics_present {
            let num_sps = if !sps.lt_ref_pic_poc_lsb_sps.is_empty() { r.ue()? } else { 0 };
            let num_pics = r.ue()?;
            if num_sps + num_pics > 32 {
                return None;
            }
            let mut msb_cycle = 0i64;
            let max_lsb = 1i64 << sps.log2_max_poc_lsb;
            for i in 0..num_sps + num_pics {
                let (lsb, used) = if i < num_sps {
                    let idx = if sps.lt_ref_pic_poc_lsb_sps.len() > 1 {
                        r.u32(ceil_log2(sps.lt_ref_pic_poc_lsb_sps.len() as u32))? as usize
                    } else {
                        0
                    };
                    *sps.lt_ref_pic_poc_lsb_sps.get(idx)?
                } else {
                    (r.u32(sps.log2_max_poc_lsb as u32)?, r.bit()?)
                };
                let msb_present = r.bit()?;
                let mut value = lsb as i64;
                if msb_present {
                    let cycle = r.ue()? as i64;
                    msb_cycle = if i == 0 || i == num_sps { cycle } else { msb_cycle + cycle };
                    // the full POC needs the picture's own: kept as an offset, resolved later
                    value = lsb as i64 - msb_cycle * max_lsb;
                }
                h.lt.push((value as i32, msb_present, used));
            }
        }
    }
    Some(h)
}

/// `NumDeltaPocs[RefRpsIdx]` for a set coded in a slice header at bit `start`.
fn st_rps_ref_delta_pocs(rbsp: &[u8], start: usize, num: usize, sets: &[StRps]) -> u32 {
    if num == 0 {
        return 0;
    }
    let mut r = BitReader::new(rbsp);
    if r.skip(start).is_none() {
        return 0;
    }
    match r.bit() {
        Some(true) => {
            let delta = r.ue().unwrap_or(0) as usize + 1;
            num.checked_sub(delta).and_then(|i| sets.get(i)).map_or(0, |s| s.num_delta_pocs() as u32)
        }
        _ => 0,
    }
}

// ------------------------------------------------------------------------ picture management

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mark {
    Unused,
    Short,
    Long,
}

#[derive(Debug, Clone)]
struct Pic {
    surface: u8,
    poc: i32,
    mark: Mark,
    output_needed: bool,
    latency: u32,
    pts: i64,
    duration: i64,
}

struct Building {
    header: SliceHeader,
    bitstream: Bitstream,
    slices: Vec<SliceShort>,
    all_intra: bool,
    pts: i64,
    duration: i64,
}

/// HEVC's DXVA codec.
pub struct Hevc {
    framing: Framing,
    sps: HashMap<u32, Sps>,
    pps: HashMap<u32, Pps>,
    track_colour: Colour,
    format: Option<StreamFormat>,
    range_ext: bool,
    surfaces: Surfaces,
    dpb: Vec<Pic>,
    /// POC LSBs and MSB of the previous TemporalId 0 picture.
    prev_tid0: (i32, i32),
    /// The next IRAP starts a new coded video sequence (start, after a seek or end of sequence).
    first: bool,
    /// The last IRAP had NoRaslOutputFlag set: its RASL pictures are skipped.
    skip_rasl: bool,
    /// Waiting for an IRAP.
    need_irap: bool,
    feedback: u32,
    building: Option<Building>,
}

impl Hevc {
    pub fn new(track: &Track) -> Result<Hevc> {
        let mut h = Hevc {
            framing: Framing::AnnexB,
            sps: HashMap::new(),
            pps: HashMap::new(),
            track_colour: track.video.as_ref().map(|v| v.colour).unwrap_or_default(),
            format: None,
            range_ext: false,
            surfaces: Surfaces::new(0),
            dpb: Vec::new(),
            prev_tid0: (0, 0),
            first: true,
            skip_rasl: false,
            need_irap: true,
            feedback: 0,
            building: None,
        };
        if !track.config.is_empty() {
            let c = crate::headers::hevc::parse_hvcc(&track.config)
                .ok_or_else(|| Error::Invalid("an HEVC track with a damaged hvcC".into()))?;
            h.framing = Framing::Length(c.nal_length_size);
            for a in &c.arrays {
                for u in &a.units {
                    h.parameter_set(u);
                }
            }
            for sps in h.sps.values() {
                stream_format(sps, h.track_colour)?;
            }
        }
        Ok(h)
    }

    /// The parameter sets of base-layer units (other layers, e.g. an alpha layer, are left out).
    fn parameter_set(&mut self, unit: &[u8]) {
        if unit.len() < 3 {
            return;
        }
        let kind = (unit[0] >> 1) & 0x3f;
        let layer = ((unit[0] & 1) << 5) | (unit[1] >> 3);
        if layer != 0 {
            return;
        }
        match kind {
            nut::SPS => {
                if let Some(s) = parse_sps(&nal::rbsp(unit, 2, None)) {
                    self.sps.insert(s.id, s);
                }
            }
            nut::PPS => {
                if let Some(p) = parse_pps(&nal::rbsp(unit, 2, None)) {
                    self.pps.insert(p.id, p);
                }
            }
            _ => {}
        }
    }

    fn finish(&mut self, steps: &mut Vec<Step>) {
        let Some(b) = self.building.take() else { return };
        if let Err(e) = self.decode_picture(b, steps) {
            tracing::debug!("HEVC picture skipped: {e}");
        }
    }

    fn decode_picture(&mut self, b: Building, steps: &mut Vec<Step>) -> Result<()> {
        let h = &b.header;
        let pps = self.pps.get(&h.pps_id).cloned().ok_or_else(|| Error::Invalid("HEVC: no PPS".into()))?;
        let sps = self.sps.get(&pps.sps_id).cloned().ok_or_else(|| Error::Invalid("HEVC: no SPS".into()))?;
        let irap = h.is_irap();
        let no_rasl_output = irap && (h.is_idr() || (16..=18).contains(&h.nal_unit_type) || self.first);
        if irap {
            self.skip_rasl = no_rasl_output;
        }
        if h.is_rasl() && self.skip_rasl {
            return Ok(());
        }

        // a new sequence: the decoder made again when its layout changes
        let format = stream_format(&sps, self.track_colour)?;
        if self.format.as_ref().is_none_or(|f| !same_layout(f, &format)) {
            if !irap {
                return Err(Error::Invalid("HEVC: a new SPS outside a random access point".into()));
            }
            self.output_all(steps);
            self.dpb.clear();
            self.surfaces = Surfaces::new(format.surfaces);
            self.range_ext = sps.uses_range_extensions();
            steps.push(Step::Configure(format.clone()));
            self.format = Some(format);
        }

        // picture order count (8.3.1)
        let max_lsb = 1i32 << sps.log2_max_poc_lsb;
        let lsb = h.poc_lsb as i32;
        let msb = if irap && no_rasl_output {
            0
        } else {
            let (prev_lsb, prev_msb) = self.prev_tid0;
            if lsb < prev_lsb && prev_lsb - lsb >= max_lsb / 2 {
                prev_msb + max_lsb
            } else if lsb > prev_lsb && lsb - prev_lsb > max_lsb / 2 {
                prev_msb - max_lsb
            } else {
                prev_msb
            }
        };
        let poc = msb + lsb;
        if h.temporal_id == 0 && !h.is_rasl() && !h.is_radl() && !h.is_slnr() {
            self.prev_tid0 = (lsb, msb);
        }

        // reference picture set (8.3.2), applied to the buffer
        if irap && no_rasl_output {
            // every earlier picture is shown before this one
            self.output_all(steps);
            for p in self.dpb.iter_mut() {
                p.mark = Mark::Unused;
            }
        }
        let mut before = Vec::new();
        let mut after = Vec::new();
        let mut lt_curr = Vec::new();
        let mut keep_short = Vec::new();
        let mut keep_long = Vec::new();
        if !h.is_idr() {
            for &(d, used) in &h.st_rps.s0 {
                if used {
                    before.push(poc + d);
                } else {
                    keep_short.push(poc + d);
                }
            }
            for &(d, used) in &h.st_rps.s1 {
                if used {
                    after.push(poc + d);
                } else {
                    keep_short.push(poc + d);
                }
            }
            for &(value, msb_present, used) in &h.lt {
                let full = if msb_present { poc - (poc & (max_lsb - 1)) + value } else { value };
                if used {
                    lt_curr.push((full, msb_present));
                } else {
                    keep_long.push((full, msb_present));
                }
            }
        }
        let lt_matches = |p: &Pic, (v, msb): (i32, bool)| if msb { p.poc == v } else { (p.poc & (max_lsb - 1)) == v };
        for p in self.dpb.iter_mut() {
            if p.mark == Mark::Unused {
                continue;
            }
            let long = lt_curr.iter().chain(keep_long.iter()).any(|&l| lt_matches(p, l));
            if long {
                p.mark = Mark::Long;
            } else if p.mark == Mark::Short
                && (before.contains(&p.poc) || after.contains(&p.poc) || keep_short.contains(&p.poc))
            {
                // stays short-term
            } else {
                p.mark = Mark::Unused;
            }
        }

        // output and removal before decoding (C.5.2.2)
        self.drop_unused();
        let dpb_size = sps.max_dec_pic_buffering as usize;
        let latency_limit = (sps.max_latency_increase_plus1 != 0)
            .then(|| sps.max_num_reorder_pics + sps.max_latency_increase_plus1 - 1);
        loop {
            let waiting: Vec<&Pic> = self.dpb.iter().filter(|p| p.output_needed).collect();
            let over = waiting.len() > sps.max_num_reorder_pics as usize
                || latency_limit.is_some_and(|l| waiting.iter().any(|p| p.latency >= l))
                || self.dpb.len() >= dpb_size;
            if !over || !self.output_one(steps) {
                break;
            }
            self.drop_unused();
        }
        let surface = self.surfaces.take().ok_or_else(|| Error::Invalid("HEVC: every surface is in use".into()))?;

        // picture parameters
        self.feedback = self.feedback.wrapping_add(1).max(1);
        let mut pp = PicParamsHevc::zeroed();
        fill_pic_params(&mut pp, &sps, &pps, h, b.all_intra);
        pp.curr_pic = pic_entry(surface, false);
        pp.curr_pic_order_cnt_val = poc;
        pp.status_report_feedback_number = self.feedback;
        pp.ref_pic_list = [NO_PIC; 15];
        let mut i = 0;
        for p in self.dpb.iter() {
            if p.mark == Mark::Unused || i >= 15 {
                continue;
            }
            pp.ref_pic_list[i] = pic_entry(p.surface, p.mark == Mark::Long);
            pp.pic_order_cnt_val_list[i] = p.poc;
            i += 1;
        }
        let index_of = |want: &dyn Fn(&Pic) -> bool| -> Option<u8> {
            self.dpb.iter().filter(|p| p.mark != Mark::Unused).take(15).position(want).map(|i| i as u8)
        };
        let fill = |list: &mut [u8; 8], items: Vec<Option<u8>>| {
            *list = [NO_PIC; 8];
            for (k, v) in items.into_iter().flatten().take(8).enumerate() {
                list[k] = v;
            }
        };
        let missing = before
            .iter()
            .chain(after.iter())
            .filter(|&&q| index_of(&|p: &Pic| p.mark == Mark::Short && p.poc == q).is_none())
            .count()
            + lt_curr
                .iter()
                .filter(|&&l| index_of(&|p: &Pic| p.mark == Mark::Long && lt_matches(p, l)).is_none())
                .count();
        if missing > 0 {
            tracing::debug!(poc, missing, "HEVC: references missing");
        }
        fill(
            &mut pp.ref_pic_set_st_curr_before,
            before.iter().map(|&q| index_of(&|p: &Pic| p.mark == Mark::Short && p.poc == q)).collect(),
        );
        fill(
            &mut pp.ref_pic_set_st_curr_after,
            after.iter().map(|&q| index_of(&|p: &Pic| p.mark == Mark::Short && p.poc == q)).collect(),
        );
        fill(
            &mut pp.ref_pic_set_lt_curr,
            lt_curr.iter().map(|&l| index_of(&|p: &Pic| p.mark == Mark::Long && lt_matches(p, l))).collect(),
        );
        let params = if self.range_ext {
            let mut rx = PicParamsHevcRangeExt::zeroed();
            rx.params = pp;
            let mut flags = sps.range;
            flags.cross_component_prediction_enabled = pps.cross_component_prediction;
            flags.chroma_qp_offset_list_enabled = pps.chroma_qp_offset_list_enabled;
            rx.dw_range_extension_flags = flags.bits();
            rx.diff_cu_chroma_qp_offset_depth = pps.diff_cu_chroma_qp_offset_depth as u8;
            rx.log2_sao_offset_scale_luma = pps.log2_sao_offset_scale_luma as u8;
            rx.log2_sao_offset_scale_chroma = pps.log2_sao_offset_scale_chroma as u8;
            rx.log2_max_transform_skip_block_size_minus2 = pps.log2_max_transform_skip_block_size_minus2 as u8;
            for (k, (cb, cr)) in pps.cb_qp_offset_list.iter().zip(&pps.cr_qp_offset_list).enumerate().take(6) {
                rx.cb_qp_offset_list[k] = *cb as i8;
                rx.cr_qp_offset_list[k] = *cr as i8;
            }
            rx.chroma_qp_offset_list_len_minus1 = pps.cb_qp_offset_list.len().saturating_sub(1) as u8;
            rx.bytes().to_vec()
        } else {
            pp.bytes().to_vec()
        };
        let mut buffers = vec![(BufferKind::PictureParameters, params)];
        if sps.scaling_list_enabled {
            let lists = pps.scaling.clone().or_else(|| sps.scaling.clone()).unwrap_or_else(ScalingLists::default_lists);
            let mut qm = QmatrixHevc::zeroed();
            for m in 0..6 {
                qm.uc_scaling_lists0[m].copy_from_slice(&lists.lists[0][m]);
                qm.uc_scaling_lists1[m].copy_from_slice(&lists.lists[1][m]);
                qm.uc_scaling_lists2[m].copy_from_slice(&lists.lists[2][m]);
                qm.uc_scaling_list_dc_coef_size_id2[m] = lists.dc[0][m];
            }
            qm.uc_scaling_lists3[0].copy_from_slice(&lists.lists[3][0]);
            qm.uc_scaling_lists3[1].copy_from_slice(&lists.lists[3][3]);
            qm.uc_scaling_list_dc_coef_size_id3 = [lists.dc[1][0], lists.dc[1][3]];
            buffers.push((BufferKind::InverseQuantization, qm.bytes().to_vec()));
        }
        buffers.push((BufferKind::SliceControl, b.slices.iter().flat_map(|s| s.bytes().to_vec()).collect()));
        buffers.push((BufferKind::Bitstream, b.bitstream.finish()));
        steps.push(Step::Decode(DecodeJob { surface, buffers, mbs: sps.pic_size_in_ctbs() }));

        // after decoding (C.5.2.3): latency, storing, more bumping
        for p in self.dpb.iter_mut() {
            if p.output_needed {
                p.latency += 1;
            }
        }
        let output = h.pic_output && !(h.is_rasl() && self.skip_rasl);
        self.dpb.push(Pic {
            surface,
            poc,
            mark: Mark::Short,
            output_needed: output,
            latency: 0,
            pts: b.pts,
            duration: b.duration,
        });
        loop {
            let waiting: Vec<&Pic> = self.dpb.iter().filter(|p| p.output_needed).collect();
            let over = waiting.len() > sps.max_num_reorder_pics as usize
                || latency_limit.is_some_and(|l| waiting.iter().any(|p| p.latency >= l));
            if !over || !self.output_one(steps) {
                break;
            }
        }
        self.drop_unused();
        self.first = false;
        Ok(())
    }

    fn output_one(&mut self, steps: &mut Vec<Step>) -> bool {
        let Some(p) = self.dpb.iter_mut().filter(|p| p.output_needed).min_by_key(|p| p.poc) else {
            return false;
        };
        p.output_needed = false;
        steps.push(Step::Show(Shown { surface: p.surface, pts: p.pts, duration: p.duration }));
        true
    }

    fn output_all(&mut self, steps: &mut Vec<Step>) {
        while self.output_one(steps) {}
        self.drop_unused();
    }

    fn drop_unused(&mut self) {
        let surfaces = &mut self.surfaces;
        self.dpb.retain(|p| {
            let keep = p.mark != Mark::Unused || p.output_needed;
            if !keep {
                surfaces.free(p.surface);
            }
            keep
        });
    }
}

fn fill_pic_params(pp: &mut PicParamsHevc, sps: &Sps, pps: &Pps, h: &SliceHeader, all_intra: bool) {
    let min_cb = 1 << sps.log2_min_cb;
    pp.pic_width_in_min_cbs_y = sps.width.div_ceil(min_cb) as u16;
    pp.pic_height_in_min_cbs_y = sps.height.div_ceil(min_cb) as u16;
    pp.w_format_and_sequence_info_flags = hevc_format_flags(
        sps.chroma_format_idc,
        sps.separate_colour_plane,
        sps.bit_depth_luma - 8,
        sps.bit_depth_chroma - 8,
        sps.log2_max_poc_lsb - 4,
        sps.max_num_reorder_pics == 0,
        false,
    );
    pp.sps_max_dec_pic_buffering_minus1 = (sps.max_dec_pic_buffering - 1) as u8;
    pp.log2_min_luma_coding_block_size_minus3 = sps.log2_min_cb - 3;
    pp.log2_diff_max_min_luma_coding_block_size = sps.log2_diff_max_min_cb;
    pp.log2_min_transform_block_size_minus2 = sps.log2_min_tb - 2;
    pp.log2_diff_max_min_transform_block_size = sps.log2_diff_max_min_tb;
    pp.max_transform_hierarchy_depth_inter = sps.max_transform_hierarchy_depth_inter;
    pp.max_transform_hierarchy_depth_intra = sps.max_transform_hierarchy_depth_intra;
    pp.num_short_term_ref_pic_sets = sps.st_rps.len() as u8;
    pp.num_long_term_ref_pics_sps = sps.lt_ref_pic_poc_lsb_sps.len() as u8;
    pp.num_ref_idx_l0_default_active_minus1 = (pps.num_ref_idx_l0_default_active - 1) as u8;
    pp.num_ref_idx_l1_default_active_minus1 = (pps.num_ref_idx_l1_default_active - 1) as u8;
    pp.init_qp_minus26 = pps.init_qp_minus26 as i8;
    pp.uc_num_delta_pocs_of_ref_rps_idx = h.st_rps_ref_delta_pocs as u8;
    pp.w_num_bits_for_short_term_rps_in_slice = h.st_rps_bits as u16;
    let pcm = sps.pcm.unwrap_or(Pcm {
        bit_depth_luma: 1,
        bit_depth_chroma: 1,
        log2_min_cb_minus3: 0,
        log2_diff_max_min_cb: 0,
        loop_filter_disabled: false,
    });
    pp.dw_coding_param_tool_flags = HevcToolFlags {
        scaling_list_enabled: sps.scaling_list_enabled,
        amp_enabled: sps.amp,
        sample_adaptive_offset_enabled: sps.sao,
        pcm_enabled: sps.pcm.is_some(),
        pcm_sample_bit_depth_luma_minus1: if sps.pcm.is_some() { pcm.bit_depth_luma - 1 } else { 0 },
        pcm_sample_bit_depth_chroma_minus1: if sps.pcm.is_some() { pcm.bit_depth_chroma - 1 } else { 0 },
        log2_min_pcm_luma_coding_block_size_minus3: pcm.log2_min_cb_minus3,
        log2_diff_max_min_pcm_luma_coding_block_size: pcm.log2_diff_max_min_cb,
        pcm_loop_filter_disabled: pcm.loop_filter_disabled,
        long_term_ref_pics_present: sps.long_term_ref_pics_present,
        sps_temporal_mvp_enabled: sps.temporal_mvp,
        strong_intra_smoothing_enabled: sps.strong_intra_smoothing,
        dependent_slice_segments_enabled: pps.dependent_slice_segments_enabled,
        output_flag_present: pps.output_flag_present,
        num_extra_slice_header_bits: pps.num_extra_slice_header_bits,
        sign_data_hiding_enabled: pps.sign_data_hiding,
        cabac_init_present: pps.cabac_init_present,
    }
    .bits();
    pp.dw_coding_setting_picture_property_flags = HevcPictureFlags {
        constrained_intra_pred: pps.constrained_intra_pred,
        transform_skip_enabled: pps.transform_skip_enabled,
        cu_qp_delta_enabled: pps.cu_qp_delta_enabled,
        pps_slice_chroma_qp_offsets_present: pps.slice_chroma_qp_offsets_present,
        weighted_pred: pps.weighted_pred,
        weighted_bipred: pps.weighted_bipred,
        transquant_bypass_enabled: pps.transquant_bypass,
        tiles_enabled: pps.tiles_enabled,
        entropy_coding_sync_enabled: pps.entropy_coding_sync,
        uniform_spacing: pps.uniform_spacing,
        loop_filter_across_tiles_enabled: pps.loop_filter_across_tiles,
        pps_loop_filter_across_slices_enabled: pps.loop_filter_across_slices,
        deblocking_filter_override_enabled: pps.deblocking_override_enabled,
        pps_deblocking_filter_disabled: pps.deblocking_disabled,
        lists_modification_present: pps.lists_modification_present,
        slice_segment_header_extension_present: pps.slice_segment_header_extension_present,
        irap_pic: h.is_irap(),
        idr_pic: h.is_idr(),
        intra_pic: h.is_irap() || all_intra,
    }
    .bits();
    pp.pps_cb_qp_offset = pps.cb_qp_offset as i8;
    pp.pps_cr_qp_offset = pps.cr_qp_offset as i8;
    if pps.tiles_enabled {
        pp.num_tile_columns_minus1 = (pps.num_tile_columns - 1) as u8;
        pp.num_tile_rows_minus1 = (pps.num_tile_rows - 1) as u8;
        if !pps.uniform_spacing {
            for (k, w) in pps.column_width_minus1.iter().enumerate().take(19) {
                pp.column_width_minus1[k] = *w as u16;
            }
            for (k, w) in pps.row_height_minus1.iter().enumerate().take(21) {
                pp.row_height_minus1[k] = *w as u16;
            }
        }
    }
    pp.diff_cu_qp_delta_depth = pps.diff_cu_qp_delta_depth as u8;
    pp.pps_beta_offset_div2 = pps.beta_offset_div2 as i8;
    pp.pps_tc_offset_div2 = pps.tc_offset_div2 as i8;
    pp.log2_parallel_merge_level_minus2 = (pps.log2_parallel_merge_level - 2) as u8;
}

/// Whether two formats need the same decoder and surfaces (colour aside).
fn same_layout(a: &StreamFormat, b: &StreamFormat) -> bool {
    StreamFormat { colour: b.colour, ..a.clone() } == *b
}

/// The decoder an SPS needs: profiles and surface formats by chroma format and depth.
fn stream_format(sps: &Sps, track_colour: Colour) -> Result<StreamFormat> {
    let depth = sps.bit_depth_luma.max(sps.bit_depth_chroma);
    let rext = sps.uses_range_extensions();
    let (profiles, formats, chroma_shift) = match (sps.chroma_format_idc, depth) {
        (0 | 1, 8) if !rext => (vec![profile::HEVC_MAIN], vec![dxgi::NV12], (1, 1)),
        (0 | 1, 9 | 10) if !rext => (vec![profile::HEVC_MAIN10], vec![dxgi::P010], (1, 1)),
        (0 | 1, 8..=10) => {
            (vec![profile::HEVC_MAIN10_EXT], vec![if depth == 8 { dxgi::NV12 } else { dxgi::P010 }], (1, 1))
        }
        (0 | 1, 11 | 12) => (vec![profile::HEVC_MAIN12], vec![dxgi::P016], (1, 1)),
        (2, 8..=10) => {
            (vec![profile::HEVC_MAIN10_422], vec![if depth == 8 { dxgi::YUY2 } else { dxgi::Y210 }, dxgi::Y210], (1, 0))
        }
        (2, 11 | 12) => (vec![profile::HEVC_MAIN12_422], vec![dxgi::Y216], (1, 0)),
        (3, 8) => (vec![profile::HEVC_MAIN_444, profile::HEVC_MAIN10_444], vec![dxgi::AYUV, dxgi::Y410], (0, 0)),
        (3, 9 | 10) => (vec![profile::HEVC_MAIN10_444], vec![dxgi::Y410], (0, 0)),
        (3, 11 | 12) => (vec![profile::HEVC_MAIN12_444], vec![dxgi::Y416], (0, 0)),
        _ => return Err(Error::NoDecoder(format!("HEVC {depth}-bit"))),
    };
    let mut colour = sps.colour.unwrap_or(Colour::UNSPECIFIED);
    colour.full_range = sps.full_range.unwrap_or(false) || track_colour.full_range;
    Ok(StreamFormat {
        profiles,
        formats,
        bitstream_raw: 1,
        width: align(sps.width, 64),
        height: align(sps.height, 64),
        visible: sps.visible(),
        surfaces: sps.max_dec_pic_buffering + 2,
        bit_depth: depth,
        chroma_shift,
        colour,
    })
}

impl Codec for Hevc {
    fn name(&self) -> &'static str {
        "HEVC"
    }

    fn send(&mut self, packet: &Packet, steps: &mut Vec<Step>) -> Result<()> {
        // a 4-byte length of 1 can't start a packet: that is an Annex B start code
        let framing = match self.framing {
            Framing::Length(4) if packet.data.starts_with(&[0, 0, 0, 1]) => Framing::AnnexB,
            f => f,
        };
        for unit in nal::units(&packet.data, framing) {
            if unit.len() < 3 {
                continue;
            }
            let kind = (unit[0] >> 1) & 0x3f;
            let layer = ((unit[0] & 1) << 5) | (unit[1] >> 3);
            let temporal_id = (unit[1] & 7).saturating_sub(1);
            if layer != 0 {
                continue;
            }
            match kind {
                nut::VPS | nut::SPS | nut::PPS => {
                    self.finish(steps);
                    self.parameter_set(unit);
                }
                nut::EOS | nut::EOB => {
                    self.finish(steps);
                    self.first = true;
                }
                0..=9 | 16..=21 => {
                    let header =
                        parse_slice_header(&nal::rbsp(unit, 2, Some(2048)), kind, temporal_id, &self.sps, &self.pps)
                            .or_else(|| {
                                parse_slice_header(&nal::rbsp(unit, 2, None), kind, temporal_id, &self.sps, &self.pps)
                            });
                    let Some(header) = header else {
                        tracing::debug!("HEVC: a slice header that can't be read, skipped");
                        continue;
                    };
                    if header.first_slice_segment_in_pic {
                        self.finish(steps);
                        if self.need_irap {
                            if !header.is_irap() {
                                continue;
                            }
                            self.need_irap = false;
                        }
                        self.building = Some(Building {
                            header: header.clone(),
                            bitstream: Bitstream::default(),
                            slices: Vec::new(),
                            all_intra: true,
                            pts: packet.pts,
                            duration: packet.duration,
                        });
                    }
                    let Some(b) = self.building.as_mut() else { continue };
                    if !header.dependent {
                        b.all_intra &= header.slice_type == 2;
                    }
                    let (at, len) = b.bitstream.push_nal(unit);
                    b.slices.push(SliceShort {
                        bs_nal_unit_data_location: at,
                        slice_bytes_in_buffer: len,
                        w_bad_slice_chopping: 0,
                    });
                }
                nut::AUD => self.finish(steps),
                _ => {}
            }
        }
        self.finish(steps);
        Ok(())
    }

    fn flush(&mut self, steps: &mut Vec<Step>) {
        self.finish(steps);
        self.output_all(steps);
    }

    fn initial_format(&self) -> Option<StreamFormat> {
        self.sps.values().next().and_then(|s| stream_format(s, self.track_colour).ok())
    }

    fn reset(&mut self) {
        self.building = None;
        self.dpb.clear();
        self.surfaces.clear();
        self.prev_tid0 = (0, 0);
        self.first = true;
        self.skip_rasl = false;
        self.need_irap = true;
    }
}
