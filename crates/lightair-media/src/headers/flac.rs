//! FLAC: metadata blocks and STREAMINFO (RFC 9639 §8), and the `dfLa` box that carries them in
//! MP4 (Encapsulation of FLAC in ISO Base Media File Format §3.3.2).

/// STREAMINFO.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamInfo {
    pub min_block: u16,
    pub max_block: u16,
    pub rate: u32,
    pub channels: u8,
    pub bits: u8,
    /// 0 when unknown.
    pub total_samples: u64,
}

/// Parses a STREAMINFO block's 34 bytes.
pub fn parse_streaminfo(d: &[u8]) -> Option<StreamInfo> {
    if d.len() < 18 {
        return None;
    }
    let x = u64::from_be_bytes([d[10], d[11], d[12], d[13], d[14], d[15], d[16], d[17]]);
    Some(StreamInfo {
        min_block: u16::from_be_bytes([d[0], d[1]]),
        max_block: u16::from_be_bytes([d[2], d[3]]),
        rate: (x >> 44) as u32,
        channels: ((x >> 41) & 7) as u8 + 1,
        bits: ((x >> 36) & 31) as u8 + 1,
        total_samples: x & 0xF_FFFF_FFFF,
    })
}

/// The STREAMINFO among metadata blocks (with or without the `fLaC` marker in front).
pub fn find_streaminfo(mut d: &[u8]) -> Option<StreamInfo> {
    if d.starts_with(b"fLaC") {
        d = &d[4..];
    }
    while d.len() >= 4 {
        let kind = d[0] & 0x7f;
        let len = u32::from_be_bytes([0, d[1], d[2], d[3]]) as usize;
        let body = d.get(4..4 + len)?;
        if kind == 0 {
            return parse_streaminfo(body);
        }
        if d[0] & 0x80 != 0 {
            break;
        }
        d = &d[4 + len..];
    }
    None
}

/// A `dfLa` payload (version and flags, then metadata blocks) as a FLAC stream header: the
/// `fLaC` marker and the blocks, the last one marked last.
pub fn dfla_to_flac_header(d: &[u8]) -> Option<Vec<u8>> {
    let blocks = d.get(4..)?;
    find_streaminfo(blocks)?;
    let mut v = Vec::with_capacity(4 + blocks.len());
    v.extend_from_slice(b"fLaC");
    v.extend_from_slice(blocks);
    Some(v)
}
