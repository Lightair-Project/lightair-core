//! HEVC: the `hvcC` and `lhvC` configuration records (ISO/IEC 14496-15 §8.3.3, §9.6.3) and the
//! sequence parameter set with its VUI (ITU-T H.265 §7.3.2.2, Annex E).

use bytes::Bytes;

use super::bits::{BitReader, unescape_rbsp};
use crate::packet::Colour;
use crate::time::Rational;

/// NAL unit types of the parameter sets.
pub const NAL_VPS: u8 = 32;
pub const NAL_SPS: u8 = 33;
pub const NAL_PPS: u8 = 34;

/// One array of NAL units in an `hvcC` or `lhvC` record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NalArray {
    pub complete: bool,
    pub nal_type: u8,
    /// NAL units with their two-byte NAL header.
    pub units: Vec<Bytes>,
}

/// An `hvcC` record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HvcConfig {
    pub profile_space: u8,
    pub tier: bool,
    pub profile: u8,
    pub compatibility: u32,
    pub constraints: u64,
    pub level: u8,
    /// 0 monochrome, 1 4:2:0, 2 4:2:2, 3 4:4:4.
    pub chroma_format: u8,
    pub bit_depth_luma: u8,
    pub bit_depth_chroma: u8,
    /// Average frame rate in frames per 256 seconds (0: not said).
    pub avg_frame_rate: u16,
    pub temporal_layers: u8,
    pub nal_length_size: u8,
    pub arrays: Vec<NalArray>,
}

impl HvcConfig {
    /// The NAL units of one type (VPS, SPS, PPS, SEI).
    pub fn units(&self, nal_type: u8) -> impl Iterator<Item = &Bytes> {
        self.arrays.iter().filter(move |a| a.nal_type == nal_type).flat_map(|a| a.units.iter())
    }
}

/// Parses an `hvcC` payload (without its box header).
pub fn parse_hvcc(data: &[u8]) -> Option<HvcConfig> {
    if data.len() < 23 {
        return None;
    }
    let mut constraints = 0u64;
    for &b in &data[6..12] {
        constraints = (constraints << 8) | b as u64;
    }
    let (arrays, _) = nal_arrays(data, 22)?;
    Some(HvcConfig {
        profile_space: data[1] >> 6,
        tier: data[1] & 0x20 != 0,
        profile: data[1] & 0x1f,
        compatibility: u32::from_be_bytes([data[2], data[3], data[4], data[5]]),
        constraints,
        level: data[12],
        chroma_format: data[16] & 3,
        bit_depth_luma: (data[17] & 7) + 8,
        bit_depth_chroma: (data[18] & 7) + 8,
        avg_frame_rate: u16::from_be_bytes([data[19], data[20]]),
        temporal_layers: (data[21] >> 3) & 7,
        nal_length_size: (data[21] & 3) + 1,
        arrays,
    })
}

/// An `lhvC` record: the layered (alpha or second view) part of a multi-layer HEVC stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LhvcConfig {
    pub temporal_layers: u8,
    pub nal_length_size: u8,
    pub arrays: Vec<NalArray>,
}

/// Parses an `lhvC` payload (without its box header).
pub fn parse_lhvc(data: &[u8]) -> Option<LhvcConfig> {
    if data.len() < 6 || data[0] != 1 {
        return None;
    }
    let (arrays, _) = nal_arrays(data, 5)?;
    Some(LhvcConfig { temporal_layers: (data[4] >> 3) & 7, nal_length_size: (data[4] & 3) + 1, arrays })
}

fn nal_arrays(data: &[u8], at: usize) -> Option<(Vec<NalArray>, usize)> {
    let n = *data.get(at)? as usize;
    let mut p = at + 1;
    let mut arrays = Vec::with_capacity(n.min(16));
    for _ in 0..n {
        let head = *data.get(p)?;
        let count = u16::from_be_bytes([*data.get(p + 1)?, *data.get(p + 2)?]) as usize;
        p += 3;
        let mut units = Vec::with_capacity(count.min(16));
        for _ in 0..count {
            let len = u16::from_be_bytes([*data.get(p)?, *data.get(p + 1)?]) as usize;
            units.push(Bytes::copy_from_slice(data.get(p + 2..p + 2 + len)?));
            p += 2 + len;
        }
        arrays.push(NalArray { complete: head & 0x80 != 0, nal_type: head & 0x3f, units });
    }
    Some((arrays, p))
}

/// What a sequence parameter set says that a player needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sps {
    /// `nuh_layer_id` of the SPS's NAL header (non-zero for an alpha or second-view layer).
    pub layer: u8,
    pub profile: u8,
    pub tier: bool,
    pub level: u8,
    /// 0 monochrome, 1 4:2:0, 2 4:2:2, 3 4:4:4.
    pub chroma_format: u8,
    pub bit_depth_luma: u8,
    pub bit_depth_chroma: u8,
    /// The picture's size after the conformance window.
    pub width: u32,
    pub height: u32,
    /// `sps_max_num_reorder_pics` of the highest sub-layer.
    pub max_num_reorder_pics: u32,
    pub max_dec_pic_buffering: u32,
    pub sample_aspect: Option<Rational>,
    pub colour: Option<Colour>,
    pub full_range: Option<bool>,
    pub frame_rate: Option<Rational>,
}

/// Parses an SPS NAL unit (with its two-byte NAL header, escaped as stored). Multi-layer SPSs
/// (`nuh_layer_id > 0` with `sps_ext_or_max_sub_layers_minus1 == 7`) that take their format
/// from another layer are read as far as they state it.
pub fn parse_sps(nal: &[u8]) -> Option<Sps> {
    if nal.len() < 4 || (nal[0] >> 1) & 0x3f != NAL_SPS {
        return None;
    }
    let layer = ((nal[0] & 1) << 5) | (nal[1] >> 3);
    let rbsp = unescape_rbsp(&nal[2..]);
    let mut r = BitReader::new(&rbsp);
    r.skip(4)?; // sps_video_parameter_set_id
    let max_sub_layers_minus1 = r.u8(3)?;
    let multilayer_ext = layer != 0 && max_sub_layers_minus1 == 7;
    let mut sps = Sps {
        layer,
        profile: 0,
        tier: false,
        level: 0,
        chroma_format: 1,
        bit_depth_luma: 8,
        bit_depth_chroma: 8,
        width: 0,
        height: 0,
        max_num_reorder_pics: 0,
        max_dec_pic_buffering: 0,
        sample_aspect: None,
        colour: None,
        full_range: None,
        frame_rate: None,
    };
    let sub_layers = if multilayer_ext { 0 } else { max_sub_layers_minus1 };
    if !multilayer_ext {
        r.bit()?; // sps_temporal_id_nesting_flag
        profile_tier_level(&mut r, sub_layers, &mut sps)?;
    }
    r.ue()?; // sps_seq_parameter_set_id
    if multilayer_ext {
        if r.bit()? {
            // update_rep_format_flag: sps_rep_format_idx, the format lives in the VPS.
            r.u8(8)?;
        }
        // The rest is inferred from the VPS; what follows here can't be read without it.
        return Some(sps);
    }
    let chroma = r.ue()?;
    if chroma > 3 {
        return None;
    }
    sps.chroma_format = chroma as u8;
    if chroma == 3 {
        r.bit()?;
    }
    let mut width = r.ue()? as u64;
    let mut height = r.ue()? as u64;
    if r.bit()? {
        let (l, rt, t, b) = (r.ue()? as u64, r.ue()? as u64, r.ue()? as u64, r.ue()? as u64);
        let (sw, sh) = match chroma {
            1 => (2, 2),
            2 => (2, 1),
            _ => (1, 1),
        };
        width = width.saturating_sub((l + rt) * sw);
        height = height.saturating_sub((t + b) * sh);
    }
    sps.width = width.min(u32::MAX as u64) as u32;
    sps.height = height.min(u32::MAX as u64) as u32;
    let dl = r.ue()? + 8;
    let dc = r.ue()? + 8;
    if dl > 16 || dc > 16 {
        return None;
    }
    sps.bit_depth_luma = dl as u8;
    sps.bit_depth_chroma = dc as u8;
    let log2_max_poc_lsb = r.ue()? + 4;
    if log2_max_poc_lsb > 16 {
        return None;
    }
    let ordering_all = r.bit()?;
    let first = if ordering_all { 0 } else { sub_layers };
    for _ in first..=sub_layers {
        sps.max_dec_pic_buffering = r.ue()?.saturating_add(1);
        sps.max_num_reorder_pics = r.ue()?;
        r.ue()?;
    }
    for _ in 0..6 {
        r.ue()?;
    }
    if r.bit()? && r.bit()? {
        scaling_list_data(&mut r)?;
    }
    r.bit()?; // amp_enabled_flag
    r.bit()?; // sample_adaptive_offset_enabled_flag
    if r.bit()? {
        r.skip(8)?;
        r.ue()?;
        r.ue()?;
        r.bit()?;
    }
    let n_sets = r.ue()?;
    if n_sets > 64 {
        return None;
    }
    let mut delta_pocs = Vec::with_capacity(n_sets as usize);
    for i in 0..n_sets as usize {
        let n = st_ref_pic_set(&mut r, i, &delta_pocs)?;
        delta_pocs.push(n);
    }
    if r.bit()? {
        let n = r.ue()?;
        if n > 32 {
            return None;
        }
        for _ in 0..n {
            r.skip(log2_max_poc_lsb as usize + 1)?;
        }
    }
    r.bit()?; // sps_temporal_mvp_enabled_flag
    r.bit()?; // strong_intra_smoothing_enabled_flag
    if r.bit().unwrap_or(false) {
        let _ = parse_vui(&mut r, &mut sps);
    }
    Some(sps)
}

fn profile_tier_level(r: &mut BitReader, sub_layers: u8, sps: &mut Sps) -> Option<()> {
    r.skip(2)?;
    sps.tier = r.bit()?;
    sps.profile = r.u8(5)?;
    r.skip(32 + 48)?;
    sps.level = r.u8(8)?;
    let mut present = [(false, false); 8];
    for p in present.iter_mut().take(sub_layers as usize) {
        *p = (r.bit()?, r.bit()?);
    }
    if sub_layers > 0 {
        r.skip(2 * (8 - sub_layers as usize))?;
    }
    for &(profile, level) in present.iter().take(sub_layers as usize) {
        if profile {
            r.skip(88)?;
        }
        if level {
            r.skip(8)?;
        }
    }
    Some(())
}

fn scaling_list_data(r: &mut BitReader) -> Option<()> {
    for size_id in 0..4 {
        let step = if size_id == 3 { 3 } else { 1 };
        let mut matrix = 0;
        while matrix < 6 {
            if !r.bit()? {
                r.ue()?;
            } else {
                let coefs = 64.min(1 << (4 + (size_id << 1)));
                if size_id > 1 {
                    r.se()?;
                }
                for _ in 0..coefs {
                    r.se()?;
                }
            }
            matrix += step;
        }
    }
    Some(())
}

/// Reads `st_ref_pic_set(idx)` and returns its `NumDeltaPocs`.
fn st_ref_pic_set(r: &mut BitReader, idx: usize, delta_pocs: &[u32]) -> Option<u32> {
    let inter = idx != 0 && r.bit()?;
    if inter {
        r.bit()?; // delta_rps_sign
        r.ue()?; // abs_delta_rps_minus1
        let reference = *delta_pocs.get(idx - 1)?;
        let mut n = 0;
        for _ in 0..=reference {
            let used = r.bit()?;
            let use_delta = if used { true } else { r.bit()? };
            if use_delta {
                n += 1;
            }
        }
        Some(n)
    } else {
        let neg = r.ue()?;
        let pos = r.ue()?;
        if neg > 16 || pos > 16 {
            return None;
        }
        for _ in 0..neg + pos {
            r.ue()?;
            r.bit()?;
        }
        Some(neg + pos)
    }
}

fn parse_vui(r: &mut BitReader, sps: &mut Sps) -> Option<()> {
    if r.bit()? {
        let idc = r.u8(8)?;
        if idc == 255 {
            let (w, h) = (r.u32(16)?, r.u32(16)?);
            if w > 0 && h > 0 {
                sps.sample_aspect = Some(Rational::new(w, h));
            }
        } else {
            sps.sample_aspect = super::h264::aspect_ratio(idc);
        }
    }
    if r.bit()? {
        r.bit()?;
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
    r.skip(3)?; // neutral_chroma_indication, field_seq, frame_field_info_present
    if r.bit()? {
        for _ in 0..4 {
            r.ue()?;
        }
    }
    if r.bit()? {
        let units = r.u32(32)?;
        let scale = r.u32(32)?;
        if units > 0 && scale > 0 {
            sps.frame_rate = Some(super::reduce(scale as u64, units as u64));
        }
    }
    Some(())
}
