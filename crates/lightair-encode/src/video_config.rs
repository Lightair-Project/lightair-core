//! Configuration records of the video codecs the writers take without parsing a bitstream:
//! AV1's `av1C` and VP9's `vpcC`. The encoder that makes the stream knows the parameters;
//! these put them in the records' layouts.

use crate::format::Color;

/// What `av1C` says about the stream (AV1 ISOBMFF binding §2.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Av1Params {
    /// 0 Main, 1 High, 2 Professional.
    pub profile: u8,
    /// `seq_level_idx_0` (the sequence header's first operating point).
    pub level: u8,
    /// The high tier.
    pub high_tier: bool,
    /// Bits of a sample: 8, 10 or 12.
    pub bit_depth: u8,
    pub monochrome: bool,
    /// Chroma planes are half the width and half the height (4:2:0), or half the width only
    /// (4:2:2): `(1, 1)` and `(1, 0)`; `(0, 0)` for 4:4:4.
    pub subsampling_x: bool,
    pub subsampling_y: bool,
}

impl Av1Params {
    /// 8-bit 4:2:0 Main profile at `level`.
    pub fn main(level: u8) -> Av1Params {
        Av1Params {
            profile: 0,
            level,
            high_tier: false,
            bit_depth: 8,
            monochrome: false,
            subsampling_x: true,
            subsampling_y: true,
        }
    }
}

/// The `av1C` record: four bytes of parameters, then `sequence_header_obu` (the stream's
/// sequence header OBU, with its header and size field) as the configuration OBU. Matroska's
/// CodecPrivate is the same record.
pub fn av1_config(p: &Av1Params, sequence_header_obu: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + sequence_header_obu.len());
    out.push(0x81); // marker and version 1
    out.push((p.profile << 5) | (p.level & 0x1F));
    out.push(
        ((p.high_tier as u8) << 7)
            | (((p.bit_depth >= 10) as u8) << 6)
            | (((p.bit_depth == 12) as u8) << 5)
            | ((p.monochrome as u8) << 4)
            | ((p.subsampling_x as u8) << 3)
            | ((p.subsampling_y as u8) << 2),
    );
    out.push(0);
    out.extend_from_slice(sequence_header_obu);
    out
}

/// How VP9's chroma is sampled (`vpcC`'s `chromaSubsampling`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Vp9Chroma {
    /// 4:2:0 with the chroma sited at the left edge, vertically between rows.
    Yuv420,
    /// 4:2:0 with the chroma sited with the luma.
    Yuv420Colocated,
    Yuv422,
    Yuv444,
}

/// The `vpcC` record's contents after the box header: version 1, flags 0 and the parameters
/// (VP Codec ISO Media File Format Binding §2.2). `profile` is VP9's 0–3, `level` its level
/// ×10 (31 for 3.1; 0 when unknown).
pub fn vp9_config(profile: u8, level: u8, bit_depth: u8, chroma: Vp9Chroma, color: &Color) -> Vec<u8> {
    let chroma = match chroma {
        Vp9Chroma::Yuv420 => 0,
        Vp9Chroma::Yuv420Colocated => 1,
        Vp9Chroma::Yuv422 => 2,
        Vp9Chroma::Yuv444 => 3,
    };
    let mut out = vec![1, 0, 0, 0, profile, level];
    out.push((bit_depth << 4) | (chroma << 1) | color.full_range as u8);
    out.push(color.primaries as u8);
    out.push(color.transfer as u8);
    out.push(color.matrix as u8);
    out.extend_from_slice(&0u16.to_be_bytes()); // no codec initialization data
    out
}
