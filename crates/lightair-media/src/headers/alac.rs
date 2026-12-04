//! ALAC: the ALACSpecificConfig ("magic cookie") from Apple's published ALAC format
//! description.

/// An ALACSpecificConfig.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlacConfig {
    /// Samples per packet (4096 by default).
    pub frame_length: u32,
    pub bit_depth: u8,
    pub channels: u8,
    pub max_frame_bytes: u32,
    pub avg_bitrate: u32,
    pub rate: u32,
}

/// The cookie's length without the optional channel layout.
pub const CONFIG_LEN: usize = 24;

/// Parses an ALACSpecificConfig; skips a leading `frma`/`alac` atom wrapper as QuickTime
/// sometimes stores it.
pub fn parse_alac(mut d: &[u8]) -> Option<AlacConfig> {
    // Wrapped: [size]['frma']['alac'] [size]['alac'][version/flags] config.
    if d.len() >= 12 && &d[4..8] == b"frma" {
        d = d.get(12..)?;
    }
    if d.len() >= 12 && &d[4..8] == b"alac" {
        d = d.get(12..)?;
    }
    if d.len() < CONFIG_LEN {
        return None;
    }
    Some(AlacConfig {
        frame_length: u32::from_be_bytes([d[0], d[1], d[2], d[3]]),
        bit_depth: d[5],
        channels: d[9],
        max_frame_bytes: u32::from_be_bytes([d[12], d[13], d[14], d[15]]),
        avg_bitrate: u32::from_be_bytes([d[16], d[17], d[18], d[19]]),
        rate: u32::from_be_bytes([d[20], d[21], d[22], d[23]]),
    })
}
