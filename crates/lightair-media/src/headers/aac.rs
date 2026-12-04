//! AAC: the AudioSpecificConfig (ISO/IEC 14496-3 §1.6.2.1), and the MPEG-4 Systems descriptors
//! of an `esds` box that carry it (ISO/IEC 14496-1 §7.2.6).

use super::bits::BitReader;

/// Sampling rates by `samplingFrequencyIndex`.
pub const RATES: [u32; 13] = [96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350];

/// Audio object types that matter here.
pub const AOT_MAIN: u8 = 1;
pub const AOT_LC: u8 = 2;
pub const AOT_SBR: u8 = 5;
pub const AOT_PS: u8 = 29;
pub const AOT_ER_AAC_LD: u8 = 23;
pub const AOT_ER_AAC_ELD: u8 = 39;
pub const AOT_USAC: u8 = 42;

/// An AudioSpecificConfig.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioSpecificConfig {
    /// The core object type (2 for AAC-LC, also under HE-AAC).
    pub object_type: u8,
    /// The core sampling rate.
    pub rate: u32,
    /// `channelConfiguration` (0: given by a program config element).
    pub channel_config: u8,
    /// Channels, from the channel configuration or the program config element; parametric
    /// stereo makes one channel two.
    pub channels: u16,
    /// Samples per frame at the core rate (1024 or 960; 512/480 for low delay).
    pub frame_length: u32,
    /// Spectral band replication (HE-AAC), explicit or signalled by a sync extension.
    pub sbr: bool,
    /// Parametric stereo (HE-AAC v2).
    pub ps: bool,
    /// The output rate with SBR (twice the core rate unless said).
    pub extension_rate: Option<u32>,
}

impl AudioSpecificConfig {
    /// The rate the decoder outputs.
    pub fn output_rate(&self) -> u32 {
        if self.sbr { self.extension_rate.unwrap_or(self.rate * 2) } else { self.rate }
    }

    /// Samples per packet at the output rate.
    pub fn output_frame_length(&self) -> u32 {
        if self.sbr { self.frame_length * 2 } else { self.frame_length }
    }

    /// "AAC LC", "HE-AAC", "HE-AAC v2", "AAC Main"…
    pub fn profile_name(&self) -> &'static str {
        match (self.object_type, self.sbr, self.ps) {
            (_, true, true) => "HE-AAC v2",
            (_, true, false) => "HE-AAC",
            (AOT_MAIN, ..) => "AAC Main",
            (AOT_LC, ..) => "AAC LC",
            (AOT_ER_AAC_LD, ..) => "AAC LD",
            (AOT_ER_AAC_ELD, ..) => "AAC ELD",
            (AOT_USAC, ..) => "xHE-AAC",
            _ => "AAC",
        }
    }
}

fn object_type(r: &mut BitReader) -> Option<u8> {
    let t = r.u8(5)?;
    if t == 31 { Some(32 + r.u8(6)?) } else { Some(t) }
}

fn rate(r: &mut BitReader) -> Option<u32> {
    let idx = r.u8(4)?;
    if idx == 15 { r.u32(24) } else { RATES.get(idx as usize).copied() }
}

/// Parses an AudioSpecificConfig.
pub fn parse_asc(data: &[u8]) -> Option<AudioSpecificConfig> {
    let mut r = BitReader::new(data);
    let mut aot = object_type(&mut r)?;
    let core_rate = rate(&mut r)?;
    let channel_config = r.u8(4)?;
    let mut sbr = false;
    let mut ps = false;
    let mut ext_rate = None;
    let mut explicit_ext = false;
    if aot == AOT_SBR || aot == AOT_PS {
        explicit_ext = true;
        sbr = true;
        ps = aot == AOT_PS;
        ext_rate = Some(rate(&mut r)?);
        aot = object_type(&mut r)?;
        if aot == 22 {
            r.u8(4)?;
        }
    }
    let mut frame_length = 1024;
    let mut channels = channel_count(channel_config);
    if matches!(aot, 1 | 2 | 3 | 4 | 6 | 7 | 17 | 19 | 20 | 21 | 22 | 23) {
        // GASpecificConfig
        let short = r.bit()?;
        frame_length = match (aot, short) {
            (23, false) => 512,
            (23, true) => 480,
            (_, true) => 960,
            _ => 1024,
        };
        if r.bit()? {
            r.skip(14)?; // coreCoderDelay
        }
        let ext = r.bit()?;
        if channel_config == 0 {
            channels = program_config_channels(&mut r)?;
        }
        if aot == 6 || aot == 20 {
            r.skip(3)?;
        }
        if ext {
            if aot == 22 {
                r.skip(16)?;
            }
            if matches!(aot, 17 | 19 | 20 | 23) {
                r.skip(3)?;
            }
            r.skip(1)?;
        }
        if matches!(aot, 17 | 19 | 20 | 21 | 22 | 23) {
            r.skip(2)?; // epConfig
        }
        // Backwards-compatible SBR/PS signalling after the core config.
        if !explicit_ext && r.remaining() >= 16 {
            let mut probe = r.clone();
            if probe.u16(11) == Some(0x2b7)
                && object_type(&mut probe) == Some(AOT_SBR)
                && probe.bit() == Some(true)
            {
                sbr = true;
                ext_rate = rate(&mut probe);
                if probe.remaining() >= 12 && probe.u16(11) == Some(0x548) {
                    ps = probe.bit() == Some(true);
                }
            }
        }
    }
    if ps && channels == 1 {
        channels = 2;
    }
    Some(AudioSpecificConfig {
        object_type: aot,
        rate: core_rate,
        channel_config,
        channels,
        frame_length,
        sbr,
        ps,
        extension_rate: ext_rate,
    })
}

fn channel_count(config: u8) -> u16 {
    match config {
        1..=6 => config as u16,
        7 => 8,
        11 => 7,
        12 | 14 => 8,
        13 => 24,
        _ => 0,
    }
}

fn program_config_channels(r: &mut BitReader) -> Option<u16> {
    r.skip(4 + 2 + 4)?;
    let front = r.u8(4)?;
    let side = r.u8(4)?;
    let back = r.u8(4)?;
    let lfe = r.u8(2)?;
    let assoc = r.u8(3)?;
    let cc = r.u8(4)?;
    if r.bit()? {
        r.skip(4)?;
    }
    if r.bit()? {
        r.skip(4)?;
    }
    if r.bit()? {
        r.skip(3)?;
    }
    let mut n = 0u16;
    for _ in 0..front as u16 + side as u16 + back as u16 {
        n += if r.bit()? { 2 } else { 1 };
        r.skip(4)?;
    }
    n += lfe as u16;
    r.skip(lfe as usize * 4 + assoc as usize * 4 + cc as usize * 5)?;
    Some(n)
}

/// What an `esds` box's descriptors say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EsDescriptor {
    /// `objectTypeIndication`: 0x40 MPEG-4 Audio (AAC), 0x66–0x68 MPEG-2 AAC, 0x69/0x6B MP3,
    /// 0x20 MPEG-4 Visual, 0x60–0x65 MPEG-2 Video, 0x6A MPEG-1 Video, 0x6C JPEG, 0xA5 AC-3,
    /// 0xA6 E-AC-3, 0xAD Opus.
    pub object_type: u8,
    pub stream_type: u8,
    pub max_bitrate: u32,
    pub avg_bitrate: u32,
    /// The DecoderSpecificInfo (AAC's AudioSpecificConfig, MPEG-4 Visual's VOL headers).
    pub specific: Vec<u8>,
}

fn descriptor(data: &[u8], p: usize) -> Option<(u8, usize, usize)> {
    let tag = *data.get(p)?;
    let mut len = 0usize;
    let mut q = p + 1;
    for _ in 0..4 {
        let b = *data.get(q)?;
        q += 1;
        len = (len << 7) | (b & 0x7f) as usize;
        if b & 0x80 == 0 {
            break;
        }
    }
    let end = q.checked_add(len)?.min(data.len());
    Some((tag, q, end))
}

/// Parses an `esds` payload: the full box's version and flags, then an ES_Descriptor.
pub fn parse_esds(data: &[u8]) -> Option<EsDescriptor> {
    let data = data.get(4..)?;
    let (tag, mut p, end) = descriptor(data, 0)?;
    let data = &data[..end];
    if tag == 3 {
        p += 2;
        let flags = *data.get(p)?;
        p += 1;
        if flags & 0x80 != 0 {
            p += 2;
        }
        if flags & 0x40 != 0 {
            p += 1 + *data.get(p)? as usize;
        }
        if flags & 0x20 != 0 {
            p += 2;
        }
    } else {
        // Some writers put the DecoderConfigDescriptor first.
        p = 0;
    }
    while p < data.len() {
        let (tag, start, end) = descriptor(data, p)?;
        if tag == 4 {
            let d = data.get(start..end)?;
            if d.len() < 13 {
                return None;
            }
            let mut es = EsDescriptor {
                object_type: d[0],
                stream_type: d[1] >> 2,
                max_bitrate: u32::from_be_bytes([d[5], d[6], d[7], d[8]]),
                avg_bitrate: u32::from_be_bytes([d[9], d[10], d[11], d[12]]),
                specific: Vec::new(),
            };
            let mut q = 13;
            while q < d.len() {
                let (t, s, e) = descriptor(d, q)?;
                if t == 5 {
                    es.specific = d.get(s..e)?.to_vec();
                    break;
                }
                q = e.max(q + 1);
            }
            return Some(es);
        }
        p = end.max(p + 1);
    }
    None
}
