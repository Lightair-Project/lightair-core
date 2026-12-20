//! What encoded streams are: codecs, their decoder configuration, colour, and packets.

use crate::nal::{self, NalLayout};

/// The ProRes flavours: the four 4:2:2 ones and the two 4:4:4:4 ones (which carry an alpha
/// channel when the picture has one).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProRes {
    Proxy,
    Lt,
    Standard,
    Hq,
    /// ProRes 4444.
    P4444,
    /// ProRes 4444 XQ.
    P4444Xq,
}

impl ProRes {
    /// The sample entry's four-character code (`apco`, `apcs`, `apcn`, `apch`, `ap4h`, `ap4x`).
    pub fn fourcc(self) -> [u8; 4] {
        match self {
            ProRes::Proxy => *b"apco",
            ProRes::Lt => *b"apcs",
            ProRes::Standard => *b"apcn",
            ProRes::Hq => *b"apch",
            ProRes::P4444 => *b"ap4h",
            ProRes::P4444Xq => *b"ap4x",
        }
    }

    /// 4:4:4 (the two flavours that can keep an alpha channel).
    pub fn is_444(self) -> bool {
        matches!(self, ProRes::P4444 | ProRes::P4444Xq)
    }
}

/// The H.264 profile an encoder makes: High by default; Main or Baseline for decoders that
/// take only those (a platform's plan can ask for them).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum H264Profile {
    Baseline,
    Main,
    #[default]
    High,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VideoCodec {
    /// H.264, High profile unless the settings say another ([`H264Profile`]).
    H264,
    /// HEVC Main (8-bit) or Main 10.
    Hevc {
        main10: bool,
    },
    ProRes(ProRes),
    /// VP8 (WebM; no configuration record).
    Vp8,
    /// AV1 (the writers take it; the encoders are elsewhere). Its `config` is the `av1C` record
    /// ([`crate::video_config::av1_config`]).
    Av1,
    /// VP9 (a container's support: MP4 `vp09` with `vpcC`, Matroska and WebM `V_VP9`). Its
    /// `config` is the `vpcC` record ([`crate::video_config::vp9_config`]).
    Vp9,
    /// FFV1 (Matroska only). Its `config` is the codec's configuration record, Matroska's
    /// CodecPrivate.
    Ffv1,
}

impl VideoCodec {
    /// H.264 or HEVC: pictures are NAL units with parameter sets.
    pub fn is_nal(self) -> bool {
        matches!(self, VideoCodec::H264 | VideoCodec::Hevc { .. })
    }

    pub fn name(self) -> &'static str {
        match self {
            VideoCodec::H264 => "H.264",
            VideoCodec::Hevc { main10: false } => "HEVC",
            VideoCodec::Hevc { main10: true } => "HEVC Main 10",
            VideoCodec::ProRes(ProRes::Proxy) => "ProRes 422 Proxy",
            VideoCodec::ProRes(ProRes::Lt) => "ProRes 422 LT",
            VideoCodec::ProRes(ProRes::Standard) => "ProRes 422",
            VideoCodec::ProRes(ProRes::Hq) => "ProRes 422 HQ",
            VideoCodec::ProRes(ProRes::P4444) => "ProRes 4444",
            VideoCodec::ProRes(ProRes::P4444Xq) => "ProRes 4444 XQ",
            VideoCodec::Vp8 => "VP8",
            VideoCodec::Av1 => "AV1",
            VideoCodec::Vp9 => "VP9",
            VideoCodec::Ffv1 => "FFV1",
        }
    }
}

/// Colour as the encoders tag it (moved to lightair-media, so the GPU's conversion to Y'CbCr
/// in lightair-render works without the encoders).
pub use lightair_media::Color;

/// HDR10's static metadata, written beside a PQ picture (HEVC's SEI, AV1's metadata OBUs): the
/// mastering display's colour volume and the content's light levels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HdrMetadata {
    /// The mastering display's peak and lowest luminance, nits and 0.0001 nits.
    pub max_nits: u32,
    pub min_ten_thousandths: u32,
    /// The brightest pixel and the brightest frame's average, nits (0: not known).
    pub max_cll: u16,
    pub max_fall: u16,
}

impl HdrMetadata {
    /// A canvas mastered for `peak_nits` on a Display P3 (D65) display: what most HDR10 masters
    /// say, the content's light level its peak.
    pub fn mastered_for(peak_nits: u32) -> HdrMetadata {
        HdrMetadata {
            max_nits: peak_nits.clamp(100, 10_000),
            min_ten_thousandths: 50,
            max_cll: peak_nits.clamp(100, 10_000) as u16,
            max_fall: 0,
        }
    }

    /// The mastering display colour volume as ITU-T H.265's SEI lays it out (and CoreVideo's
    /// `MasteringDisplayColorVolume`): Display P3's primaries (green, blue, red) and D65 white in
    /// 0.00002 units, then the peak and lowest luminance in 0.0001 nits, all big-endian.
    pub fn mastering_display(&self) -> [u8; 24] {
        let mut out = [0u8; 24];
        let xy = |x: f64, y: f64| [(x / 0.00002).round() as u16, (y / 0.00002).round() as u16];
        let points = [xy(0.265, 0.690), xy(0.150, 0.060), xy(0.680, 0.320), xy(0.3127, 0.3290)];
        for (i, v) in points.iter().flatten().enumerate() {
            out[i * 2..i * 2 + 2].copy_from_slice(&v.to_be_bytes());
        }
        out[16..20].copy_from_slice(&(self.max_nits.saturating_mul(10_000)).to_be_bytes());
        out[20..24].copy_from_slice(&self.min_ten_thousandths.to_be_bytes());
        out
    }

    /// MaxCLL then MaxFALL, big-endian (H.265's content light level SEI, CoreVideo's
    /// `ContentLightLevelInfo`).
    pub fn content_light_level(&self) -> [u8; 4] {
        let (a, b) = (self.max_cll.to_be_bytes(), self.max_fall.to_be_bytes());
        [a[0], a[1], b[0], b[1]]
    }
}

/// How an encoder that keeps alpha takes it: the colour already multiplied by the alpha, or not.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum AlphaMode {
    /// The colour channels are premultiplied by alpha (what the compositor draws).
    #[default]
    Premultiplied,
    /// Straight (unassociated) alpha.
    Straight,
}

/// One video stream as a file or a stream needs to describe it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoFormat {
    pub codec: VideoCodec,
    pub width: u32,
    pub height: u32,
    /// Frames per second as a fraction (`30/1`, `30000/1001`): the nominal frame length.
    pub fps_num: u32,
    pub fps_den: u32,
    /// H.264: SPS then PPS; HEVC: VPS, SPS, PPS. Bare NAL units (no start codes or lengths).
    /// Empty for the other codecs.
    pub parameter_sets: Vec<Vec<u8>>,
    /// The decoder configuration record: `avcC` (H.264), `hvcC` (HEVC), `av1C` (AV1) or `vpcC`
    /// (VP9) contents, FFV1's configuration record; empty for ProRes.
    /// [`VideoFormat::new`] builds the first two from the parameter sets.
    pub config: Vec<u8>,
    pub color: Color,
    /// The pictures carry an alpha channel: ProRes 4444 (the sample entry says 32 bits), HEVC
    /// with alpha (both layers' parameter sets in `hvcC`, `almo` for straight alpha), VP9 with alpha (Matroska `AlphaMode`, the alpha plane
    /// in each block's `BlockAdditions`; give those with [`crate::Packet`]'s sibling
    /// [`crate::Recorder::write_with_alpha`]).
    pub alpha: bool,
    /// HEVC with alpha: the alpha layer's own decoder configuration record, `lhvC`'s contents,
    /// when the encoder gives one (VideoToolbox puts both layers' parameter sets in `hvcC`
    /// and gives none). Empty otherwise.
    pub alpha_config: Vec<u8>,
    /// HEVC with alpha: the colour isn't premultiplied by the alpha (an `almo` box says so).
    pub alpha_straight: bool,
    /// HDR10's static metadata (MP4's `mdcv` and `clli` boxes), with a PQ picture.
    pub hdr: Option<HdrMetadata>,
}

impl VideoFormat {
    /// A format whose decoder configuration record is built from `parameter_sets`.
    pub fn new(
        codec: VideoCodec,
        width: u32,
        height: u32,
        fps: (u32, u32),
        parameter_sets: Vec<Vec<u8>>,
        color: Color,
    ) -> Result<VideoFormat, crate::Error> {
        let config = match codec {
            VideoCodec::H264 => nal::avc_config(&parameter_sets)?,
            VideoCodec::Hevc { .. } => nal::hevc_config(&parameter_sets)?,
            _ => Vec::new(),
        };
        Ok(VideoFormat {
            codec,
            width,
            height,
            fps_num: fps.0.max(1),
            fps_den: fps.1.max(1),
            parameter_sets,
            config,
            color,
            alpha: false,
            alpha_config: Vec::new(),
            alpha_straight: false,
            hdr: None,
        })
    }

    /// A format with a ready-made configuration record (AV1, VP9, FFV1, or HEVC and H.264 whose
    /// record a decoder already gave).
    pub fn with_config(
        codec: VideoCodec,
        width: u32,
        height: u32,
        fps: (u32, u32),
        config: Vec<u8>,
        color: Color,
    ) -> VideoFormat {
        VideoFormat {
            codec,
            width,
            height,
            fps_num: fps.0.max(1),
            fps_den: fps.1.max(1),
            parameter_sets: Vec::new(),
            config,
            color,
            alpha: false,
            alpha_config: Vec::new(),
            alpha_straight: false,
            hdr: None,
        }
    }

    /// The same format with an alpha channel; `alpha_config` is HEVC's `lhvC` contents, when
    /// there are any (empty for the other codecs).
    pub fn with_alpha(mut self, alpha_config: Vec<u8>) -> VideoFormat {
        self.alpha = true;
        self.alpha_config = alpha_config;
        self
    }

    /// One frame's nominal length in nanoseconds.
    pub fn frame_ns(&self) -> i64 {
        (self.fps_den as i64 * 1_000_000_000) / self.fps_num.max(1) as i64
    }
}

/// Linear PCM sample layouts (little-endian, interleaved: what packets of a PCM track hold;
/// QuickTime files get the byte order their sample entries name).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Pcm {
    /// 16-bit signed integers.
    S16,
    /// 24-bit signed integers (3 bytes each).
    S24,
    /// 32-bit signed integers.
    S32,
    /// 32-bit IEEE floats.
    F32,
}

impl Pcm {
    pub fn bits(self) -> u32 {
        match self {
            Pcm::S16 => 16,
            Pcm::S24 => 24,
            Pcm::S32 | Pcm::F32 => 32,
        }
    }

    pub fn bytes(self) -> u32 {
        self.bits() / 8
    }

    pub fn is_float(self) -> bool {
        self == Pcm::F32
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AudioCodec {
    /// AAC-LC, 1024 frames a packet.
    Aac,
    /// Opus, 960 frames (20 ms at 48 kHz) a packet.
    Opus,
    /// Apple Lossless (`alac`), 4096 frames a packet.
    Alac,
    /// FLAC, a frame of 4096 samples by default ([`AudioFormat::packet_frames`]).
    Flac,
    /// Vorbis (the WebM audio codec before Opus). `config` is Matroska's CodecPrivate: the three
    /// header packets, Xiph-laced.
    Vorbis,
    /// Linear PCM: a packet is any number of whole frames.
    Pcm(Pcm),
}

impl AudioCodec {
    /// A packet's frames when the format doesn't say (PCM: 1, as a frame is the unit).
    pub fn frames_per_packet(self) -> u32 {
        match self {
            AudioCodec::Aac => 1024,
            AudioCodec::Opus => 960,
            AudioCodec::Alac | AudioCodec::Flac => 4096,
            AudioCodec::Vorbis => 1024,
            AudioCodec::Pcm(_) => 1,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            AudioCodec::Aac => "AAC",
            AudioCodec::Opus => "Opus",
            AudioCodec::Alac => "Apple Lossless",
            AudioCodec::Flac => "FLAC",
            AudioCodec::Vorbis => "Vorbis",
            AudioCodec::Pcm(Pcm::S16) => "PCM 16-bit",
            AudioCodec::Pcm(Pcm::S24) => "PCM 24-bit",
            AudioCodec::Pcm(Pcm::S32) => "PCM 32-bit",
            AudioCodec::Pcm(Pcm::F32) => "PCM 32-bit float",
        }
    }

    pub fn is_pcm(self) -> bool {
        matches!(self, AudioCodec::Pcm(_))
    }
}

/// One audio stream as a file or a stream needs to describe it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioFormat {
    pub codec: AudioCodec,
    pub sample_rate: u32,
    pub channels: u32,
    pub bitrate_kbps: u32,
    /// Input frames the encoder adds before the first real sample (AAC-LC: 2112; Opus: its
    /// pre-skip). A file trims them; a packet's time is its first input frame's.
    pub priming_frames: u32,
    /// AAC: the AudioSpecificConfig; Opus: the `OpusHead` identification header; ALAC: the
    /// 24-byte magic cookie; FLAC: the 34-byte STREAMINFO; Vorbis: Matroska's CodecPrivate;
    /// empty for PCM.
    pub config: Vec<u8>,
    /// Frames in a packet (a FLAC block, an ALAC frame, an AAC frame); 1 for PCM, whose
    /// packets are any whole number of frames.
    pub packet_frames: u32,
    /// Bits of a sample (lossless codecs and PCM; 16 for the others).
    pub bits_per_sample: u32,
}

impl AudioFormat {
    /// A format whose configuration is built from the codec's parameters (AAC and Opus; the
    /// other codecs have their own constructors, [`AudioFormat::pcm`], [`AudioFormat::alac`],
    /// [`AudioFormat::flac`], [`AudioFormat::vorbis`]).
    pub fn new(
        codec: AudioCodec,
        sample_rate: u32,
        channels: u32,
        bitrate_kbps: u32,
        priming_frames: u32,
    ) -> AudioFormat {
        let config = match codec {
            AudioCodec::Aac => crate::audio_config::aac_specific_config(sample_rate, channels),
            AudioCodec::Opus => crate::audio_config::opus_head(channels, priming_frames as u16, sample_rate),
            AudioCodec::Alac => crate::audio_config::alac_specific_config(sample_rate, channels, 16, 4096, 0, 0),
            AudioCodec::Flac => crate::audio_config::flac_streaminfo(sample_rate, channels, 16, 4096, 0),
            AudioCodec::Vorbis | AudioCodec::Pcm(_) => Vec::new(),
        };
        AudioFormat {
            codec,
            sample_rate,
            channels,
            bitrate_kbps,
            priming_frames,
            config,
            packet_frames: codec.frames_per_packet(),
            bits_per_sample: match codec {
                AudioCodec::Pcm(p) => p.bits(),
                _ => 16,
            },
        }
    }

    /// A linear PCM stream.
    pub fn pcm(pcm: Pcm, sample_rate: u32, channels: u32) -> AudioFormat {
        let kbps = sample_rate * channels * pcm.bits() / 1000;
        AudioFormat::new(AudioCodec::Pcm(pcm), sample_rate, channels, kbps, 0)
    }

    /// Apple Lossless of `bits` (16, 20, 24 or 32) with `frame_length` frames a packet. `cookie`
    /// is the encoder's magic cookie when it gave one (the wrapped form AudioToolbox makes is
    /// accepted); empty builds the configuration from the parameters.
    pub fn alac(sample_rate: u32, channels: u32, bits: u32, frame_length: u32, cookie: &[u8]) -> AudioFormat {
        let mut f = AudioFormat::new(AudioCodec::Alac, sample_rate, channels, 0, 0);
        f.bits_per_sample = bits;
        f.packet_frames = frame_length.max(1);
        f.config = crate::audio_config::alac_config_from_cookie(cookie).unwrap_or_else(|| {
            crate::audio_config::alac_specific_config(sample_rate, channels, bits, frame_length, 0, 0)
        });
        f
    }

    /// FLAC of `bits` with `block_size` samples a frame. `streaminfo` is the 34-byte STREAMINFO
    /// body when the encoder gave one; empty builds one without the checksum.
    pub fn flac(sample_rate: u32, channels: u32, bits: u32, block_size: u32, streaminfo: &[u8]) -> AudioFormat {
        let mut f = AudioFormat::new(AudioCodec::Flac, sample_rate, channels, 0, 0);
        f.bits_per_sample = bits;
        f.packet_frames = block_size.max(1);
        f.config = if streaminfo.len() == 34 {
            streaminfo.to_vec()
        } else {
            crate::audio_config::flac_streaminfo(sample_rate, channels, bits, block_size, 0)
        };
        f
    }

    /// Vorbis with Matroska's CodecPrivate (the three headers, Xiph-laced).
    pub fn vorbis(sample_rate: u32, channels: u32, bitrate_kbps: u32, codec_private: Vec<u8>) -> AudioFormat {
        let mut f = AudioFormat::new(AudioCodec::Vorbis, sample_rate, channels, bitrate_kbps, 0);
        f.config = codec_private;
        f
    }

    pub fn frames_per_packet(&self) -> u32 {
        self.packet_frames.max(1)
    }

    /// Bytes of one frame (all channels) for PCM; 0 for the other codecs.
    pub fn pcm_frame_bytes(&self) -> u32 {
        match self.codec {
            AudioCodec::Pcm(p) => p.bytes() * self.channels,
            _ => 0,
        }
    }

    /// One packet's length in nanoseconds.
    pub fn packet_ns(&self) -> i64 {
        self.frames_per_packet() as i64 * 1_000_000_000 / self.sample_rate.max(1) as i64
    }

    /// The priming in nanoseconds.
    pub fn priming_ns(&self) -> i64 {
        self.priming_frames as i64 * 1_000_000_000 / self.sample_rate.max(1) as i64
    }
}

/// How cues are stored: plain text (MP4 `tx3g`, Matroska `S_TEXT/UTF8`) or WebVTT cue text
/// (Matroska `D_WEBVTT/SUBTITLES`; MP4 stores it as `tx3g` text).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SubtitleCodec {
    Text,
    WebVtt,
}

/// A subtitle stream: cues given with [`crate::Recorder::write_cue`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtitleFormat {
    pub codec: SubtitleCodec,
}

impl SubtitleFormat {
    pub fn text() -> SubtitleFormat {
        SubtitleFormat { codec: SubtitleCodec::Text }
    }

    pub fn web_vtt() -> SubtitleFormat {
        SubtitleFormat { codec: SubtitleCodec::WebVtt }
    }
}

/// What a recording or stream track carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrackFormat {
    Video(VideoFormat),
    Audio(AudioFormat),
    Subtitle(SubtitleFormat),
}

/// One encoded picture or sound packet, borrowed, as the writers take it.
#[derive(Debug, Clone, Copy)]
pub struct Packet<'a> {
    pub data: &'a [u8],
    /// How H.264/HEVC data is laid out; [`NalLayout::Raw`] for ProRes and sound.
    pub layout: NalLayout,
    /// Presentation time, nanoseconds, on the program clock.
    pub pts_ns: i64,
    /// Decode time; equal to `pts_ns` unless pictures are reordered.
    pub dts_ns: i64,
    pub keyframe: bool,
}

impl<'a> Packet<'a> {
    /// A sound packet (every one a sync sample).
    pub fn audio(data: &'a [u8], pts_ns: i64) -> Packet<'a> {
        Packet { data, layout: NalLayout::Raw, pts_ns, dts_ns: pts_ns, keyframe: true }
    }

    /// A picture without reordering (decode time = presentation time).
    pub fn video(data: &'a [u8], layout: NalLayout, pts_ns: i64, keyframe: bool) -> Packet<'a> {
        Packet { data, layout, pts_ns, dts_ns: pts_ns, keyframe }
    }
}
