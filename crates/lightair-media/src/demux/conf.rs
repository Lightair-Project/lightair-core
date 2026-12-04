//! Codec configuration the container demuxers need to read and build: a bit reader, H.264 and
//! HEVC parameter sets (size, bit depth, chroma, colour, reorder depth), `avcC` and `hvcC`
//! records, Annex B splitting, and the AAC AudioSpecificConfig. Written from ITU-T H.264,
//! H.265 and ISO/IEC 14496-3 and -15.

use crate::packet::Colour;

/// MSB-first bits, as H.264, HEVC and AAC use.
pub(crate) struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Bits<'a> {
    pub fn new(data: &'a [u8]) -> Bits<'a> {
        Bits { data, pos: 0 }
    }

    pub fn bit(&mut self) -> Option<u32> {
        let byte = *self.data.get(self.pos >> 3)?;
        let b = (byte >> (7 - (self.pos & 7))) & 1;
        self.pos += 1;
        Some(b as u32)
    }

    pub fn u(&mut self, n: u32) -> Option<u32> {
        let mut v = 0u64;
        for _ in 0..n {
            v = (v << 1) | self.bit()? as u64;
        }
        Some(v as u32)
    }

    pub fn skip(&mut self, n: usize) -> Option<()> {
        self.pos = self.pos.checked_add(n)?;
        (self.pos <= self.data.len() * 8).then_some(())
    }

    /// Unsigned Exp-Golomb.
    pub fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 32 {
                return None;
            }
        }
        if zeros == 0 {
            return Some(0);
        }
        let rest = self.u(zeros)? as u64;
        Some((((1u64 << zeros) - 1) + rest).min(u32::MAX as u64) as u32)
    }

    pub fn se(&mut self) -> Option<i32> {
        let k = self.ue()? as i64;
        Some(if k & 1 == 1 { ((k + 1) / 2) as i32 } else { (-(k / 2)) as i32 })
    }
}

/// A NAL unit's payload with the emulation prevention bytes (`00 00 03`) removed.
pub(crate) fn unescape(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len());
    let mut zeros = 0;
    for &b in nal {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    out
}

/// What a video parameter set says about the stream.
#[derive(Debug, Clone, Default)]
pub(crate) struct SpsInfo {
    pub width: u32,
    pub height: u32,
    pub bit_depth: u8,
    /// 0 monochrome, 1 4:2:0, 2 4:2:2, 3 4:4:4.
    pub chroma_format: u8,
    pub colour: Option<Colour>,
    /// Pictures that may precede one in decode order and follow it in display order.
    pub reorder: Option<u32>,
    /// The 12 bytes of HEVC's general profile, tier and level (the `hvcC` record's copy).
    pub hevc_ptl: Option<[u8; 12]>,
}

fn skip_scaling_list(b: &mut Bits, size: usize) -> Option<()> {
    let (mut last, mut next) = (8i32, 8i32);
    for _ in 0..size {
        if next != 0 {
            let delta = b.se()?;
            next = (last + delta + 256).rem_euclid(256);
        }
        if next != 0 {
            last = next;
        }
    }
    Some(())
}

fn skip_hrd(b: &mut Bits) -> Option<()> {
    let cpb = b.ue()?;
    b.skip(8)?;
    for _ in 0..=cpb.min(31) {
        b.ue()?;
        b.ue()?;
        b.skip(1)?;
    }
    b.skip(20)
}

/// The H.264 sequence parameter set in `nal` (the NAL unit with its header byte).
pub(crate) fn parse_h264_sps(nal: &[u8]) -> Option<SpsInfo> {
    if nal.len() < 4 {
        return None;
    }
    let rbsp = unescape(&nal[1..]);
    let mut b = Bits::new(&rbsp);
    let profile = b.u(8)?;
    b.skip(16)?;
    b.ue()?;
    let mut chroma = 1;
    let mut depth = 8;
    if matches!(profile, 100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135) {
        chroma = b.ue()?;
        if chroma > 3 {
            return None;
        }
        if chroma == 3 {
            b.skip(1)?;
        }
        depth = 8 + b.ue()?;
        b.ue()?;
        b.skip(1)?;
        if b.bit()? == 1 {
            for i in 0..(if chroma != 3 { 8 } else { 12 }) {
                if b.bit()? == 1 {
                    skip_scaling_list(&mut b, if i < 6 { 16 } else { 64 })?;
                }
            }
        }
    }
    b.ue()?;
    match b.ue()? {
        0 => {
            b.ue()?;
        }
        1 => {
            b.skip(1)?;
            b.se()?;
            b.se()?;
            let n = b.ue()?;
            for _ in 0..n.min(255) {
                b.se()?;
            }
        }
        _ => {}
    }
    b.ue()?;
    b.skip(1)?;
    let mbs_w = b.ue()?.checked_add(1)?;
    let map_h = b.ue()?.checked_add(1)?;
    let frame_mbs_only = b.bit()?;
    if frame_mbs_only == 0 {
        b.skip(1)?;
    }
    b.skip(1)?;
    let (mut cl, mut cr, mut ct, mut cb) = (0, 0, 0, 0);
    if b.bit()? == 1 {
        cl = b.ue()?;
        cr = b.ue()?;
        ct = b.ue()?;
        cb = b.ue()?;
    }
    let (sub_w, sub_h) = match chroma {
        0 => (1, 1),
        1 => (2, 2),
        2 => (2, 1),
        _ => (1, 1),
    };
    let crop_x = sub_w;
    let crop_y = sub_h * (2 - frame_mbs_only);
    let width = (mbs_w.checked_mul(16)?).checked_sub(crop_x * (cl + cr))?;
    let height = (map_h.checked_mul(16 * (2 - frame_mbs_only))?).checked_sub(crop_y * (ct + cb))?;
    let mut info =
        SpsInfo { width, height, bit_depth: depth.min(16) as u8, chroma_format: chroma as u8, ..SpsInfo::default() };
    // VUI, as far as it's there
    if b.bit() == Some(1) {
        let _ = (|| -> Option<()> {
            if b.bit()? == 1 && b.u(8)? == 255 {
                b.skip(32)?;
            }
            if b.bit()? == 1 {
                b.skip(1)?;
            }
            if b.bit()? == 1 {
                b.skip(3)?;
                let full = b.bit()? == 1;
                if b.bit()? == 1 {
                    let p = b.u(8)? as u8;
                    let t = b.u(8)? as u8;
                    let m = b.u(8)? as u8;
                    info.colour = Some(Colour { primaries: p, transfer: t, matrix: m, full_range: full });
                } else if full {
                    info.colour = Some(Colour { full_range: true, ..Colour::UNSPECIFIED });
                }
            }
            if b.bit()? == 1 {
                b.ue()?;
                b.ue()?;
            }
            if b.bit()? == 1 {
                b.skip(65)?;
            }
            let nal_hrd = b.bit()? == 1;
            if nal_hrd {
                skip_hrd(&mut b)?;
            }
            let vcl_hrd = b.bit()? == 1;
            if vcl_hrd {
                skip_hrd(&mut b)?;
            }
            if nal_hrd || vcl_hrd {
                b.skip(1)?;
            }
            b.skip(1)?;
            if b.bit()? == 1 {
                b.skip(1)?;
                b.ue()?;
                b.ue()?;
                b.ue()?;
                b.ue()?;
                info.reorder = Some(b.ue()?);
            }
            Some(())
        })();
    }
    Some(info)
}

/// The HEVC sequence parameter set in `nal` (with its two header bytes).
pub(crate) fn parse_hevc_sps(nal: &[u8]) -> Option<SpsInfo> {
    if nal.len() < 6 {
        return None;
    }
    let rbsp = unescape(&nal[2..]);
    let mut b = Bits::new(&rbsp);
    b.skip(4)?;
    let max_sub = b.u(3)?;
    b.skip(1)?;
    let mut ptl = [0u8; 12];
    for byte in ptl.iter_mut() {
        *byte = b.u(8)? as u8;
    }
    let mut sub_profile = [false; 8];
    let mut sub_level = [false; 8];
    for i in 0..max_sub as usize {
        sub_profile[i] = b.bit()? == 1;
        sub_level[i] = b.bit()? == 1;
    }
    if max_sub > 0 {
        for _ in max_sub..8 {
            b.skip(2)?;
        }
    }
    for i in 0..max_sub as usize {
        if sub_profile[i] {
            b.skip(88)?;
        }
        if sub_level[i] {
            b.skip(8)?;
        }
    }
    b.ue()?;
    let chroma = b.ue()?;
    if chroma > 3 {
        return None;
    }
    if chroma == 3 {
        b.skip(1)?;
    }
    let w = b.ue()?;
    let h = b.ue()?;
    let (mut cl, mut cr, mut ct, mut cb) = (0, 0, 0, 0);
    if b.bit()? == 1 {
        cl = b.ue()?;
        cr = b.ue()?;
        ct = b.ue()?;
        cb = b.ue()?;
    }
    let depth = 8 + b.ue()?;
    b.ue()?;
    b.ue()?;
    let present = b.bit()? == 1;
    let mut reorder = None;
    let first = if present { 0 } else { max_sub };
    for _ in first..=max_sub {
        b.ue()?;
        reorder = Some(b.ue()?);
        b.ue()?;
    }
    let (sub_w, sub_h) = match chroma {
        1 => (2, 2),
        2 => (2, 1),
        _ => (1, 1),
    };
    Some(SpsInfo {
        width: w.checked_sub(sub_w * (cl + cr))?,
        height: h.checked_sub(sub_h * (ct + cb))?,
        bit_depth: depth.min(16) as u8,
        chroma_format: chroma as u8,
        colour: None,
        reorder,
        hevc_ptl: Some(ptl),
    })
}

/// An `avcC` record from one SPS and the PPSs, four-byte lengths.
pub(crate) fn build_avcc(sps: &[u8], pps: &[&[u8]]) -> Option<Vec<u8>> {
    if sps.len() < 4 || sps.len() > u16::MAX as usize {
        return None;
    }
    let mut out = vec![1, sps[1], sps[2], sps[3], 0xFC | 3, 0xE1];
    out.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    out.extend_from_slice(sps);
    out.push(pps.len().min(255) as u8);
    for p in pps.iter().take(255) {
        if p.len() > u16::MAX as usize {
            return None;
        }
        out.extend_from_slice(&(p.len() as u16).to_be_bytes());
        out.extend_from_slice(p);
    }
    if matches!(sps[1], 100 | 110 | 122 | 144)
        && let Some(info) = parse_h264_sps(sps)
    {
        out.push(0xFC | info.chroma_format);
        out.push(0xF8 | (info.bit_depth.saturating_sub(8) & 7));
        out.push(0xF8 | (info.bit_depth.saturating_sub(8) & 7));
        out.push(0);
    }
    Some(out)
}

/// An `hvcC` record from the VPS, SPS and PPS NAL units.
pub(crate) fn build_hvcc(vps: &[&[u8]], sps: &[u8], pps: &[&[u8]]) -> Option<Vec<u8>> {
    let info = parse_hevc_sps(sps)?;
    let ptl = info.hevc_ptl?;
    let mut out = vec![1];
    out.extend_from_slice(&ptl[..1]);
    out.extend_from_slice(&ptl[1..5]);
    out.extend_from_slice(&ptl[5..11]);
    out.push(ptl[11]);
    out.extend_from_slice(&[0xF0, 0x00]);
    out.push(0xFC);
    out.push(0xFC | info.chroma_format);
    out.push(0xF8 | (info.bit_depth.saturating_sub(8) & 7));
    out.push(0xF8 | (info.bit_depth.saturating_sub(8) & 7));
    out.extend_from_slice(&[0, 0]);
    out.push(0x03);
    let arrays: [(u8, Vec<&[u8]>); 3] = [(32, vps.to_vec()), (33, vec![sps]), (34, pps.to_vec())];
    let arrays: Vec<_> = arrays.into_iter().filter(|(_, v)| !v.is_empty()).collect();
    out.push(arrays.len() as u8);
    for (ty, nals) in arrays {
        out.push(0x80 | ty);
        out.extend_from_slice(&(nals.len().min(u16::MAX as usize) as u16).to_be_bytes());
        for n in nals.iter().take(u16::MAX as usize) {
            if n.len() > u16::MAX as usize {
                return None;
            }
            out.extend_from_slice(&(n.len() as u16).to_be_bytes());
            out.extend_from_slice(n);
        }
    }
    Some(out)
}

/// The NAL units of an Annex B stream, without their start codes (and without the zero bytes
/// that end one before the next start code).
pub(crate) fn annexb_nals(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = vec![];
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i + 2] > 1 {
            i += 3;
        } else if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::with_capacity(starts.len());
    for (k, &s) in starts.iter().enumerate() {
        let mut e = starts.get(k + 1).map(|n| n - 3).unwrap_or(data.len());
        while e > s && data[e - 1] == 0 {
            e -= 1;
        }
        if e > s {
            out.push(&data[s..e]);
        }
    }
    out
}

/// `AudioSpecificConfig` bytes for AAC: object type, sampling rate, channels, and for SBR the
/// output rate (explicit hierarchical signalling).
pub(crate) fn build_asc(object_type: u8, rate: u32, channels: u8, sbr_output_rate: Option<u32>) -> Vec<u8> {
    const RATES: [u32; 13] = [96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350];
    let mut bits: Vec<bool> = vec![];
    let mut put = |v: u32, n: u32| {
        for i in (0..n).rev() {
            bits.push((v >> i) & 1 == 1);
        }
    };
    let rate_field = |put: &mut dyn FnMut(u32, u32), r: u32| match RATES.iter().position(|x| *x == r) {
        Some(i) => put(i as u32, 4),
        None => {
            put(15, 4);
            put(r & 0xFF_FFFF, 24);
        }
    };
    let aot = if sbr_output_rate.is_some() { 5 } else { object_type as u32 };
    put(aot, 5);
    rate_field(&mut put, rate);
    put(channels as u32, 4);
    if let Some(out) = sbr_output_rate {
        rate_field(&mut put, out);
        put(object_type as u32, 5);
    }
    let mut bytes = vec![0u8; bits.len().div_ceil(8)];
    for (i, b) in bits.iter().enumerate() {
        if *b {
            bytes[i / 8] |= 0x80 >> (i % 8);
        }
    }
    bytes
}

/// The AAC sampling rate for an `ADTS` or ASC frequency index.
pub(crate) fn aac_rate(index: u8) -> Option<u32> {
    const RATES: [u32; 13] = [96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350];
    RATES.get(index as usize).copied()
}
