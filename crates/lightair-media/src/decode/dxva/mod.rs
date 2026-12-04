//! Video decoding on the GPU through DXVA, the part that doesn't touch the GPU: Lightair reads
//! each codec's headers itself (ITU-T H.264, ITU-T H.265, ISO/IEC 13818-2, the VP9 and AV1
//! bitstream specifications), keeps the decoded picture buffer or reference slots and the
//! reference marking, and fills the picture parameters, quantisation matrices and slice or tile
//! controls Microsoft's DXVA specifications define. The GPU decodes; nothing here decodes a
//! picture.
//!
//! Everything here is plain Rust on every platform (so it can be checked anywhere); the Windows
//! decoder (`decode::windows::d3d11`) runs the [`Step`]s a [`Codec`] gives on
//! `ID3D11VideoDecoder`.
//!
//! - [`Codec`]: packets in, [`Step`]s out: configure the decoder, decode a picture into a
//!   surface, show a surface (in presentation order).
//! - [`h264`], [`hevc`], [`mpeg2`], [`vp9`], [`av1`]: the codecs.
//! - [`structs`]: the DXVA buffers, byte for byte.
//! - [`heif`]: HEIF/HEIC still images: their boxes, tiles and grid (the tiles are HEVC).

use crate::packet::{Codec as CodecId, Colour, Packet, Track};
use crate::{Error, Result};

pub mod av1;
pub mod h264;
pub mod heif;
pub mod hevc;
pub mod mpeg2;
pub mod nal;
pub mod structs;
pub mod vp9;

/// DXGI formats a decoder's surfaces can have (`DXGI_FORMAT` values).
pub mod dxgi {
    pub const AYUV: u32 = 100;
    pub const Y410: u32 = 101;
    pub const Y416: u32 = 102;
    pub const NV12: u32 = 103;
    pub const P010: u32 = 104;
    pub const P016: u32 = 105;
    pub const YUY2: u32 = 107;
    pub const Y210: u32 = 108;
    pub const Y216: u32 = 109;
}

/// Decoder profile GUIDs (`D3D11_DECODER_PROFILE_*`, `DXVA_Mode*`), as `u128` in the order
/// `GUID::from_u128` takes.
pub mod profile {
    pub const H264_VLD_NOFGT: u128 = 0x1b81be68_a0c7_11d3_b984_00c04f2e73c5;
    pub const HEVC_MAIN: u128 = 0x5b11d51b_2f4c_4452_bcc3_09f2a1160cc0;
    pub const HEVC_MAIN10: u128 = 0x107af0e0_ef1a_4d19_aba8_67a163073d13;
    pub const HEVC_MAIN12: u128 = 0x1a72925f_0c2c_4f15_96fb_b17d1473603f;
    pub const HEVC_MAIN10_422: u128 = 0x0bac4fe5_1532_4429_a854_f84de04953db;
    pub const HEVC_MAIN12_422: u128 = 0x55bcac81_f311_4093_a7d0_1cbc0b849bee;
    pub const HEVC_MAIN_444: u128 = 0x4008018f_f537_4b36_98cf_61af8a2c1a33;
    pub const HEVC_MAIN10_EXT: u128 = 0x9cc55490_e37c_4932_8684_4920f9f6409c;
    pub const HEVC_MAIN10_444: u128 = 0x0dabeffa_4458_4602_bc03_0795659d617c;
    pub const HEVC_MAIN12_444: u128 = 0x9798634d_fe9d_48e5_b4da_dbec45b3df01;
    pub const MPEG2_VLD: u128 = 0xee27417f_5e28_4e65_beea_1d26b508adc9;
    pub const MPEG2AND1_VLD: u128 = 0x86695f12_340e_4f04_9fd3_9253dd327460;
    pub const MPEG1_VLD: u128 = 0x6f3ec719_3735_42cc_8063_65cc3cb36616;
    pub const VP9_PROFILE0: u128 = 0x463707f8_a1d0_4585_876d_83aa6d60b89e;
    pub const VP9_10BIT_PROFILE2: u128 = 0xa4c749ef_6ecf_48aa_8448_50a7a1165ff7;
    pub const AV1_PROFILE0: u128 = 0xb8be4ccb_cf53_46ba_8d59_d6b8a6da5d2a;
    pub const AV1_PROFILE1: u128 = 0x6936ff0f_45b1_4163_9cc1_646ef6946108;
    pub const AV1_PROFILE2: u128 = 0x0c5f2aa1_e541_4089_bb7b_98110a19d7c8;
    pub const AV1_12BIT_PROFILE2: u128 = 0x17127009_a00f_4ce1_994e_bf4081f6f3f0;
    pub const AV1_12BIT_PROFILE2_420: u128 = 0x2d80bed6_9cac_4835_9e91_327bbc4f9ee8;
}

/// A rectangle in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// What the decoder must be made for: its profile, its surfaces and the pictures' layout.
#[derive(Debug, Clone, PartialEq)]
pub struct StreamFormat {
    /// Decoder profiles that decode the stream, best first ([`profile`]).
    pub profiles: Vec<u128>,
    /// Surface formats, best first ([`dxgi`]); the first the GPU takes for the chosen profile is
    /// used.
    pub formats: Vec<u32>,
    /// The `ConfigBitstreamRaw` the codec's slice controls need (1: long or MPEG-2 slices and
    /// HEVC's short ones; 2: H.264's short slices), or 0 for any.
    pub bitstream_raw: u16,
    /// Surface size (the coded size, rounded up as the codec needs).
    pub width: u32,
    pub height: u32,
    /// The part of a surface shown.
    pub visible: Rect,
    /// Surfaces the codec uses at once: its picture buffer, the picture being decoded, and one
    /// spare.
    pub surfaces: u32,
    pub bit_depth: u8,
    /// log2 of the chroma subsampling, as [`crate::packet::VideoInfo::chroma_shift`].
    pub chroma_shift: (u8, u8),
    /// The stream's own colour (VUI, sequence display extension), unspecified where not said.
    pub colour: Colour,
}

/// Which DXVA buffer a block of bytes goes into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BufferKind {
    PictureParameters,
    InverseQuantization,
    SliceControl,
    Bitstream,
    FilmGrain,
}

/// One picture for the GPU: `DecoderBeginFrame` on `surface`, the buffers, `DecoderEndFrame`.
#[derive(Debug, Clone, PartialEq)]
pub struct DecodeJob {
    /// The surface (an index into the decoder's texture array) decoded into.
    pub surface: u8,
    /// The buffers, in the order they're submitted. The bitstream is padded to a multiple of
    /// 128 bytes.
    pub buffers: Vec<(BufferKind, Vec<u8>)>,
    /// Macroblocks (coding tree blocks for HEVC) in the picture: what the slice control and
    /// bitstream buffers' `NumMBsInBuffer` says.
    pub mbs: u32,
}

/// A decoded picture to hand out, in presentation order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Shown {
    pub surface: u8,
    /// The presentation time and duration of the packet the picture came in, in the track's
    /// timebase.
    pub pts: i64,
    pub duration: i64,
}

/// What a codec asks of the GPU, in order.
#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    /// (Re)make the decoder and its surfaces. Every surface shown before this step has been
    /// shown; none is referenced after it.
    Configure(StreamFormat),
    Decode(DecodeJob),
    /// Copy the surface out and hand it on: it may be decoded into again by a later step.
    Show(Shown),
}

/// A codec's header parsing and picture management for DXVA decoding.
pub trait Codec: Send {
    /// Its name, for logs ("H.264").
    fn name(&self) -> &'static str;
    /// Takes one packet (decode order) and adds what the GPU must do for it.
    fn send(&mut self, packet: &Packet, steps: &mut Vec<Step>) -> Result<()>;
    /// The end of the stream: every picture still held is shown.
    fn flush(&mut self, steps: &mut Vec<Step>);
    /// Forgets every picture, for a seek: decoding starts again at the next random access point.
    fn reset(&mut self);
    /// The decoder the stream needs, when the track's configuration record already says (so it
    /// can be made, or refused, before the first packet).
    fn initial_format(&self) -> Option<StreamFormat> {
        None
    }
}

/// The DXVA codec for a track, when Lightair drives the GPU's decoder for it.
pub fn codec(track: &Track) -> Result<Box<dyn Codec>> {
    match track.codec {
        CodecId::H264 => Ok(Box::new(h264::H264::new(track)?)),
        CodecId::Hevc => Ok(Box::new(hevc::Hevc::new(track)?)),
        CodecId::Mpeg2 => Ok(Box::new(mpeg2::Mpeg2::new(track)?)),
        CodecId::Vp9 => Ok(Box::new(vp9::Vp9::new(track)?)),
        CodecId::Av1 => Ok(Box::new(av1::Av1::new(track)?)),
        _ => Err(Error::NoDecoder(track.codec.name())),
    }
}

/// The surfaces a codec has in use, by index.
#[derive(Debug, Clone, Default)]
pub struct Surfaces {
    count: u32,
    used: u128,
}

impl Surfaces {
    pub fn new(count: u32) -> Surfaces {
        Surfaces { count: count.min(127), used: 0 }
    }

    pub fn count(&self) -> u32 {
        self.count
    }

    /// A free surface, now in use.
    pub fn take(&mut self) -> Option<u8> {
        let i = (0..self.count).find(|&i| self.used & (1 << i) == 0)?;
        self.used |= 1 << i;
        Some(i as u8)
    }

    pub fn free(&mut self, i: u8) {
        self.used &= !(1u128 << (i as u32 & 127));
    }

    pub fn clear(&mut self) {
        self.used = 0;
    }
}

/// Builds a DXVA bitstream buffer: NAL units with 3-byte start codes, then zeros to a multiple
/// of 128 bytes.
#[derive(Debug, Default)]
pub struct Bitstream {
    pub data: Vec<u8>,
}

impl Bitstream {
    /// Adds a NAL unit after a start code; returns where its start code begins and how many
    /// bytes the start code and unit take.
    pub fn push_nal(&mut self, nal: &[u8]) -> (u32, u32) {
        let at = self.data.len() as u32;
        self.data.extend_from_slice(&[0, 0, 1]);
        self.data.extend_from_slice(nal);
        (at, nal.len() as u32 + 3)
    }

    /// Adds bytes as they are (MPEG-2 slices keep their own start codes).
    pub fn push_raw(&mut self, bytes: &[u8]) -> u32 {
        let at = self.data.len() as u32;
        self.data.extend_from_slice(bytes);
        at
    }

    /// The buffer, padded with zeros to a multiple of 128 bytes.
    pub fn finish(mut self) -> Vec<u8> {
        let padded = self.data.len().div_ceil(128).max(1) * 128;
        self.data.resize(padded, 0);
        self.data
    }
}

/// Rounds `v` up to a multiple of `to` (a power of two).
pub fn align(v: u32, to: u32) -> u32 {
    (v + to - 1) & !(to - 1)
}
