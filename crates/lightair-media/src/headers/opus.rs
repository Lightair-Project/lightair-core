//! Opus: the `dOps` box (Encapsulation of Opus in ISO Base Media File Format §4.3.2) and the
//! `OpusHead` header it stands for (RFC 7845 §5.1).

/// An Opus identification header's fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpusHead {
    pub channels: u8,
    /// Samples at 48 kHz to drop from the decoder's output at the start.
    pub pre_skip: u16,
    /// The original input's rate (informational; Opus always decodes at 48 kHz here).
    pub input_rate: u32,
    /// Q7.8 dB.
    pub output_gain: i16,
    pub mapping_family: u8,
    /// Stream count, coupled count and channel mapping, for mapping families other than 0.
    pub mapping: Option<(u8, u8, Vec<u8>)>,
}

impl OpusHead {
    /// The 19-byte (or longer) `OpusHead` packet, little-endian, version 1.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut v = Vec::with_capacity(21 + self.channels as usize);
        v.extend_from_slice(b"OpusHead");
        v.push(1);
        v.push(self.channels);
        v.extend_from_slice(&self.pre_skip.to_le_bytes());
        v.extend_from_slice(&self.input_rate.to_le_bytes());
        v.extend_from_slice(&self.output_gain.to_le_bytes());
        v.push(self.mapping_family);
        if let Some((streams, coupled, map)) = &self.mapping {
            v.push(*streams);
            v.push(*coupled);
            v.extend_from_slice(map);
        }
        v
    }
}

/// Parses a `dOps` payload (big-endian, without its box header).
pub fn parse_dops(d: &[u8]) -> Option<OpusHead> {
    if d.len() < 11 {
        return None;
    }
    let channels = d[1];
    let family = d[10];
    let mapping = if family != 0 {
        let map = d.get(13..13 + channels as usize)?;
        Some((d[11], d[12], map.to_vec()))
    } else {
        None
    };
    Some(OpusHead {
        channels,
        pre_skip: u16::from_be_bytes([d[2], d[3]]),
        input_rate: u32::from_be_bytes([d[4], d[5], d[6], d[7]]),
        output_gain: i16::from_be_bytes([d[8], d[9]]),
        mapping_family: family,
        mapping,
    })
}

/// Parses an `OpusHead` packet (as in Ogg and Matroska `CodecPrivate`).
pub fn parse_opus_head(d: &[u8]) -> Option<OpusHead> {
    if d.len() < 19 || &d[..8] != b"OpusHead" {
        return None;
    }
    let channels = d[9];
    let family = d[18];
    let mapping = if family != 0 {
        let map = d.get(21..21 + channels as usize)?;
        Some((d[19], d[20], map.to_vec()))
    } else {
        None
    };
    Some(OpusHead {
        channels,
        pre_skip: u16::from_le_bytes([d[10], d[11]]),
        input_rate: u32::from_le_bytes([d[12], d[13], d[14], d[15]]),
        output_gain: i16::from_le_bytes([d[16], d[17]]),
        mapping_family: family,
        mapping,
    })
}

/// A `dOps` payload as the `OpusHead` packet decoders take.
pub fn dops_to_opus_head(d: &[u8]) -> Option<Vec<u8>> {
    parse_dops(d).map(|h| h.to_bytes())
}
