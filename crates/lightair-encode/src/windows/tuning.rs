//! What the GPUs' own encoders (NVENC, AMF, oneVPL) are asked for, worked out from the shared
//! settings before any of them is touched: which interface to try first, the rate control, the
//! keyframe beat, B-frames, look-ahead, adaptive quantisation, the speed preset and the colour
//! tags, each then fitted to what the GPU says it can do. Also the AV1 bitstream pieces a file
//! needs from an encoder's output (the sequence header and its level).
//!
//! Nothing here calls Windows: the same choices are made and checked on any machine.

use crate::encoder::{InputFormat, VideoSettings};
use crate::format::{Color, H264Profile, VideoCodec};

/// The interface that drives the GPU's encoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Backend {
    /// NVIDIA's Video Codec SDK encoder interface (`nvEncodeAPI64.dll`, with the driver).
    Nvenc,
    /// AMD's Advanced Media Framework (`amfrt64.dll`, with the driver).
    Amf,
    /// Intel's oneVPL GPU runtime (`libmfx64-gen.dll`, with the driver): Quick Sync.
    Vpl,
    /// The GPU maker's Media Foundation encoder.
    MediaFoundation,
}

impl Backend {
    pub fn name(self) -> &'static str {
        match self {
            Backend::Nvenc => "NVENC",
            Backend::Amf => "AMF",
            Backend::Vpl => "oneVPL",
            Backend::MediaFoundation => "Media Foundation",
        }
    }
}

/// Which interfaces Lightair uses for the GPU's encoder (an app setting).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum EncoderApi {
    /// The GPU maker's own interface (NVENC, AMF, oneVPL), Media Foundation when it fails.
    #[default]
    VendorSdk,
    /// Media Foundation's encoders only.
    MediaFoundation,
}

/// PCI vendor IDs of the GPU makers with their own encoder interface.
pub const NVIDIA: u32 = 0x10DE;
pub const AMD: u32 = 0x1002;
/// AMD's other ID (some APUs report it).
pub const AMD_ALT: u32 = 0x1022;
pub const INTEL: u32 = 0x8086;

/// The interfaces to try for `codec` on a GPU made by `vendor_id`, best first: the maker's own
/// (the only one that can take the GPU's textures), then Media Foundation where it has the
/// codec. Empty: nothing on this PC encodes it (the caller says so).
pub fn order(vendor_id: Option<u32>, api: EncoderApi, codec: VideoCodec) -> Vec<Backend> {
    let mut out = Vec::new();
    if api == EncoderApi::VendorSdk && vendor_sdk_codec(codec) {
        match vendor_id {
            Some(NVIDIA) => out.push(Backend::Nvenc),
            Some(AMD | AMD_ALT) => out.push(Backend::Amf),
            Some(INTEL) => out.push(Backend::Vpl),
            _ => {}
        }
    }
    if matches!(codec, VideoCodec::H264 | VideoCodec::Hevc { .. }) {
        out.push(Backend::MediaFoundation);
    }
    out
}

/// The codecs the makers' own interfaces encode (where the GPU has them).
pub fn vendor_sdk_codec(codec: VideoCodec) -> bool {
    matches!(codec, VideoCodec::H264 | VideoCodec::Hevc { .. } | VideoCodec::Av1)
}

/// What the encode is for, which decides how much time each picture may take.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Use {
    /// A live stream: pictures out as soon as they're in, a steady rate.
    Live,
    /// A recording of the live program: in real time, reordering allowed.
    Recording,
    /// An export: as good as the time allows, never in real time.
    Export,
}

impl Use {
    pub fn of(settings: &VideoSettings) -> Use {
        if !settings.realtime {
            Use::Export
        } else if settings.allow_reordering {
            Use::Recording
        } else {
            Use::Live
        }
    }
}

/// The caller's choice between a steady and a variable rate (the Windows encoder's
/// `RateControl`, kept apart here so this file builds anywhere).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RateChoice {
    Cbr,
    Vbr,
}

/// How the bits are spent.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Rate {
    /// Constant bitrate (what live platforms want), `buffer_kbits` of decoder buffer.
    Cbr { kbps: u32, buffer_kbits: u32 },
    /// Variable bitrate around `kbps`, never above `peak_kbps` over the buffer.
    Vbr { kbps: u32, peak_kbps: u32, buffer_kbits: u32 },
    /// Constant quality, 0.0 (smallest) to 1.0 (best), held under `peak_kbps` when given;
    /// `kbps` is the settings' average, a hint for encoders that want one.
    Quality { quality: f32, kbps: u32, peak_kbps: Option<u32> },
}

impl Rate {
    pub fn is_cbr(&self) -> bool {
        matches!(self, Rate::Cbr { .. })
    }

    /// The same rate at a new average (a live bitrate change): the ceiling and buffer keep their
    /// proportions.
    pub fn with_kbps(self, new: u32, settings_peak: Option<u32>) -> Rate {
        let new = new.max(1);
        match self {
            Rate::Cbr { .. } => Rate::Cbr { kbps: new, buffer_kbits: new },
            Rate::Vbr { .. } => {
                let peak = ceiling_kbps(new, settings_peak);
                Rate::Vbr { kbps: new, peak_kbps: peak, buffer_kbits: peak }
            }
            Rate::Quality { quality, peak_kbps, .. } => Rate::Quality { quality, kbps: new, peak_kbps },
        }
    }
}

/// The ceiling for an average: the settings' own when above it, else 1.5× the average.
pub fn ceiling_kbps(kbps: u32, settings_peak: Option<u32>) -> u32 {
    settings_peak.unwrap_or(kbps.saturating_mul(3) / 2).max(kbps)
}

/// Extra passes over each picture before it's coded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Multipass {
    Off,
    /// A first pass at a quarter of the size: better rate decisions for little time.
    Quarter,
    /// A first pass at full size.
    Full,
}

/// The colour tags written in the stream (ISO/IEC 23091-2 code points, as H.264's and HEVC's
/// VUI and AV1's colour config take them).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Vui {
    pub primaries: u8,
    pub transfer: u8,
    pub matrix: u8,
    pub full_range: bool,
}

impl Vui {
    pub fn of(color: &Color) -> Vui {
        // 0 is reserved (primaries, transfer) or RGB (matrix): an untagged value is
        // "unspecified" (2) rather than a wrong tag
        let code = |v: u16, rgb_ok: bool| -> u8 {
            match v {
                0 if !rgb_ok => 2,
                v if v > 255 => 2,
                v => v as u8,
            }
        };
        Vui {
            primaries: code(color.primaries, false),
            transfer: code(color.transfer, false),
            matrix: code(color.matrix, true),
            full_range: color.full_range,
        }
    }

    /// The matrix family a converter in the encoder uses: 601, 709 or 2020.
    pub fn matrix_family(&self) -> MatrixFamily {
        match self.matrix {
            5 | 6 => MatrixFamily::Bt601,
            9 | 10 => MatrixFamily::Bt2020,
            _ => MatrixFamily::Bt709,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MatrixFamily {
    Bt601,
    Bt709,
    Bt2020,
}

/// An export's B-frames and look-ahead (`Plan::new`): what the encoder holds before its first
/// picture comes out, which an export's own input textures must outnumber (video.rs).
pub(crate) const EXPORT_BFRAMES: u32 = 3;
pub(crate) const EXPORT_LOOKAHEAD: u32 = 16;

/// Everything an encoder is asked for.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub codec: VideoCodec,
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub purpose: Use,
    pub rate: Rate,
    /// Frames from one keyframe to the next (at least 1).
    pub gop: u32,
    /// B-frames between references.
    pub bframes: u32,
    /// B-frames used as references (a hierarchy) when there are two or more.
    pub b_pyramid: bool,
    /// Frames looked at ahead of the one coded (0: none).
    pub lookahead: u32,
    pub spatial_aq: bool,
    /// Adaptive quantisation across frames (needs look-ahead).
    pub temporal_aq: bool,
    pub multipass: Multipass,
    /// How much work each picture gets: 1 (fastest) to 7 (slowest, best), as NVENC's presets
    /// P1–P7 count; the other encoders' presets are mapped from it.
    pub effort: u8,
    /// The stream is 10-bit (HEVC Main 10, 10-bit AV1).
    pub ten_bit: bool,
    /// The pictures given are 10-bit (P010).
    pub input_ten_bit: bool,
    pub h264_profile: H264Profile,
    /// H.264's or HEVC's level, ten times it (41 is 4.1); `None`: the encoder picks.
    pub level: Option<u8>,
    pub vui: Vui,
    /// No reordering delay: each picture comes out before the next goes in.
    pub low_latency: bool,
}

/// What an encoder said it can do, as far as the plan cares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Caps {
    pub max_bframes: u32,
    pub b_pyramid: bool,
    pub lookahead: bool,
    /// The deepest look-ahead it takes (0: no limit known).
    pub max_lookahead: u32,
    pub temporal_aq: bool,
    pub ten_bit: bool,
    /// 0: no limit known.
    pub max_width: u32,
    pub max_height: u32,
    /// Constant-quality rate control.
    pub constant_quality: bool,
    pub multipass: bool,
}

/// The pixel rate of 1080p at 60 frames per second: the most an encode in real time is given
/// effort 5 for.
const HD60: f64 = 1920.0 * 1080.0 * 60.0;

impl Plan {
    /// The plan for `settings`; `choice`: the caller's rate control (`None`: CBR when the
    /// settings ask for a constant bitrate or for a stream, VBR otherwise).
    pub fn new(settings: &VideoSettings, choice: Option<RateChoice>) -> Plan {
        let purpose = Use::of(settings);
        let kbps = settings.bitrate_kbps.max(1);
        let quality = settings.quality.map(|q| q.clamp(0.0, 1.0));
        let cbr = settings.constant_bitrate || purpose == Use::Live;
        let choice = choice.unwrap_or(if cbr { RateChoice::Cbr } else { RateChoice::Vbr });
        let rate = match (quality, choice) {
            (Some(quality), _) => Rate::Quality { quality, kbps, peak_kbps: settings.max_bitrate_kbps },
            // a one-second buffer: the rate holds over any second (what live platforms check)
            (None, RateChoice::Cbr) => Rate::Cbr { kbps, buffer_kbits: kbps },
            (None, RateChoice::Vbr) => {
                let peak = ceiling_kbps(kbps, settings.max_bitrate_kbps);
                Rate::Vbr { kbps, peak_kbps: peak, buffer_kbits: peak }
            }
        };
        let fps = settings.fps_num.max(1) as f64 / settings.fps_den.max(1) as f64;
        let pixel_rate = settings.width as f64 * settings.height as f64 * fps;
        let effort = match purpose {
            Use::Export => 6,
            _ if pixel_rate <= HD60 * 1.01 => 5,
            _ if pixel_rate <= HD60 * 2.01 => 4,
            _ => 3,
        };
        let bframes = match purpose {
            Use::Live => 0,
            Use::Recording => settings.bframes.unwrap_or(2),
            Use::Export => settings.bframes.unwrap_or(EXPORT_BFRAMES),
        };
        let lookahead = if purpose == Use::Export { EXPORT_LOOKAHEAD } else { 0 };
        let multipass = match (purpose, &rate) {
            (Use::Export, Rate::Quality { .. }) => Multipass::Quarter,
            (Use::Export, _) => Multipass::Full,
            _ => Multipass::Quarter,
        };
        let ten_bit = match settings.codec {
            VideoCodec::Hevc { main10 } => main10,
            VideoCodec::Av1 => settings.av1_ten_bit || settings.input == InputFormat::P010,
            _ => false,
        };
        Plan {
            codec: settings.codec,
            width: settings.width,
            height: settings.height,
            fps_num: settings.fps_num.max(1),
            fps_den: settings.fps_den.max(1),
            purpose,
            rate,
            gop: crate::encoder::keyframe_frames(settings),
            bframes,
            b_pyramid: bframes >= 2,
            lookahead,
            spatial_aq: settings.spatial_aq.unwrap_or(true),
            temporal_aq: lookahead > 0,
            multipass,
            effort,
            ten_bit,
            input_ten_bit: settings.input == InputFormat::P010,
            h264_profile: settings.h264_profile,
            level: settings.h264_level.filter(|_| matches!(settings.codec, VideoCodec::H264 | VideoCodec::Hevc { .. })),
            vui: Vui::of(&settings.color),
            low_latency: purpose == Use::Live,
        }
    }

    /// The plan for a working copy (a proxy): an export's, made for speed. No look-ahead (the
    /// encoder's extra GPU work and the pictures it holds) and a quicker preset; measured on a
    /// GTX 1050 Ti, the preset itself hardly changes the time, the look-ahead does.
    pub fn quick(mut self) -> Plan {
        if self.purpose == Use::Export {
            self.effort = self.effort.min(4);
            self.lookahead = 0;
            self.temporal_aq = false;
            self.multipass = Multipass::Quarter;
        }
        self
    }

    /// Fits the plan to what the encoder can do; `Err` names what it can't (the next encoder is
    /// tried).
    pub fn fit(&mut self, caps: &Caps) -> Result<(), String> {
        if (caps.max_width > 0 && self.width > caps.max_width) || (caps.max_height > 0 && self.height > caps.max_height)
        {
            return Err(format!(
                "{}×{} is over the encoder's {}×{}",
                self.width, self.height, caps.max_width, caps.max_height
            ));
        }
        if self.ten_bit && !caps.ten_bit {
            return Err("the encoder has no 10-bit mode".into());
        }
        // B-frames: never more than the encoder takes, and none at all at a GOP that short
        self.bframes = self.bframes.min(caps.max_bframes).min(self.gop.saturating_sub(1));
        self.b_pyramid = self.b_pyramid && caps.b_pyramid && self.bframes >= 2;
        if !caps.lookahead {
            self.lookahead = 0;
        } else if caps.max_lookahead > 0 {
            self.lookahead = self.lookahead.min(caps.max_lookahead);
        }
        self.temporal_aq = self.temporal_aq && caps.temporal_aq && self.lookahead > 0;
        if !caps.multipass {
            self.multipass = Multipass::Off;
        }
        if let Rate::Quality { kbps, peak_kbps, .. } = self.rate
            && !caps.constant_quality
        {
            let peak = ceiling_kbps(kbps, peak_kbps);
            self.rate = Rate::Vbr { kbps, peak_kbps: peak, buffer_kbits: peak };
        }
        Ok(())
    }

    /// One frame's length in 100-nanosecond units (AMF's and Media Foundation's clock).
    pub fn frame_hns(&self) -> i64 {
        (self.fps_den as i64 * 10_000_000 / self.fps_num as i64).max(1)
    }

    /// The decoder buffer a rate asks for, in bits.
    pub fn buffer_bits(&self) -> u64 {
        match self.rate {
            Rate::Cbr { buffer_kbits, .. } | Rate::Vbr { buffer_kbits, .. } => buffer_kbits as u64 * 1000,
            Rate::Quality { kbps, peak_kbps, .. } => ceiling_kbps(kbps, peak_kbps) as u64 * 1000,
        }
    }
}

/// A quality 0.0–1.0 as a quantiser on 1..=`max`, where lower is better (constant-quality
/// targets: H.264 and HEVC 51, AV1 63 or 255). The inverse of the host's `100 - qp × 100 / 51`.
pub fn quality_level(quality: f32, max: u32) -> u32 {
    let q = quality.clamp(0.0, 1.0);
    (((1.0 - q) * max as f32).round() as u32).clamp(1, max.max(1))
}

// ------------------------------------------------------------------- NVENC

/// NVENC's preset (P1–P7) for a plan.
pub fn nvenc_preset(plan: &Plan) -> u8 {
    plan.effort.clamp(1, 7)
}

/// NVENC's constant-quality target for a plan's quality: the whole and the 8-bit fraction
/// (0–51 for H.264 and HEVC, 0–63 for AV1).
pub fn nvenc_target_quality(codec: VideoCodec, quality: f32) -> (u8, u8) {
    let max = if codec == VideoCodec::Av1 { 63.0 } else { 51.0 };
    let level = ((1.0 - quality.clamp(0.0, 1.0)) * max).clamp(1.0, max);
    let whole = level.floor();
    (whole as u8, ((level - whole) * 256.0).round().min(255.0) as u8)
}

/// Whether a driver that supports at most `max_supported` (`major << 4 | minor`, as
/// `NvEncodeAPIGetMaxSupportedVersion` gives it) runs an interface of `major.minor`.
pub fn nvenc_version_ok(max_supported: u32, major: u32, minor: u32) -> bool {
    let (max_major, max_minor) = (max_supported >> 4, max_supported & 0xF);
    (max_major, max_minor) >= (major, minor)
}

/// NVENC's look-ahead depth for a plan: up to 31 frames less the B-frames.
pub fn nvenc_lookahead(plan: &Plan) -> u16 {
    plan.lookahead.min(31u32.saturating_sub(plan.bframes)) as u16
}

// ------------------------------------------------------------------- AMF

/// AMF's version as `AMFInit` takes it.
pub const fn amf_version(major: u64, minor: u64, release: u64, build: u64) -> u64 {
    (major << 48) | (minor << 32) | (release << 16) | build
}

/// AMF's usage for a plan (its value is the same for H.264, HEVC and AV1 except AV1 swaps the
/// two low-latency ones).
pub fn amf_usage(codec: VideoCodec, plan: &Plan) -> i64 {
    match (plan.purpose, codec) {
        // transcoding: every tool on
        (Use::Export, _) => 0,
        // low latency (AV1 numbers it 1, the others 2)
        (Use::Live, VideoCodec::Av1) => 1,
        (Use::Live, _) => 2,
        // 10 bits: the high-quality usage refuses them (Init says AMF_INVALID_ARG on the RX 9070
        // XT, for HEVC Main 10 and AV1 alike), transcoding takes them
        (Use::Recording, _) if plan.ten_bit => 0,
        // high quality: B-frames and pre-analysis allowed, still in real time
        (Use::Recording, _) => 4,
    }
}

/// AMF's quality preset for a plan's effort, per codec (each numbers its presets its own way).
pub fn amf_quality_preset(codec: VideoCodec, effort: u8) -> i64 {
    // speed, balanced, quality, high quality
    let step = match effort {
        0..=3 => 0,
        4..=5 => 1,
        6 => 2,
        _ => 3,
    };
    match codec {
        VideoCodec::Hevc { .. } => [10, 5, 0, 15][step],
        VideoCodec::Av1 => [100, 70, 30, 0][step],
        _ => [1, 0, 2, 3][step],
    }
}

/// AMF's rate control for a plan, per codec (H.264 numbers them differently from HEVC and AV1).
pub fn amf_rate_control(codec: VideoCodec, rate: &Rate) -> i64 {
    let h264 = codec == VideoCodec::H264;
    match rate {
        Rate::Cbr { .. } => {
            if h264 {
                1
            } else {
                3
            }
        }
        Rate::Vbr { .. } => 2,
        // quality VBR
        Rate::Quality { .. } => 4,
    }
}

/// AMF's colour profile (matrix and range) for a converter in the encoder.
pub fn amf_color_profile(vui: &Vui) -> i64 {
    match (vui.matrix_family(), vui.full_range) {
        (MatrixFamily::Bt601, false) => 0,
        (MatrixFamily::Bt709, false) => 1,
        (MatrixFamily::Bt2020, false) => 2,
        (MatrixFamily::Bt601, true) => 3,
        (MatrixFamily::Bt709, true) => 7,
        (MatrixFamily::Bt2020, true) => 8,
    }
}

// ------------------------------------------------------------------- oneVPL

/// oneVPL's target usage (1 best quality … 7 best speed) for a plan's effort.
pub fn vpl_target_usage(effort: u8) -> u16 {
    (8 - effort.clamp(1, 7)) as u16
}

/// oneVPL's rate-control method for a plan: CBR 1, VBR 2, ICQ 9, LA-ICQ 11, QVBR 14.
pub fn vpl_rate_control(codec: VideoCodec, rate: &Rate, lookahead: u32) -> u16 {
    match rate {
        Rate::Cbr { .. } => 1,
        Rate::Vbr { .. } => 2,
        // a ceiling: quality held under it
        Rate::Quality { peak_kbps: Some(_), .. } => 14,
        // look-ahead constant quality exists for H.264 only
        Rate::Quality { .. } if lookahead > 0 && codec == VideoCodec::H264 => 11,
        Rate::Quality { .. } => 9,
    }
}

/// A bitrate as oneVPL takes it: kilobits per second in 16 bits, with a multiplier for rates
/// above 65 535 kb/s. Returns (value, multiplier).
pub fn vpl_kbps(kbps: u32, multiplier: u16) -> u16 {
    (kbps / multiplier.max(1) as u32).min(u16::MAX as u32) as u16
}

/// The multiplier that fits every rate of a plan in 16 bits.
pub fn vpl_multiplier(plan: &Plan) -> u16 {
    let largest = match plan.rate {
        Rate::Cbr { kbps, buffer_kbits } => kbps.max(buffer_kbits / 8),
        Rate::Vbr { peak_kbps, buffer_kbits, .. } => peak_kbps.max(buffer_kbits / 8),
        Rate::Quality { kbps, peak_kbps, .. } => ceiling_kbps(kbps, peak_kbps),
    };
    (largest / u16::MAX as u32 + 1).min(u16::MAX as u32) as u16
}

/// A FourCC as oneVPL and Media Foundation number them.
pub const fn fourcc(code: &[u8; 4]) -> u32 {
    code[0] as u32 | (code[1] as u32) << 8 | (code[2] as u32) << 16 | (code[3] as u32) << 24
}

// ------------------------------------------------------------------- AV1 bitstream

/// The OBUs of a temporal unit (low-overhead format): (type, the whole OBU with its header and
/// size field).
pub fn av1_obus(mut data: &[u8]) -> Vec<(u8, &[u8])> {
    let mut out = Vec::new();
    while !data.is_empty() {
        let header = data[0];
        let kind = (header >> 3) & 0xF;
        let extension = (header >> 2) & 1 == 1;
        let has_size = (header >> 1) & 1 == 1;
        let mut at = 1 + extension as usize;
        let size = if has_size {
            let Some((value, used)) = leb128(&data[at.min(data.len())..]) else { return out };
            at += used;
            value as usize
        } else {
            data.len().saturating_sub(at)
        };
        let end = at.saturating_add(size).min(data.len());
        out.push((kind, &data[..end]));
        data = &data[end..];
    }
    out
}

fn leb128(data: &[u8]) -> Option<(u64, usize)> {
    let mut value = 0u64;
    for (i, &b) in data.iter().take(8).enumerate() {
        value |= ((b & 0x7F) as u64) << (7 * i);
        if b & 0x80 == 0 {
            return Some((value, i + 1));
        }
    }
    None
}

/// OBU types.
pub const OBU_SEQUENCE_HEADER: u8 = 1;
pub const OBU_TEMPORAL_DELIMITER: u8 = 2;

/// The sequence header OBU in a temporal unit (with its header and size field), if any.
pub fn av1_sequence_header(data: &[u8]) -> Option<&[u8]> {
    av1_obus(data).into_iter().find(|&(kind, _)| kind == OBU_SEQUENCE_HEADER).map(|(_, obu)| obu)
}

/// A temporal unit as MP4 and Matroska store it: without temporal delimiters.
pub fn av1_sample(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    for (kind, obu) in av1_obus(data) {
        if kind != OBU_TEMPORAL_DELIMITER {
            out.extend_from_slice(obu);
        }
    }
    out
}

/// Reads bits most significant first.
struct Bits<'a> {
    data: &'a [u8],
    at: usize,
}

impl Bits<'_> {
    fn bit(&mut self) -> Option<u32> {
        let byte = *self.data.get(self.at / 8)?;
        let bit = (byte >> (7 - self.at % 8)) & 1;
        self.at += 1;
        Some(bit as u32)
    }

    fn bits(&mut self, n: u32) -> Option<u32> {
        let mut v = 0;
        for _ in 0..n {
            v = (v << 1) | self.bit()?;
        }
        Some(v)
    }

    fn uvlc(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros >= 32 {
                return None;
            }
        }
        Some(self.bits(zeros)? + ((1u64 << zeros) - 1) as u32)
    }
}

/// What a sequence header OBU says about the first operating point: (profile, level index,
/// high tier) (AV1 specification §5.5).
pub fn av1_profile_level_tier(obu: &[u8]) -> Option<(u8, u8, bool)> {
    let header = *obu.first()?;
    let extension = (header >> 2) & 1 == 1;
    let has_size = (header >> 1) & 1 == 1;
    let mut at = 1 + extension as usize;
    if has_size {
        at += leb128(obu.get(at..)?)?.1;
    }
    let mut r = Bits { data: obu.get(at..)?, at: 0 };
    let profile = r.bits(3)? as u8;
    let _still_picture = r.bit()?;
    let reduced = r.bit()? == 1;
    if reduced {
        return Some((profile, r.bits(5)? as u8, false));
    }
    let timing_info_present = r.bit()? == 1;
    if timing_info_present {
        // num_units_in_display_tick, time_scale
        r.bits(32)?;
        r.bits(32)?;
        if r.bit()? == 1 {
            r.uvlc()?;
        }
        let decoder_model_info_present = r.bit()? == 1;
        if decoder_model_info_present {
            // buffer_delay_length_minus_1, num_units_in_decoding_tick,
            // buffer_removal_time_length_minus_1, frame_presentation_time_length_minus_1
            r.bits(5)?;
            r.bits(32)?;
            r.bits(5)?;
            r.bits(5)?;
        }
    }
    let _initial_display_delay_present = r.bit()?;
    let _operating_points = r.bits(5)?;
    // the first operating point: its idc, level and tier come before anything that depends on
    // the decoder model
    let _idc = r.bits(12)?;
    let level = r.bits(5)? as u8;
    let high_tier = level > 7 && r.bit()? == 1;
    Some((profile, level, high_tier))
}

/// Where a sequence header OBU keeps its frame size: the bit offset of `max_frame_width_minus_1`
/// from the OBU's start, and the widths of it and of `max_frame_height_minus_1`, which follows it
/// (AV1 specification §5.5.1).
fn av1_frame_size_field(obu: &[u8]) -> Option<(usize, u32, u32)> {
    let header = *obu.first()?;
    let extension = (header >> 2) & 1 == 1;
    let has_size = (header >> 1) & 1 == 1;
    let mut at = 1 + extension as usize;
    if has_size {
        at += leb128(obu.get(at..)?)?.1;
    }
    let mut r = Bits { data: obu.get(at..)?, at: 0 };
    r.bits(3)?; // seq_profile
    r.bit()?; // still_picture
    let reduced = r.bit()? == 1;
    if reduced {
        r.bits(5)?; // seq_level_idx[0]
    } else {
        let mut decoder_model_info_present = false;
        let mut buffer_delay_length = 0;
        if r.bit()? == 1 {
            // timing_info: num_units_in_display_tick, time_scale, equal_picture_interval
            r.bits(32)?;
            r.bits(32)?;
            if r.bit()? == 1 {
                r.uvlc()?;
            }
            decoder_model_info_present = r.bit()? == 1;
            if decoder_model_info_present {
                buffer_delay_length = r.bits(5)? + 1;
                r.bits(32)?;
                r.bits(5)?;
                r.bits(5)?;
            }
        }
        let initial_display_delay_present = r.bit()? == 1;
        let operating_points = r.bits(5)? + 1;
        for _ in 0..operating_points {
            r.bits(12)?; // operating_point_idc
            if r.bits(5)? > 7 {
                r.bit()?; // seq_tier
            }
            if decoder_model_info_present && r.bit()? == 1 {
                // decoder_buffer_delay, encoder_buffer_delay, low_delay_mode_flag
                r.bits(buffer_delay_length)?;
                r.bits(buffer_delay_length)?;
                r.bit()?;
            }
            if initial_display_delay_present && r.bit()? == 1 {
                r.bits(4)?;
            }
        }
    }
    let width_bits = r.bits(4)? + 1;
    let height_bits = r.bits(4)? + 1;
    Some((at * 8 + r.at, width_bits, height_bits))
}

/// Makes the sequence headers in a temporal unit give the asked frame size where the encoder
/// padded it to whole 8×8 blocks: the decoder then crops the padding off. Only a size within
/// the same blocks is written, so nothing else the stream codes changes.
pub fn av1_set_frame_size(data: &mut [u8], width: u32, height: u32) {
    let mut at = 0;
    while at < data.len() {
        let header = data[at];
        let kind = (header >> 3) & 0xF;
        let extension = (header >> 2) & 1 == 1;
        let has_size = (header >> 1) & 1 == 1;
        let start = at + 1 + extension as usize;
        let Some((size, len)) = (if has_size { data.get(start..).and_then(leb128) } else { None }) else {
            return;
        };
        let end = start.saturating_add(len).saturating_add(size as usize);
        if end > data.len() {
            return;
        }
        if kind == OBU_SEQUENCE_HEADER {
            let obu = &mut data[at..end];
            if let Some((pos, width_bits, height_bits)) = av1_frame_size_field(obu) {
                let mut r = Bits { data: obu, at: pos };
                let (Some(coded_w), Some(coded_h)) = (r.bits(width_bits), r.bits(height_bits)) else { return };
                let (coded_w, coded_h) = (coded_w + 1, coded_h + 1);
                let same_blocks =
                    |coded: u32, asked: u32| asked > 0 && asked <= coded && coded.div_ceil(8) == asked.div_ceil(8);
                if (coded_w, coded_h) != (width, height) && same_blocks(coded_w, width) && same_blocks(coded_h, height)
                {
                    put_bits(obu, pos, width_bits, width - 1);
                    put_bits(obu, pos + width_bits as usize, height_bits, height - 1);
                }
            }
        }
        at = end;
    }
}

/// Writes `n` bits of `value`, most significant first, from bit `pos`.
fn put_bits(data: &mut [u8], pos: usize, n: u32, value: u32) {
    for k in 0..n as usize {
        let bit = (value >> (n as usize - 1 - k)) & 1;
        let (byte, shift) = ((pos + k) / 8, 7 - (pos + k) % 8);
        data[byte] = (data[byte] & !(1 << shift)) | ((bit as u8) << shift);
    }
}

/// AV1's level index for a picture size and rate when the stream doesn't say (AV1
/// specification, annex A: the smallest level whose picture size and sample rate fit).
pub fn av1_level_for(width: u32, height: u32, fps: f64) -> u8 {
    // (level index, max picture size, max display sample rate)
    const LEVELS: [(u8, u64, u64); 14] = [
        (0, 147_456, 4_423_680),
        (1, 278_784, 8_363_520),
        (4, 665_856, 19_975_680),
        (5, 1_065_024, 31_950_720),
        (8, 2_359_296, 70_778_880),
        (9, 2_359_296, 141_557_760),
        (12, 8_912_896, 267_386_880),
        (13, 8_912_896, 534_773_760),
        (14, 8_912_896, 1_069_547_520),
        (15, 8_912_896, 1_069_547_520),
        (16, 35_651_584, 1_069_547_520),
        (17, 35_651_584, 2_139_095_040),
        (18, 35_651_584, 4_278_190_080),
        (19, 35_651_584, 4_278_190_080),
    ];
    let size = width as u64 * height as u64;
    let rate = (size as f64 * fps) as u64;
    LEVELS.iter().find(|(_, s, r)| size <= *s && rate <= *r).map_or(31, |l| l.0)
}
