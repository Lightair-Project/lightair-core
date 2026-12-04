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
