//! Codec configuration records and the headers inside them, read from their specifications:
//! what a container's demuxer needs to describe a track (bit depth, chroma format, colour,
//! reorder depth, rate, channels, priming) without decoding anything.
//!
//! Every parser takes bytes from a file and returns `None` on anything it can't read; none
//! panics or allocates more than its input's size.
//!
//! - [`h264`]: `avcC`, the SPS and its VUI.
//! - [`hevc`]: `hvcC`, `lhvC`, the SPS and its VUI.
//! - [`av1`]: `av1C` and the sequence header OBU.
//! - [`vp9`]: `vpcC` (VP8 and VP9).
//! - [`aac`]: the AudioSpecificConfig, and `esds` descriptors.
//! - [`opus`]: `dOps` and `OpusHead`.
//! - [`flac`]: STREAMINFO and `dfLa`.
//! - [`alac`]: the ALAC magic cookie.
//! - [`ac3`]: `dac3` and `dec3`.
//!
//! [`video_params`] and [`audio_params`] sum a track's record up whatever the codec.

pub mod aac;
pub mod ac3;
pub mod alac;
pub mod av1;
pub mod bits;
pub mod flac;
pub mod h264;
pub mod hevc;
pub mod opus;
pub mod vp9;

use crate::packet::{Codec, Colour, ProResKind};
use crate::time::Rational;

/// What a video track's configuration record says about its pictures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoParams {
    /// The picture size the stream's headers state (cropped), when they state one.
    pub size: Option<(u32, u32)>,
    pub bit_depth: u8,
    /// log2 of the chroma subsampling, as [`crate::packet::VideoInfo::chroma_shift`].
    pub chroma_shift: (u8, u8),
    /// Colour from the stream's own headers (VUI, AV1 colour config, `vpcC`), when stated.
    pub colour: Option<Colour>,
    /// Full range, when the headers say (even without a colour description).
    pub full_range: Option<bool>,
    pub sample_aspect: Option<Rational>,
    pub frame_rate: Option<Rational>,
    /// Frames the decoder outputs later than it takes them (0 without B-frames); `None` when
    /// the stream doesn't say.
    pub reorder_depth: Option<u32>,
    /// Bytes in each NAL unit's length prefix (H.264 and HEVC).
    pub nal_length_size: Option<u8>,
    /// A short profile name ("High", "Main 10"…), when known.
    pub profile: Option<String>,
}

fn chroma_shift(format: u8) -> (u8, u8) {
    match format {
        2 => (1, 0),
        3 => (0, 0),
        _ => (1, 1),
    }
}

/// Sums up a video track's configuration record (`config` as in [`crate::packet::Track`]).
pub fn video_params(codec: &Codec, config: &[u8]) -> Option<VideoParams> {
    match codec {
        Codec::H264 => {
            let c = h264::parse_avcc(config)?;
            let sps = c.sps.first().and_then(|s| h264::parse_sps(s));
            let depth = sps.as_ref().map(|s| s.bit_depth_luma).or(c.bit_depth_luma).unwrap_or(8);
            let format = sps.as_ref().map(|s| s.chroma_format).or(c.chroma_format).unwrap_or(1);
            Some(VideoParams {
                size: sps.as_ref().map(|s| (s.width, s.height)),
                bit_depth: depth,
                chroma_shift: chroma_shift(format),
                colour: sps.as_ref().and_then(|s| s.colour),
                full_range: sps.as_ref().and_then(|s| s.full_range),
                sample_aspect: sps.as_ref().and_then(|s| s.sample_aspect),
                frame_rate: sps.as_ref().and_then(|s| s.frame_rate),
                reorder_depth: sps.as_ref().and_then(|s| s.reorder_depth()),
                nal_length_size: Some(c.nal_length_size),
                profile: Some(h264_profile(c.profile, c.compatibility).into()),
            })
        }
        Codec::Hevc => {
            let c = hevc::parse_hvcc(config)?;
            let sps = c.units(hevc::NAL_SPS).find_map(|s| hevc::parse_sps(s).filter(|s| s.layer == 0));
            let depth = sps.as_ref().map(|s| s.bit_depth_luma).unwrap_or(c.bit_depth_luma);
            let format = sps.as_ref().map(|s| s.chroma_format).unwrap_or(c.chroma_format);
            Some(VideoParams {
                size: sps.as_ref().map(|s| (s.width, s.height)),
                bit_depth: depth,
                chroma_shift: chroma_shift(format),
                colour: sps.as_ref().and_then(|s| s.colour),
                full_range: sps.as_ref().and_then(|s| s.full_range),
                sample_aspect: sps.as_ref().and_then(|s| s.sample_aspect),
                frame_rate: sps.as_ref().and_then(|s| s.frame_rate),
                reorder_depth: sps.as_ref().map(|s| s.max_num_reorder_pics),
                nal_length_size: Some(c.nal_length_size),
                profile: Some(hevc_profile(c.profile).into()),
            })
        }
        Codec::Av1 => {
            let c = av1::parse_av1c(config)?;
            let seq = av1::find_sequence_header(&c.config_obus);
            let (sx, sy) =
                seq.as_ref().map(|s| (s.subsampling_x, s.subsampling_y)).unwrap_or((c.subsampling_x, c.subsampling_y));
            let mono = seq.as_ref().map(|s| s.monochrome).unwrap_or(c.monochrome);
            Some(VideoParams {
                size: seq.as_ref().map(|s| (s.max_width, s.max_height)),
                bit_depth: seq.as_ref().map(|s| s.bit_depth).unwrap_or_else(|| c.bit_depth()),
                chroma_shift: if mono { (1, 1) } else { (sx as u8, sy as u8) },
                colour: seq.as_ref().map(|s| s.colour),
                full_range: seq.as_ref().map(|s| s.colour.full_range),
                sample_aspect: None,
                frame_rate: None,
                reorder_depth: None,
                nal_length_size: None,
                profile: Some(
                    match c.profile {
                        0 => "Main",
                        1 => "High",
                        _ => "Professional",
                    }
                    .into(),
                ),
            })
        }
        Codec::Vp9 | Codec::Vp8 => {
            let c = vp9::parse_vpcc(config)?;
            Some(VideoParams {
                size: None,
                bit_depth: if c.bit_depth == 0 { 8 } else { c.bit_depth },
                chroma_shift: c.chroma_shift(),
                colour: Some(c.colour),
                full_range: Some(c.colour.full_range),
                sample_aspect: None,
                frame_rate: None,
                reorder_depth: Some(0),
                nal_length_size: None,
                profile: Some(format!("Profile {}", c.profile)),
            })
        }
        Codec::ProRes(kind) => {
            let p444 = matches!(kind, ProResKind::P4444 | ProResKind::P4444Xq);
            Some(VideoParams {
                size: None,
                bit_depth: if p444 { 12 } else { 10 },
                chroma_shift: if p444 { (0, 0) } else { (1, 0) },
                colour: None,
                full_range: None,
                sample_aspect: None,
                frame_rate: None,
                reorder_depth: Some(0),
                nal_length_size: None,
                profile: None,
            })
        }
        _ => None,
    }
}

/// H.264 profile names by `profile_idc`.
pub fn h264_profile(profile: u8, constraints: u8) -> &'static str {
    match profile {
        66 if constraints & 0x40 != 0 => "Constrained Baseline",
        66 => "Baseline",
        77 => "Main",
        88 => "Extended",
        100 => "High",
        110 if constraints & 0x10 != 0 => "High 10 Intra",
        110 => "High 10",
        122 if constraints & 0x10 != 0 => "High 4:2:2 Intra",
        122 => "High 4:2:2",
        244 if constraints & 0x10 != 0 => "High 4:4:4 Intra",
        244 => "High 4:4:4 Predictive",
        44 => "CAVLC 4:4:4 Intra",
        _ => "Unknown",
    }
}

/// HEVC profile names by `general_profile_idc`.
pub fn hevc_profile(profile: u8) -> &'static str {
    match profile {
        1 => "Main",
        2 => "Main 10",
        3 => "Main Still Picture",
        4 => "Range Extensions",
        5 => "High Throughput",
        9 => "Screen Content",
        _ => "Unknown",
    }
}

/// What an audio track's configuration record says about its sound.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioParams {
    /// The rate the decoder outputs.
    pub rate: u32,
    pub channels: u16,
    /// Bits per sample where the codec has a fixed width (FLAC, ALAC); 0 otherwise.
    pub bits: u16,
    /// Samples per packet at `rate` where fixed (AAC 1024 or 2048 with SBR, ALAC's frame
    /// length); 0 otherwise.
    pub frame_samples: u32,
    /// Samples the codec says to drop at the start (Opus pre-skip), at `rate`.
    pub pre_skip: u32,
    /// Total samples, when the header says (FLAC).
    pub total_samples: Option<u64>,
    pub profile: Option<String>,
}

/// Sums up an audio track's configuration record (`config` as in [`crate::packet::Track`]).
pub fn audio_params(codec: &Codec, config: &[u8]) -> Option<AudioParams> {
    match codec {
        Codec::Aac => {
            let a = aac::parse_asc(config)?;
            Some(AudioParams {
                rate: a.output_rate(),
                channels: a.channels,
                bits: 0,
                frame_samples: a.output_frame_length(),
                pre_skip: 0,
                total_samples: None,
                profile: Some(a.profile_name().into()),
            })
        }
        Codec::Opus => {
            let h = opus::parse_opus_head(config)?;
            Some(AudioParams {
                rate: 48000,
                channels: h.channels as u16,
                bits: 0,
                frame_samples: 0,
                pre_skip: h.pre_skip as u32,
                total_samples: None,
                profile: None,
            })
        }
        Codec::Flac => {
            let s = flac::find_streaminfo(config)?;
            Some(AudioParams {
                rate: s.rate,
                channels: s.channels as u16,
                bits: s.bits as u16,
                frame_samples: if s.min_block == s.max_block { s.max_block as u32 } else { 0 },
                pre_skip: 0,
                total_samples: (s.total_samples > 0).then_some(s.total_samples),
                profile: None,
            })
        }
        Codec::Alac => {
            let a = alac::parse_alac(config)?;
            Some(AudioParams {
                rate: a.rate,
                channels: a.channels as u16,
                bits: a.bit_depth as u16,
                frame_samples: a.frame_length,
                pre_skip: 0,
                total_samples: None,
                profile: None,
            })
        }
        Codec::Ac3 | Codec::Eac3 => {
            let a = if *codec == Codec::Ac3 { ac3::parse_dac3(config)? } else { ac3::parse_dec3(config)? };
            Some(AudioParams {
                rate: a.rate,
                channels: a.channels,
                bits: 0,
                frame_samples: if *codec == Codec::Ac3 { 1536 } else { 0 },
                pre_skip: 0,
                total_samples: None,
                profile: None,
            })
        }
        _ => None,
    }
}

/// `num / den` reduced to fit `u32`s (losing precision only when it must).
pub fn reduce(mut num: u64, mut den: u64) -> Rational {
    if den == 0 {
        return Rational::new(0, 1);
    }
    let g = gcd(num, den);
    num /= g;
    den /= g;
    while num > u32::MAX as u64 || den > u32::MAX as u64 {
        num = num.div_ceil(2);
        den = den.div_ceil(2);
    }
    Rational::new(num as u32, den.max(1) as u32)
}

fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a.max(1)
}
