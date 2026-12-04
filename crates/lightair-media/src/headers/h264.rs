//! H.264: the `avcC` configuration record (ISO/IEC 14496-15 §5.3.3) and the sequence parameter
//! set with its VUI (ITU-T H.264 §7.3.2.1.1, Annex E).

use bytes::Bytes;

use super::bits::{BitReader, unescape_rbsp};
use crate::packet::Colour;
use crate::time::Rational;

/// An `avcC` record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvcConfig {
    pub profile: u8,
    pub compatibility: u8,
    pub level: u8,
    /// Bytes in each NAL unit's length prefix in samples (1, 2 or 4).
    pub nal_length_size: u8,
    /// SPS NAL units, with their NAL header byte.
    pub sps: Vec<Bytes>,
    /// PPS NAL units, with their NAL header byte.
    pub pps: Vec<Bytes>,
    /// From the High-profile extension, when present: chroma_format_idc, luma and chroma bit
    /// depths.
    pub chroma_format: Option<u8>,
    pub bit_depth_luma: Option<u8>,
    pub bit_depth_chroma: Option<u8>,
}

/// Parses an `avcC` payload (without its box header).
pub fn parse_avcc(data: &[u8]) -> Option<AvcConfig> {
    if data.len() < 7 || data[0] != 1 {
        return None;
    }
    let mut cfg = AvcConfig {
        profile: data[1],
        compatibility: data[2],
        level: data[3],
        nal_length_size: (data[4] & 3) + 1,
        sps: Vec::new(),
        pps: Vec::new(),
        chroma_format: None,
        bit_depth_luma: None,
        bit_depth_chroma: None,
    };
    let mut p = 5;
    let n_sps = data[p] & 0x1f;
    p += 1;
    for _ in 0..n_sps {
        let (nal, next) = length_prefixed(data, p)?;
        cfg.sps.push(Bytes::copy_from_slice(nal));
        p = next;
    }
    let n_pps = *data.get(p)?;
    p += 1;
    for _ in 0..n_pps {
        let (nal, next) = length_prefixed(data, p)?;
        cfg.pps.push(Bytes::copy_from_slice(nal));
        p = next;
    }
    if matches!(cfg.profile, 100 | 110 | 122 | 144) && data.len() >= p + 4 {
        cfg.chroma_format = Some(data[p] & 3);
        cfg.bit_depth_luma = Some((data[p + 1] & 7) + 8);
        cfg.bit_depth_chroma = Some((data[p + 2] & 7) + 8);
    }
    Some(cfg)
}

fn length_prefixed(data: &[u8], p: usize) -> Option<(&[u8], usize)> {
    let len = u16::from_be_bytes([*data.get(p)?, *data.get(p + 1)?]) as usize;
    let nal = data.get(p + 2..p + 2 + len)?;
    Some((nal, p + 2 + len))
}

/// What a sequence parameter set says that a player needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sps {
    pub profile: u8,
    pub constraints: u8,
    pub level: u8,
    /// 0 monochrome, 1 4:2:0, 2 4:2:2, 3 4:4:4.
    pub chroma_format: u8,
    pub bit_depth_luma: u8,
    pub bit_depth_chroma: u8,
    /// The picture's size after cropping.
    pub width: u32,
    pub height: u32,
    pub frame_mbs_only: bool,
    /// Sample (pixel) aspect ratio from the VUI.
    pub sample_aspect: Option<Rational>,
    /// Colour from the VUI's video signal type, when it says.
    pub colour: Option<Colour>,
    /// Full range, when the VUI says (even without a colour description).
    pub full_range: Option<bool>,
    /// Frame rate from the VUI timing info (`time_scale / (2 * num_units_in_tick)`).
    pub frame_rate: Option<Rational>,
    /// `max_num_reorder_frames`: frames a decoder holds before output.
    pub max_num_reorder_frames: Option<u32>,
    pub max_dec_frame_buffering: Option<u32>,
}

impl Sps {
    /// How many frames come out of the decoder later than they go in: the VUI's value, 0 for
    /// profiles without B-frames, otherwise `None` (assume the level's maximum).
    pub fn reorder_depth(&self) -> Option<u32> {
        if let Some(n) = self.max_num_reorder_frames {
            return Some(n);
        }
        // Baseline, and the intra-only profiles (constraint_set3 on High profiles).
        let intra = matches!(self.profile, 100 | 110 | 122 | 244 | 44) && self.constraints & 0x10 != 0;
        if self.profile == 66 || intra { Some(0) } else { None }
    }
}

/// Parses an SPS NAL unit (with its one-byte NAL header, escaped as stored).
pub fn parse_sps(nal: &[u8]) -> Option<Sps> {
    if nal.len() < 4 || nal[0] & 0x1f != 7 {
        return None;
    }
    let rbsp = unescape_rbsp(&nal[1..]);
    let mut r = BitReader::new(&rbsp);
    let profile = r.u8(8)?;
    let constraints = r.u8(8)?;
    let level = r.u8(8)?;
    r.ue()?; // seq_parameter_set_id
    let mut chroma_format = 1u32;
    let mut separate_planes = false;
    let mut depth_luma = 8u32;
    let mut depth_chroma = 8u32;
    if matches!(profile, 100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135) {
        chroma_format = r.ue()?;
        if chroma_format > 3 {
            return None;
        }
        if chroma_format == 3 {
            separate_planes = r.bit()?;
        }
        depth_luma = r.ue()? + 8;
        depth_chroma = r.ue()? + 8;
        if depth_luma > 16 || depth_chroma > 16 {
            return None;
        }
        r.bit()?; // qpprime_y_zero_transform_bypass_flag
        if r.bit()? {
            let lists = if chroma_format != 3 { 8 } else { 12 };
            for i in 0..lists {
                if r.bit()? {
                    scaling_list(&mut r, if i < 6 { 16 } else { 64 })?;
                }
            }
        }
    }
    r.ue()?; // log2_max_frame_num_minus4
    match r.ue()? {
        0 => {
            r.ue()?;
        }
        1 => {
            r.bit()?;
            r.se()?;
            r.se()?;
            let n = r.ue()?;
            if n > 255 {
                return None;
            }
            for _ in 0..n {
                r.se()?;
            }
        }
        _ => {}
    }
    r.ue()?; // max_num_ref_frames
    r.bit()?; // gaps_in_frame_num_value_allowed_flag
    let width_mbs = r.ue()? as u64 + 1;
    let height_units = r.ue()? as u64 + 1;
    let frame_mbs_only = r.bit()?;
    if !frame_mbs_only {
        r.bit()?;
    }
    r.bit()?; // direct_8x8_inference_flag
    let mut width = width_mbs * 16;
    let mut height = (2 - frame_mbs_only as u64) * height_units * 16;
    if r.bit()? {
        let (l, rt, t, b) = (r.ue()? as u64, r.ue()? as u64, r.ue()? as u64, r.ue()? as u64);
        let chroma_array = if separate_planes { 0 } else { chroma_format };
        let (sub_w, sub_h) = match chroma_array {
            1 => (2, 2),
            2 => (2, 1),
            _ => (1, 1),
        };
        let (cx, cy) = if chroma_array == 0 {
            (1, 2 - frame_mbs_only as u64)
        } else {
            (sub_w, sub_h * (2 - frame_mbs_only as u64))
        };
        width = width.saturating_sub((l + rt) * cx);
        height = height.saturating_sub((t + b) * cy);
    }
    let mut sps = Sps {
        profile,
        constraints,
        level,
        chroma_format: chroma_format as u8,
        bit_depth_luma: depth_luma as u8,
        bit_depth_chroma: depth_chroma as u8,
        width: width.min(u32::MAX as u64) as u32,
        height: height.min(u32::MAX as u64) as u32,
        frame_mbs_only,
        sample_aspect: None,
        colour: None,
        full_range: None,
        frame_rate: None,
        max_num_reorder_frames: None,
        max_dec_frame_buffering: None,
    };
    if r.bit().unwrap_or(false) {
        // A VUI cut short still gives what it got to.
        let _ = parse_vui(&mut r, &mut sps);
    }
    Some(sps)
}

fn scaling_list(r: &mut BitReader, size: usize) -> Option<()> {
    let mut last = 8i32;
    let mut next = 8i32;
    for _ in 0..size {
        if next != 0 {
            let delta = r.se()?;
            next = (last + delta + 256).rem_euclid(256);
        }
        if next != 0 {
            last = next;
        }
    }
    Some(())
}

/// Table E-1: sample aspect ratios by `aspect_ratio_idc`.
pub(crate) fn aspect_ratio(idc: u8) -> Option<Rational> {
    const T: [(u32, u32); 16] = [
        (1, 1),
        (12, 11),
        (10, 11),
        (16, 11),
        (40, 33),
        (24, 11),
        (20, 11),
        (32, 11),
        (80, 33),
        (18, 11),
        (15, 11),
        (64, 33),
        (160, 99),
        (4, 3),
        (3, 2),
        (2, 1),
    ];
    let (n, d) = *T.get((idc as usize).checked_sub(1)?)?;
    Some(Rational::new(n, d))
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
            sps.sample_aspect = aspect_ratio(idc);
        }
    }
    if r.bit()? {
        r.bit()?; // overscan_appropriate_flag
    }
    if r.bit()? {
        r.skip(3)?; // video_format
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
        let units = r.u32(32)?;
        let scale = r.u32(32)?;
        r.bit()?; // fixed_frame_rate_flag
        if units > 0 && scale > 0 {
            sps.frame_rate = Some(super::reduce(scale as u64, 2 * units as u64));
        }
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
        r.bit()?; // low_delay_hrd_flag
    }
    r.bit()?; // pic_struct_present_flag
    if r.bit()? {
        r.bit()?;
        r.ue()?;
        r.ue()?;
        r.ue()?;
        r.ue()?;
        sps.max_num_reorder_frames = Some(r.ue()?);
        sps.max_dec_frame_buffering = Some(r.ue()?);
    }
    Some(())
}

fn hrd(r: &mut BitReader) -> Option<()> {
    let cpb = r.ue()?;
    if cpb > 31 {
        return None;
    }
    r.skip(8)?;
    for _ in 0..=cpb {
        r.ue()?;
        r.ue()?;
        r.bit()?;
    }
    r.skip(20)
}
