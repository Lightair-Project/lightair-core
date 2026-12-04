//! VP8 and VP9: the `vpcC` record (VP Codec ISO Media File Format Binding §2.2).

use crate::packet::Colour;

/// A `vpcC` record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VpConfig {
    pub profile: u8,
    pub level: u8,
    pub bit_depth: u8,
    /// 0 4:2:0 vertical siting, 1 4:2:0 colocated, 2 4:2:2, 3 4:4:4.
    pub chroma_subsampling: u8,
    pub colour: Colour,
}

impl VpConfig {
    /// log2 chroma subsampling, as [`crate::packet::VideoInfo::chroma_shift`].
    pub fn chroma_shift(&self) -> (u8, u8) {
        match self.chroma_subsampling {
            2 => (1, 0),
            3 => (0, 0),
            _ => (1, 1),
        }
    }
}

/// Parses a `vpcC` payload: the full box's version and flags, then the record.
pub fn parse_vpcc(data: &[u8]) -> Option<VpConfig> {
    let version = *data.first()?;
    let d = data.get(4..)?;
    if version >= 1 {
        if d.len() < 8 {
            return None;
        }
        Some(VpConfig {
            profile: d[0],
            level: d[1],
            bit_depth: d[2] >> 4,
            chroma_subsampling: (d[2] >> 1) & 7,
            colour: Colour { primaries: d[3], transfer: d[4], matrix: d[5], full_range: d[2] & 1 != 0 },
        })
    } else {
        // Version 0: bitDepth(4) colorSpace(4) chromaSubsampling(4) transferFunction(4)
        // videoFullRangeFlag(1).
        if d.len() < 5 {
            return None;
        }
        let (matrix, primaries) = match d[2] & 0xf {
            1 | 3 => (6, 6), // BT.601, SMPTE 170M
            2 => (1, 1),     // BT.709
            4 => (7, 7),     // SMPTE 240M
            5 => (9, 9),     // BT.2020 non-constant
            6 => (10, 9),    // BT.2020 constant
            7 => (0, 1),     // sRGB (identity matrix)
            _ => (2, 2),
        };
        Some(VpConfig {
            profile: d[0],
            level: d[1],
            bit_depth: d[2] >> 4,
            chroma_subsampling: d[3] >> 4,
            colour: Colour {
                primaries,
                transfer: if d[3] & 0xf == 1 { 16 } else { 2 },
                matrix,
                full_range: d[4] & 0x80 != 0,
            },
        })
    }
}

/// A version 1 `vpcC` payload (the full box's version and flags, then the record) made from a
/// VP9 key frame's uncompressed header (VP9 bitstream specification §6.2), for streams whose
/// container carries no codec configuration (Matroska and WebM). `None` when `frame` isn't the
/// start of a shown or hidden key frame. The level is the smallest whose picture-size limit
/// holds the frame (the frame rate isn't in the header).
pub fn vpcc_from_keyframe(frame: &[u8]) -> Option<Vec<u8>> {
    let mut pos = 0usize;
    let mut bits = |n: usize| -> Option<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            let byte = *frame.get(pos / 8)?;
            v = (v << 1) | ((byte >> (7 - pos % 8)) & 1) as u32;
            pos += 1;
        }
        Some(v)
    };
    if bits(2)? != 2 {
        return None; // frame_marker
    }
    let low = bits(1)?;
    let high = bits(1)?;
    let profile = (high << 1) | low;
    if profile == 3 && bits(1)? != 0 {
        return None; // reserved_zero
    }
    if bits(1)? == 1 {
        return None; // show_existing_frame
    }
    if bits(1)? != 0 {
        return None; // frame_type: not a key frame
    }
    bits(1)?; // show_frame
    bits(1)?; // error_resilient_mode
    if bits(24)? != 0x49_83_42 {
        return None; // frame_sync_code
    }
    // color_config()
    let bit_depth = if profile >= 2 { if bits(1)? == 1 { 12 } else { 10 } } else { 8 };
    let color_space = bits(3)?;
    let (full_range, sub_x, sub_y);
    if color_space != 7 {
        full_range = bits(1)? == 1;
        if profile == 1 || profile == 3 {
            sub_x = bits(1)?;
            sub_y = bits(1)?;
            bits(1)?; // reserved_zero
        } else {
            sub_x = 1;
            sub_y = 1;
        }
    } else {
        full_range = true; // RGB
        if profile == 1 || profile == 3 {
            sub_x = 0;
            sub_y = 0;
            bits(1)?; // reserved_zero
        } else {
            return None; // RGB needs profile 1 or 3
        }
    }
    let width = bits(16)? + 1;
    let height = bits(16)? + 1;
    // chromaSubsampling: 0 4:2:0 (vertical siting), 2 4:2:2, 3 4:4:4, 4 4:4:0
    let chroma = match (sub_x, sub_y) {
        (1, 1) => 0,
        (1, 0) => 2,
        (0, 0) => 3,
        _ => 4,
    };
    // colour primaries, transfer characteristics, matrix coefficients (ISO/IEC 23091-2)
    let (primaries, transfer, matrix) = match color_space {
        1 | 3 => (6, 6, 6),
        2 => (1, 1, 1),
        4 => (7, 7, 7),
        5 => (9, if bit_depth >= 12 { 15 } else { 14 }, 9),
        7 => (1, 13, 0),
        _ => (2, 2, 2),
    };
    // VP9 levels: the largest luma picture each allows
    const LEVELS: [(u8, u32); 14] = [
        (10, 36_864),
        (11, 73_728),
        (20, 122_880),
        (21, 245_760),
        (30, 552_960),
        (31, 983_040),
        (40, 2_228_224),
        (41, 2_228_224),
        (50, 8_912_896),
        (51, 8_912_896),
        (52, 8_912_896),
        (60, 35_651_584),
        (61, 35_651_584),
        (62, 35_651_584),
    ];
    let size = width * height;
    let level = LEVELS.iter().find(|&&(_, max)| size <= max).map_or(62, |l| l.0);
    Some(vec![
        1,
        0,
        0,
        0, // version 1, flags
        profile as u8,
        level,
        ((bit_depth as u8) << 4) | (chroma << 1) | full_range as u8,
        primaries,
        transfer,
        matrix,
        0,
        0, // codecInitializationDataSize
    ])
}
