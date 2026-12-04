//! AV1: the `av1C` record (AV1 Codec ISO Media File Format Binding §2.3) and the sequence header
//! OBU (AV1 Bitstream & Decoding Process §5.5).

use bytes::Bytes;

use super::bits::{BitReader, leb128};
use crate::packet::Colour;

/// An `av1C` record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Av1Config {
    pub profile: u8,
    pub level: u8,
    pub tier: bool,
    pub high_bitdepth: bool,
    pub twelve_bit: bool,
    pub monochrome: bool,
    pub subsampling_x: bool,
    pub subsampling_y: bool,
    pub chroma_sample_position: u8,
    pub initial_presentation_delay: Option<u8>,
    /// The configuration OBUs (a sequence header, metadata), as stored.
    pub config_obus: Bytes,
}

impl Av1Config {
    pub fn bit_depth(&self) -> u8 {
        match (self.high_bitdepth, self.twelve_bit) {
            (true, true) => 12,
            (true, false) => 10,
            _ => 8,
        }
    }
}

/// Parses an `av1C` payload (without its box header).
pub fn parse_av1c(data: &[u8]) -> Option<Av1Config> {
    if data.len() < 4 || data[0] & 0x80 == 0 {
        return None;
    }
    Some(Av1Config {
        profile: data[1] >> 5,
        level: data[1] & 0x1f,
        tier: data[2] & 0x80 != 0,
        high_bitdepth: data[2] & 0x40 != 0,
        twelve_bit: data[2] & 0x20 != 0,
        monochrome: data[2] & 0x10 != 0,
        subsampling_x: data[2] & 0x08 != 0,
        subsampling_y: data[2] & 0x04 != 0,
        chroma_sample_position: data[2] & 3,
        initial_presentation_delay: if data[3] & 0x10 != 0 { Some((data[3] & 0x0f) + 1) } else { None },
        config_obus: Bytes::copy_from_slice(&data[4..]),
    })
}

/// What a sequence header says that a player needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SequenceHeader {
    pub profile: u8,
    pub still_picture: bool,
    pub max_width: u32,
    pub max_height: u32,
    pub bit_depth: u8,
    pub monochrome: bool,
    pub subsampling_x: bool,
    pub subsampling_y: bool,
    /// Colour as H.273 code points (the AV1 spec uses the same numbers).
    pub colour: Colour,
    pub film_grain: bool,
}

/// The OBU type of a sequence header.
pub const OBU_SEQUENCE_HEADER: u8 = 1;

/// Finds the sequence header among OBUs (each with a size field, as in `av1C` and samples) and
/// parses it.
pub fn find_sequence_header(mut obus: &[u8]) -> Option<SequenceHeader> {
    while !obus.is_empty() {
        let head = obus[0];
        let kind = (head >> 3) & 0xf;
        let ext = head & 4 != 0;
        let has_size = head & 2 != 0;
        let mut p = 1 + ext as usize;
        let size = if has_size {
            let (s, n) = leb128(obus.get(p..)?)?;
            p += n;
            usize::try_from(s).ok()?
        } else {
            obus.len().checked_sub(p)?
        };
        let payload = obus.get(p..p.checked_add(size)?)?;
        if kind == OBU_SEQUENCE_HEADER {
            return parse_sequence_header(payload);
        }
        obus = &obus[p + size..];
    }
    None
}

/// Parses a sequence header OBU's payload (after its OBU header and size).
pub fn parse_sequence_header(payload: &[u8]) -> Option<SequenceHeader> {
    let mut r = BitReader::new(payload);
    let profile = r.u8(3)?;
    let still_picture = r.bit()?;
    let reduced = r.bit()?;
    if reduced {
        r.skip(5)?;
    } else {
        let timing = r.bit()?;
        let mut decoder_model = false;
        let mut buffer_delay_len = 0;
        if timing {
            r.skip(64)?;
            if r.bit()? {
                r.uvlc()?;
            }
            decoder_model = r.bit()?;
            if decoder_model {
                buffer_delay_len = r.u32(5)? + 1;
                r.skip(32 + 10)?;
            }
        }
        let initial_display_delay = r.bit()?;
        let ops = r.u8(5)? + 1;
        for _ in 0..ops {
            r.skip(12)?;
            let level = r.u8(5)?;
            if level > 7 {
                r.bit()?;
            }
            if decoder_model && r.bit()? {
                r.skip(2 * buffer_delay_len as usize + 1)?;
            }
            if initial_display_delay && r.bit()? {
                r.skip(4)?;
            }
        }
    }
    let wbits = r.u32(4)? + 1;
    let hbits = r.u32(4)? + 1;
    let max_width = r.u32(wbits)?.saturating_add(1);
    let max_height = r.u32(hbits)?.saturating_add(1);
    if !reduced && r.bit()? {
        r.skip(7)?;
    }
    r.skip(3)?; // use_128x128_superblock, enable_filter_intra, enable_intra_edge_filter
    if !reduced {
        r.skip(4)?; // interintra, masked compound, warped motion, dual filter
        let order_hint = r.bit()?;
        if order_hint {
            r.skip(2)?;
        }
        let force_screen_content = if r.bit()? { 2 } else { r.u8(1)? };
        if force_screen_content > 0 && !r.bit()? {
            r.skip(1)?;
        }
        if order_hint {
            r.skip(3)?;
        }
    }
    r.skip(3)?; // superres, cdef, restoration
    // color_config()
    let high = r.bit()?;
    let bit_depth = if profile == 2 && high {
        if r.bit()? { 12 } else { 10 }
    } else if high {
        10
    } else {
        8
    };
    let monochrome = if profile == 1 { false } else { r.bit()? };
    let (mut p, mut t, mut m) = (2u8, 2u8, 2u8);
    if r.bit()? {
        p = r.u8(8)?;
        t = r.u8(8)?;
        m = r.u8(8)?;
    }
    let (full, sx, sy);
    if monochrome {
        full = r.bit()?;
        (sx, sy) = (true, true);
    } else if p == 1 && t == 13 && m == 0 {
        full = true;
        (sx, sy) = (false, false);
    } else {
        full = r.bit()?;
        (sx, sy) = match profile {
            0 => (true, true),
            1 => (false, false),
            _ => {
                if bit_depth == 12 {
                    let x = r.bit()?;
                    (x, if x { r.bit()? } else { false })
                } else {
                    (true, false)
                }
            }
        };
        if sx && sy {
            r.skip(2)?;
        }
    }
    if !monochrome {
        let _ = r.bit(); // separate_uv_delta_q
    }
    let film_grain = r.bit().unwrap_or(false);
    Some(SequenceHeader {
        profile,
        still_picture,
        max_width,
        max_height,
        bit_depth,
        monochrome,
        subsampling_x: sx,
        subsampling_y: sy,
        colour: Colour { primaries: p, transfer: t, matrix: m, full_range: full },
        film_grain,
    })
}
