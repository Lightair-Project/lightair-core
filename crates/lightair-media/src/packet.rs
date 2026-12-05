//! What every demuxer hands out and every decoder takes: tracks described in one model, and
//! packets with explicit timestamps in their track's [`Timebase`].
//!
//! Timestamps are **presentation times with the container's edits already applied**: 0 is the
//! first sample shown. A packet whose `pts` is negative is decoded but not shown (a B-frame
//! stream's pre-roll before an edit's start, AAC's priming samples): the decoder layer drops
//! what falls before 0 sample-exactly, and stops at the track's `duration` (AAC's padding).

use bytes::Bytes;

use crate::time::{Rational, Timebase};

/// What a track carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TrackKind {
    Video,
    Audio,
    Subtitle,
    /// Timecode, metadata and anything else not shown or heard.
    Data,
}

/// The ProRes flavours, by their QuickTime fourccs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProResKind {
    /// `apco`
    Proxy,
    /// `apcs`
    Lt,
    /// `apcn`
    Standard,
    /// `apch`
    Hq,
    /// `ap4h` (may carry alpha)
    P4444,
    /// `ap4x` (may carry alpha)
    P4444Xq,
}

/// How PCM samples are stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PcmFormat {
    /// Bits per sample: 8, 16, 24, 32 or 64.
    pub bits: u16,
    pub float: bool,
    pub big_endian: bool,
    /// 8-bit PCM is unsigned in WAV and AIFF-C `raw `; every other width is signed.
    pub signed: bool,
}

/// Subtitle text formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TextFormat {
    /// MP4/MOV timed text (`tx3g`).
    Tx3g,
    /// Plain UTF-8 (Matroska `S_TEXT/UTF8`, SRT cues).
    Utf8,
    WebVtt,
}

/// A track's codec.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Codec {
    H264,
    Hevc,
    Av1,
    Vp8,
    Vp9,
    ProRes(ProResKind),
    Mpeg2,
    /// MPEG-4 Part 2 (Visual).
    Mpeg4Part2,
    Mjpeg,
    Ffv1,
    /// AAC, any profile (the AudioSpecificConfig in `config` says which).
    Aac,
    Mp3,
    Opus,
    Vorbis,
    Flac,
    Alac,
    Pcm(PcmFormat),
    Ac3,
    Eac3,
    Text(TextFormat),
    /// QuickTime `tmcd`.
    Timecode,
    /// Something this crate doesn't decode, by its container's name for it (a fourcc, a
    /// Matroska codec id, an MPEG-TS stream type as `ts:0x..`): said in the "can't read" message.
    Unknown(String),
}

impl Codec {
    /// A short human name ("H.264", "HEVC", "ProRes 422 HQ"…), for messages and the probe.
    pub fn name(&self) -> String {
        match self {
            Codec::H264 => "H.264".into(),
            Codec::Hevc => "HEVC".into(),
            Codec::Av1 => "AV1".into(),
            Codec::Vp8 => "VP8".into(),
            Codec::Vp9 => "VP9".into(),
            Codec::ProRes(k) => match k {
                ProResKind::Proxy => "ProRes 422 Proxy",
                ProResKind::Lt => "ProRes 422 LT",
                ProResKind::Standard => "ProRes 422",
                ProResKind::Hq => "ProRes 422 HQ",
                ProResKind::P4444 => "ProRes 4444",
                ProResKind::P4444Xq => "ProRes 4444 XQ",
            }
            .into(),
            Codec::Mpeg2 => "MPEG-2".into(),
            Codec::Mpeg4Part2 => "MPEG-4 Part 2".into(),
            Codec::Mjpeg => "Motion JPEG".into(),
            Codec::Ffv1 => "FFV1".into(),
            Codec::Aac => "AAC".into(),
            Codec::Mp3 => "MP3".into(),
            Codec::Opus => "Opus".into(),
            Codec::Vorbis => "Vorbis".into(),
            Codec::Flac => "FLAC".into(),
            Codec::Alac => "ALAC".into(),
            Codec::Pcm(p) => format!("PCM {}-bit{}", p.bits, if p.float { " float" } else { "" }),
            Codec::Ac3 => "AC-3".into(),
            Codec::Eac3 => "E-AC-3".into(),
            Codec::Text(_) => "Text".into(),
            Codec::Timecode => "Timecode".into(),
            Codec::Unknown(s) => s.clone(),
        }
    }
}

/// Colour as an encoder tags it and a conversion to Y'CbCr writes it: ISO/IEC 23091-2 code
/// points (the values MP4's `colr`, Matroska's `Colour` and the codecs' VUI all use), at the
/// width the writers store them. [`Colour`] is what a reader found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Color {
    pub primaries: u16,
    pub transfer: u16,
    pub matrix: u16,
    pub full_range: bool,
}

impl Color {
    /// HD video: BT.709 primaries, transfer and matrix, limited range.
    pub const BT709: Color = Color { primaries: 1, transfer: 1, matrix: 1, full_range: false };
    /// What Lightair's canvases are: sRGB-encoded colour (BT.709 primaries, the sRGB curve),
    /// BT.709 matrix, limited range. Tagged so, players show it as it was drawn; tagged BT.709's
    /// transfer, colour-managed players (QuickTime, Safari, Quick Look) decode the same codes with
    /// another curve and the midtones come out lighter (grey 128 shown as 139).
    pub const SRGB: Color = Color { primaries: 1, transfer: 13, matrix: 1, full_range: false };
    /// HDR10: BT.2020 primaries, PQ, BT.2020 non-constant luminance, limited range.
    pub const BT2100_PQ: Color = Color { primaries: 9, transfer: 16, matrix: 9, full_range: false };
    /// HLG: BT.2020 primaries, HLG, BT.2020 non-constant luminance, limited range.
    pub const BT2100_HLG: Color = Color { primaries: 9, transfer: 18, matrix: 9, full_range: false };
}

impl Default for Color {
    fn default() -> Self {
        Color::BT709
    }
}

/// Colour as ITU-T H.273 code points (the same numbers in H.264/HEVC VUI, MP4 `colr`/`nclx`,
/// Matroska `Colour` and AV1/VP9 headers). 2 is "unspecified" for the first three.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Colour {
    pub primaries: u8,
    pub transfer: u8,
    pub matrix: u8,
    pub full_range: bool,
}

impl Colour {
    pub const UNSPECIFIED: Colour = Colour { primaries: 2, transfer: 2, matrix: 2, full_range: false };
    pub const BT709: Colour = Colour { primaries: 1, transfer: 1, matrix: 1, full_range: false };
    pub const BT601: Colour = Colour { primaries: 6, transfer: 6, matrix: 6, full_range: false };
    /// BT.2020 with PQ (HDR10).
    pub const BT2100_PQ: Colour = Colour { primaries: 9, transfer: 16, matrix: 9, full_range: false };
    /// BT.2020 with HLG.
    pub const BT2100_HLG: Colour = Colour { primaries: 9, transfer: 18, matrix: 9, full_range: false };

    /// Fills what's unspecified the way players do: BT.709 for HD and larger, BT.601 below.
    pub fn or_default_for(self, width: u32, height: u32) -> Colour {
        let hd = width >= 1280 || height > 576;
        let base = if hd { Colour::BT709 } else { Colour::BT601 };
        Colour {
            primaries: if self.primaries == 2 { base.primaries } else { self.primaries },
            transfer: if self.transfer == 2 { base.transfer } else { self.transfer },
            matrix: if self.matrix == 2 { base.matrix } else { self.matrix },
            full_range: self.full_range,
        }
    }

    pub fn is_hdr(self) -> bool {
        matches!(self.transfer, 16 | 18)
    }
}

impl Default for Colour {
    fn default() -> Colour {
        Colour::UNSPECIFIED
    }
}

/// A quarter turn to show a picture upright, clockwise (a phone's portrait video is stored on
/// its side).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Rotation {
    #[default]
    None,
    Cw90,
    Cw180,
    Cw270,
}

impl Rotation {
    /// From degrees clockwise (any multiple of 90, negative too); other angles round to the
    /// nearest quarter turn.
    pub fn from_degrees(deg: i32) -> Rotation {
        match ((deg as f64 / 90.0).round() as i32).rem_euclid(4) {
            1 => Rotation::Cw90,
            2 => Rotation::Cw180,
            3 => Rotation::Cw270,
            _ => Rotation::None,
        }
    }

    pub fn degrees(self) -> u32 {
        match self {
            Rotation::None => 0,
            Rotation::Cw90 => 90,
            Rotation::Cw180 => 180,
            Rotation::Cw270 => 270,
        }
    }

    /// Whether width and height swap when shown.
    pub fn swaps(self) -> bool {
        matches!(self, Rotation::Cw90 | Rotation::Cw270)
    }
}

/// A video track's picture.
#[derive(Debug, Clone, PartialEq)]
pub struct VideoInfo {
    /// The coded picture's size, as stored (before rotation and pixel aspect).
    pub width: u32,
    pub height: u32,
    pub rotation: Rotation,
    /// Mirrored left to right before rotating (a `tkhd` matrix with a negative scale).
    pub flip: bool,
    /// Pixel aspect ratio (`pasp`); 1:1 when not given.
    pub pixel_aspect: Rational,
    pub colour: Colour,
    /// The average frame rate (frames over the track's duration), when there are frames.
    pub frame_rate: Option<Rational>,
    /// Bits per component: 8, 10, 12.
    pub bit_depth: u8,
    /// Chroma subsampling: (1, 1) 4:2:0, (1, 0) 4:2:2, (0, 0) 4:4:4 (log2 of the horizontal and
    /// vertical factors).
    pub chroma_shift: (u8, u8),
    /// The track carries alpha (ProRes 4444 with alpha, HEVC with an alpha layer, VP9 alpha in
    /// block additions).
    pub alpha: bool,
}

impl VideoInfo {
    /// The size it's shown at: rotated, pixel aspect applied to the width.
    pub fn shown_size(&self) -> (u32, u32) {
        let w =
            if self.pixel_aspect.num > 0 && self.pixel_aspect.den > 0 && self.pixel_aspect.num != self.pixel_aspect.den
            {
                ((self.width as u64 * self.pixel_aspect.num as u64 + self.pixel_aspect.den as u64 / 2)
                    / self.pixel_aspect.den as u64) as u32
            } else {
                self.width
            };
        if self.rotation.swaps() { (self.height, w) } else { (w, self.height) }
    }
}

/// An audio track's sound.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioInfo {
    pub rate: u32,
    pub channels: u16,
    /// Bits per sample where the codec has a fixed width (PCM, FLAC, ALAC); 0 otherwise.
    pub bits: u16,
    /// Samples per packet where fixed (AAC 1024, MP3 1152); 0 otherwise.
    pub frame_samples: u32,
    /// Encoder delay in samples at `rate`, already reflected in the packets' negative `pts`
    /// (kept for information and the writer's round trip).
    pub priming: u32,
}

/// One track of a file.
#[derive(Debug, Clone, PartialEq)]
pub struct Track {
    /// Its position in [`crate::demux::Demuxer::tracks`]: what [`Packet::track`] names.
    pub index: usize,
    /// The container's own id for it (MP4 `track_ID`, Matroska `TrackNumber`, TS PID).
    pub id: u64,
    pub kind: TrackKind,
    pub codec: Codec,
    /// The codec's own configuration record, as the container stores it: `avcC`, `hvcC`,
    /// `av1C`, `vpcC` (the box payload, without the box header); AAC's AudioSpecificConfig
    /// (from `esds` or `CodecPrivate`); `OpusHead`; FLAC's `fLaC` marker and metadata blocks;
    /// ALAC's magic cookie; Vorbis's three headers, Xiph-laced as in Matroska. Empty when the
    /// codec has none (PCM, ProRes, MJPEG) or the container didn't give one (H.264 in TS
    /// carries its parameter sets in-band).
    pub config: Bytes,
    /// HEVC with alpha: the `lhvC` record of the alpha layer.
    pub alpha_config: Option<Bytes>,
    pub timebase: Timebase,
    /// Presentation length in `timebase`, edits applied, priming and padding excluded.
    pub duration: Option<i64>,
    /// Number of samples (frames for video, packets for audio) when the index knows it.
    pub samples: Option<u64>,
    pub video: Option<VideoInfo>,
    pub audio: Option<AudioInfo>,
    /// ISO 639-2 language ("und" when not said).
    pub language: Option<String>,
    /// Its name as the file gives it (`udta/name`, the `hdlr` name if it's not a muxer's
    /// default, Matroska `Name`).
    pub title: Option<String>,
    /// Marked as the default or enabled track of its kind.
    pub default: bool,
}

/// One compressed unit of a track: a video frame, a run of audio samples, a subtitle cue.
#[derive(Debug, Clone, PartialEq)]
pub struct Packet {
    pub track: usize,
    /// Presentation time in the track's timebase, edits applied (negative: decode, don't show).
    pub pts: i64,
    /// Decode time in the track's timebase (equal to `pts` without reordering; rebuilt for
    /// Matroska, which stores none).
    pub dts: i64,
    pub duration: i64,
    /// A sync sample: decoding can start here.
    pub keyframe: bool,
    /// The sample as the container stores it: length-prefixed NAL units for H.264/HEVC in MP4
    /// and Matroska (4-byte lengths unless the config says otherwise), and in MPEG-TS too (that
    /// demuxer converts from Annex B and builds the `avcC`/`hvcC` record in `Track::config`).
    pub data: Bytes,
    /// VP9 alpha: the alpha plane's own VP9 frame (Matroska `BlockAdditional`, id 1).
    pub alpha: Option<Bytes>,
}
