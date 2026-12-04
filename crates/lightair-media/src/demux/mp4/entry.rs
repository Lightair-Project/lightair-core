//! Sample entries (`stsd`): the codec, its configuration record, and what the entry says about
//! pictures and sound. ISO/IEC 14496-12 §8.5.2 and §12, 14496-14/15, the QuickTime File Format's
//! video and sound sample descriptions (versions 0, 1 and 2), and the codec bindings for AV1,
//! VP9, Opus, FLAC, AC-3.

use bytes::Bytes;

use super::boxes::{Buf, children, find, fourcc_str};
use crate::headers::{aac, flac, hevc, opus};
use crate::packet::{Codec, Colour, PcmFormat, ProResKind, TextFormat, TrackKind};
use crate::time::Rational;

/// What a sample entry says.
#[derive(Debug, Clone, Default)]
pub(super) struct Entry {
    pub fourcc: [u8; 4],
    pub codec: Option<Codec>,
    /// The kind the codec implies, when the handler is unhelpful.
    pub kind: Option<TrackKind>,
    pub config: Bytes,
    pub alpha_config: Option<Bytes>,
    /// Video.
    pub width: u32,
    pub height: u32,
    pub depth: u16,
    pub colr: Option<Colour>,
    /// `nclc` doesn't say the range.
    pub colr_has_range: bool,
    pub pasp: Option<Rational>,
    pub alpha: bool,
    /// Audio.
    pub rate: u32,
    pub channels: u16,
    pub bits: u16,
    /// PCM: bytes per frame (all channels).
    pub pcm_frame_bytes: Option<u32>,
}

/// Parses the first entry of an `stsd` body. `qt` says to read QuickTime layouts where they
/// differ from ISO ones.
pub(super) fn parse_stsd(stsd: &[u8], handler: [u8; 4], qt: bool) -> Option<Entry> {
    let mut b = Buf::new(stsd);
    b.version_flags()?;
    let count = b.u32()?;
    if count == 0 {
        return None;
    }
    let first = children(b.rest()).next()?;
    let mut e = Entry { fourcc: first.kind, ..Entry::default() };
    let _ = match &handler {
        b"vide" => video(first.body, &mut e),
        b"soun" => audio(first.body, &mut e, qt),
        _ => other(first.body, &mut e),
    };
    if e.codec.is_none() {
        e.codec = Some(Codec::Unknown(fourcc_str(first.kind)));
    }
    Some(e)
}

fn video(body: &[u8], e: &mut Entry) -> Option<()> {
    let mut b = Buf::new(body);
    b.skip(8 + 16)?; // SampleEntry; pre_defined/reserved (QuickTime: version, vendor, qualities)
    e.width = b.u16()? as u32;
    e.height = b.u16()? as u32;
    b.skip(4 + 4 + 4 + 2 + 32)?;
    e.depth = b.u16()?;
    let ctab_id = b.i16()?;
    // QuickTime: a colour table follows inline when its id is 0 and the depth is a palette's.
    if ctab_id == 0 && matches!(e.depth, 1..=8 | 33..=40) {
        b.skip(4 + 2)?;
        let size = b.u16()? as usize;
        b.skip((size + 1) * 8)?;
    }
    let kids = b.rest();
    let k = e.fourcc;
    let codec = match &k {
        b"avc1" | b"avc3" | b"avc2" | b"avc4" | b"dva1" | b"dvav" => {
            e.config = find(kids, b"avcC").map(Bytes::copy_from_slice).unwrap_or_default();
            Some(Codec::H264)
        }
        b"hvc1" | b"hev1" | b"dvh1" | b"dvhe" => {
            e.config = find(kids, b"hvcC").map(Bytes::copy_from_slice).unwrap_or_default();
            // A second layer that isn't a second view (stereo has `vexu`) is the alpha layer:
            // its parameter sets in an `lhvC`, or (as Apple's encoder writes it) in the `hvcC`
            // itself with a non-zero layer id.
            if find(kids, b"vexu").is_none() {
                if let Some(l) = find(kids, b"lhvC") {
                    e.alpha_config = Some(Bytes::copy_from_slice(l));
                    e.alpha = true;
                } else if let Some(c) = hevc::parse_hvcc(&e.config) {
                    let second_layer =
                        c.units(hevc::NAL_SPS).any(|s| s.len() >= 2 && ((s[0] & 1) << 5 | s[1] >> 3) != 0);
                    // An alpha_channel_info SEI (payload type 165) says so too.
                    let alpha_sei = c.units(39).any(|n| {
                        let mut t = 0usize;
                        for &b in n.iter().skip(2) {
                            t += b as usize;
                            if b != 0xff {
                                break;
                            }
                        }
                        t == 165
                    });
                    e.alpha = second_layer || alpha_sei;
                }
            }
            Some(Codec::Hevc)
        }
        b"av01" => {
            e.config = find(kids, b"av1C").map(Bytes::copy_from_slice).unwrap_or_default();
            Some(Codec::Av1)
        }
        b"vp09" | b"vp08" => {
            e.config = find(kids, b"vpcC").map(Bytes::copy_from_slice).unwrap_or_default();
            Some(if &k == b"vp09" { Codec::Vp9 } else { Codec::Vp8 })
        }
        b"apco" | b"apcs" | b"apcn" | b"apch" | b"ap4h" | b"ap4x" => {
            let kind = match &k {
                b"apco" => ProResKind::Proxy,
                b"apcs" => ProResKind::Lt,
                b"apcn" => ProResKind::Standard,
                b"apch" => ProResKind::Hq,
                b"ap4h" => ProResKind::P4444,
                _ => ProResKind::P4444Xq,
            };
            if matches!(kind, ProResKind::P4444 | ProResKind::P4444Xq) && e.depth == 32 {
                e.alpha = true;
            }
            Some(Codec::ProRes(kind))
        }
        b"jpeg" | b"mjpa" | b"mjpb" | b"AVDJ" | b"dmb1" => Some(Codec::Mjpeg),
        b"FFV1" => {
            e.config = find(kids, b"glbl").map(Bytes::copy_from_slice).unwrap_or_default();
            Some(Codec::Ffv1)
        }
        b"mp4v" => {
            let es = find(kids, b"esds").and_then(aac::parse_esds);
            e.config = es.as_ref().map(|es| Bytes::copy_from_slice(&es.specific)).unwrap_or_default();
            match es.map(|es| es.object_type) {
                Some(0x60..=0x65) | Some(0x6a) => Some(Codec::Mpeg2),
                Some(0x6c) => Some(Codec::Mjpeg),
                _ => Some(Codec::Mpeg4Part2),
            }
        }
        b"mp2v" | b"m2v1" | b"mx3p" | b"mx4p" | b"mx5p" | b"mx3n" | b"mx4n" | b"mx5n" => Some(Codec::Mpeg2),
        _ if k.starts_with(b"xdv") || k.starts_with(b"xd5") || k.starts_with(b"hdv") => Some(Codec::Mpeg2),
        _ => None,
    };
    e.codec = codec;
    e.kind = Some(TrackKind::Video);
    if let Some(c) = find(kids, b"colr") {
        let mut b = Buf::new(c);
        match &b.fourcc()? {
            b"nclx" => {
                let (p, t, m) = (b.u16()?, b.u16()?, b.u16()?);
                let full = b.u8().map(|f| f & 0x80 != 0).unwrap_or(false);
                e.colr = Some(Colour { primaries: p as u8, transfer: t as u8, matrix: m as u8, full_range: full });
                e.colr_has_range = true;
            }
            b"nclc" => {
                let (p, t, m) = (b.u16()?, b.u16()?, b.u16()?);
                e.colr = Some(Colour { primaries: p as u8, transfer: t as u8, matrix: m as u8, full_range: false });
            }
            _ => {}
        }
    }
    if let Some(p) = find(kids, b"pasp") {
        let mut b = Buf::new(p);
        let (h, v) = (b.u32()?, b.u32()?);
        if h > 0 && v > 0 {
            e.pasp = Some(Rational::new(h, v));
        }
    }
    Some(())
}

fn audio(body: &[u8], e: &mut Entry, qt: bool) -> Option<()> {
    let mut b = Buf::new(body);
    b.skip(8)?;
    let version = b.u16()?;
    b.skip(6)?;
    e.channels = b.u16()?;
    e.bits = b.u16()?;
    b.skip(4)?;
    e.rate = b.u32()? >> 16;
    let mut lpcm_flags = None;
    let mut bytes_per_frame = None;
    match version {
        1 => {
            // QuickTime adds four fields; ISO's AudioSampleEntryV1 goes straight to boxes.
            let rest = b.rest();
            let iso_box_next = rest.len() >= 8
                && u32::from_be_bytes([rest[0], rest[1], rest[2], rest[3]]) as usize >= 8
                && super::boxes::plausible_kind([rest[4], rest[5], rest[6], rest[7]]);
            if qt || !iso_box_next {
                b.skip(4)?; // samples per packet
                b.skip(4)?; // bytes per packet
                let bpf = b.u32()?;
                b.skip(4)?;
                if bpf > 0 {
                    bytes_per_frame = Some(bpf);
                }
            }
        }
        2 => {
            b.skip(4)?; // sizeOfStructOnly
            let rate = f64::from_bits(b.u64()?);
            if rate.is_finite() && rate > 0.0 && rate < 1e7 {
                e.rate = rate.round() as u32;
            }
            e.channels = b.u32()?.min(u16::MAX as u32) as u16;
            b.skip(4)?;
            e.bits = b.u32()?.min(64) as u16;
            lpcm_flags = Some(b.u32()?);
            let bpp = b.u32()?;
            let fpp = b.u32()?;
            if fpp == 1 && bpp > 0 {
                bytes_per_frame = Some(bpp);
            }
        }
        _ => {}
    }
    let kids = b.rest();
    // QuickTime nests codec atoms inside `wave`.
    let wave = find(kids, b"wave");
    let look = |kind: &[u8; 4]| find(kids, kind).or_else(|| wave.and_then(|w| find(w, kind)));
    let little_endian = look(b"enda").map(|d| d.len() >= 2 && d[1] & 1 == 1).unwrap_or(false);
    if let Some(s) = look(b"srat") {
        let mut sb = Buf::new(s);
        sb.version_flags()?;
        if let Some(r) = sb.u32().filter(|&r| r > 0) {
            e.rate = r;
        }
    }
    e.kind = Some(TrackKind::Audio);
    let pcm = |bits: u16, float: bool, big_endian: bool, signed: bool| PcmFormat { bits, float, big_endian, signed };
    let k = e.fourcc;
    let codec = match &k {
        b"mp4a" => {
            let es = look(b"esds").and_then(aac::parse_esds);
            match es.as_ref().map(|es| es.object_type) {
                Some(0x69) | Some(0x6b) => Some(Codec::Mp3),
                Some(0xa5) => Some(Codec::Ac3),
                Some(0xa6) => Some(Codec::Eac3),
                Some(0xad) => Some(Codec::Opus),
                Some(0xdd) => Some(Codec::Vorbis),
                _ => {
                    e.config = es.map(|es| Bytes::from(es.specific)).unwrap_or_default();
                    if let Some(a) = aac::parse_asc(&e.config) {
                        e.rate = a.output_rate();
                        if a.channels > 0 {
                            e.channels = a.channels;
                        }
                    }
                    e.bits = 0;
                    Some(Codec::Aac)
                }
            }
        }
        b".mp3" | b"ms\0\x55" => Some(Codec::Mp3),
        b"Opus" => {
            if let Some(d) = look(b"dOps").and_then(opus::parse_dops) {
                e.channels = d.channels as u16;
                e.config = Bytes::from(d.to_bytes());
            }
            e.rate = 48000;
            e.bits = 0;
            Some(Codec::Opus)
        }
        b"fLaC" => {
            if let Some(h) = look(b"dfLa").and_then(flac::dfla_to_flac_header) {
                if let Some(s) = flac::find_streaminfo(&h) {
                    e.rate = s.rate;
                    e.channels = s.channels as u16;
                    e.bits = s.bits as u16;
                }
                e.config = Bytes::from(h);
            }
            Some(Codec::Flac)
        }
        b"alac" => {
            // MP4: a full box `alac` inside; QuickTime: inside `wave`, sometimes as a bare cookie.
            if let Some(a) = look(b"alac")
                && a.len() >= 4 + crate::headers::alac::CONFIG_LEN
            {
                e.config = Bytes::copy_from_slice(&a[4..]);
                if let Some(c) = crate::headers::alac::parse_alac(&e.config) {
                    e.rate = c.rate;
                    e.channels = c.channels as u16;
                    e.bits = c.bit_depth as u16;
                }
            }
            Some(Codec::Alac)
        }
        b"ac-3" => {
            e.config = look(b"dac3").map(Bytes::copy_from_slice).unwrap_or_default();
            if let Some(a) = crate::headers::ac3::parse_dac3(&e.config) {
                e.rate = a.rate;
                e.channels = a.channels;
            }
            e.bits = 0;
            Some(Codec::Ac3)
        }
        b"ec-3" => {
            e.config = look(b"dec3").map(Bytes::copy_from_slice).unwrap_or_default();
            if let Some(a) = crate::headers::ac3::parse_dec3(&e.config) {
                e.rate = a.rate;
                e.channels = a.channels;
            }
            e.bits = 0;
            Some(Codec::Eac3)
        }
        b"raw " => Some(Codec::Pcm(pcm(8, false, false, false))),
        b"twos" | b"NONE" => {
            let bits = if e.bits == 8 { 8 } else { 16 };
            Some(Codec::Pcm(pcm(bits, false, bits > 8, true)))
        }
        b"sowt" => {
            let bits = if e.bits == 8 { 8 } else { 16 };
            Some(Codec::Pcm(pcm(bits, false, false, true)))
        }
        b"in24" => Some(Codec::Pcm(pcm(24, false, !little_endian, true))),
        b"in32" => Some(Codec::Pcm(pcm(32, false, !little_endian, true))),
        b"fl32" => Some(Codec::Pcm(pcm(32, true, !little_endian, true))),
        b"fl64" => Some(Codec::Pcm(pcm(64, true, !little_endian, true))),
        b"lpcm" => {
            let f = lpcm_flags.unwrap_or(0);
            let float = f & 1 != 0;
            let bits = e.bits;
            Some(Codec::Pcm(pcm(bits, float, f & 2 != 0, float || f & 4 != 0 || bits > 8)))
        }
        b"ipcm" | b"fpcm" => {
            let c = look(b"pcmC");
            let (le, size) = c
                .and_then(|c| {
                    let mut b = Buf::new(c);
                    b.version_flags()?;
                    Some((b.u8()? & 1 == 1, b.u8()?))
                })
                .unwrap_or((false, e.bits as u8));
            let float = &k == b"fpcm";
            Some(Codec::Pcm(pcm(size as u16, float, !le, true)))
        }
        _ => None,
    };
    if let Some(Codec::Pcm(p)) = &codec {
        e.bits = p.bits;
        let natural = e.channels as u32 * p.bits as u32 / 8;
        e.pcm_frame_bytes = Some(bytes_per_frame.filter(|&b| b >= natural).unwrap_or(natural).max(1));
    }
    e.codec = codec;
    Some(())
}

fn other(body: &[u8], e: &mut Entry) -> Option<()> {
    let k = e.fourcc;
    let rest = body.get(8..).unwrap_or(&[]);
    let (codec, kind) = match &k {
        b"tx3g" => (Codec::Text(TextFormat::Tx3g), TrackKind::Subtitle),
        b"text" => (Codec::Text(TextFormat::Tx3g), TrackKind::Subtitle),
        b"wvtt" => (Codec::Text(TextFormat::WebVtt), TrackKind::Subtitle),
        b"tmcd" => (Codec::Timecode, TrackKind::Data),
        _ => {
            e.kind = Some(TrackKind::Data);
            return Some(());
        }
    };
    e.config = Bytes::copy_from_slice(rest);
    e.codec = Some(codec);
    e.kind = Some(kind);
    Some(())
}
