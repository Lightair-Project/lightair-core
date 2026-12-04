//! What a file is, by its first bytes, never its extension.

use std::io::SeekFrom;
use std::path::Path;

use crate::Result;
use crate::demux::Source;

/// A file format, as recognised by its content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Format {
    Mp4,
    Mov,
    Matroska,
    WebM,
    Ogg,
    MpegTs,
    Wav,
    Aiff,
    Caf,
    Mp3,
    Flac,
    Adts,
    Png,
    Jpeg,
    Gif,
    WebP,
    Bmp,
    Tiff,
    Heic,
    Avif,
    /// Formats Lightair recognises and doesn't read (decision D6): named in the message.
    Avi,
    Asf,
    Flv,
    MpegPs,
    Unknown,
}

impl Format {
    /// The name people know it by ("MP4", "QuickTime movie", "AVI"…).
    pub fn name(self) -> &'static str {
        match self {
            Format::Mp4 => "MP4",
            Format::Mov => "QuickTime movie",
            Format::Matroska => "Matroska",
            Format::WebM => "WebM",
            Format::Ogg => "Ogg",
            Format::MpegTs => "MPEG transport stream",
            Format::Wav => "WAV",
            Format::Aiff => "AIFF",
            Format::Caf => "Core Audio file",
            Format::Mp3 => "MP3",
            Format::Flac => "FLAC",
            Format::Adts => "AAC",
            Format::Png => "PNG",
            Format::Jpeg => "JPEG",
            Format::Gif => "GIF",
            Format::WebP => "WebP",
            Format::Bmp => "BMP",
            Format::Tiff => "TIFF",
            Format::Heic => "HEIC",
            Format::Avif => "AVIF",
            Format::Avi => "AVI",
            Format::Asf => "Windows Media",
            Format::Flv => "Flash video",
            Format::MpegPs => "MPEG program stream",
            Format::Unknown => "unknown",
        }
    }

    /// A still picture (or an animated one read as stills).
    pub fn is_image(self) -> bool {
        matches!(
            self,
            Format::Png
                | Format::Jpeg
                | Format::Gif
                | Format::WebP
                | Format::Bmp
                | Format::Tiff
                | Format::Heic
                | Format::Avif
        )
    }
}

/// How many bytes [`sniff`] looks at.
pub const SNIFF_LEN: usize = 4096;

/// The format of data starting with `head` (up to [`SNIFF_LEN`] bytes).
///
/// An ID3v2 tag in front is skipped when what follows it is within `head`; a tag that runs past
/// the end is taken to lead an MP3 (use [`sniff_source`] or [`sniff_file`] to look beyond it).
pub fn sniff(head: &[u8]) -> Format {
    if let Some(f) = sniff_container(head) {
        return f;
    }
    if let Some(end) = id3v2_len(head) {
        if end >= head.len() {
            return Format::Mp3;
        }
        return sniff_audio_stream(&head[end..]).unwrap_or(Format::Mp3);
    }
    sniff_audio_stream(head).unwrap_or(Format::Unknown)
}

fn at(head: &[u8], o: usize, s: &[u8]) -> bool {
    head.len() >= o + s.len() && &head[o..o + s.len()] == s
}

/// Formats with a signature at a fixed place.
fn sniff_container(head: &[u8]) -> Option<Format> {
    let at = |o: usize, s: &[u8]| at(head, o, s);
    if at(4, b"ftyp") {
        return Some(sniff_ftyp(head));
    }
    if at(0, &[0x1A, 0x45, 0xDF, 0xA3]) {
        return Some(sniff_ebml(head));
    }
    if at(0, b"OggS") {
        return Some(Format::Ogg);
    }
    if at(8, b"WAVE") && (at(0, b"RIFF") || at(0, b"RF64") || at(0, b"BW64")) {
        return Some(Format::Wav);
    }
    if at(0, b"RIFF") && at(8, b"WEBP") {
        return Some(Format::WebP);
    }
    if at(0, b"RIFF") && (at(8, b"AVI ") || at(8, b"AVIX")) {
        return Some(Format::Avi);
    }
    if at(0, b"FORM") && (at(8, b"AIFF") || at(8, b"AIFC")) {
        return Some(Format::Aiff);
    }
    if at(0, b"caff") {
        return Some(Format::Caf);
    }
    if at(0, b"fLaC") {
        return Some(Format::Flac);
    }
    if at(0, b"\x89PNG\r\n\x1a\n") {
        return Some(Format::Png);
    }
    if at(0, &[0xFF, 0xD8, 0xFF]) {
        return Some(Format::Jpeg);
    }
    if at(0, b"GIF87a") || at(0, b"GIF89a") {
        return Some(Format::Gif);
    }
    if at(0, b"II*\0") || at(0, b"MM\0*") || at(0, b"II+\0") || at(0, b"MM\0+") {
        return Some(Format::Tiff);
    }
    if at(0, b"BM") && is_bmp(head) {
        return Some(Format::Bmp);
    }
    if at(0, &[0x30, 0x26, 0xB2, 0x75, 0x8E, 0x66, 0xCF, 0x11, 0xA6, 0xD9, 0x00, 0xAA, 0x00, 0x62, 0xCE, 0x6C]) {
        return Some(Format::Asf);
    }
    if at(0, b"FLV\x01") {
        return Some(Format::Flv);
    }
    if at(0, &[0x00, 0x00, 0x01, 0xBA]) {
        return Some(Format::MpegPs);
    }
    if is_mpeg_ts(head) {
        return Some(Format::MpegTs);
    }
    if is_quicktime_atoms(head) {
        return Some(Format::Mov);
    }
    None
}

/// MP4 family by `ftyp`: the major brand, and for the generic image brands the compatible ones.
fn sniff_ftyp(head: &[u8]) -> Format {
    if head.len() < 12 {
        return Format::Mp4;
    }
    let major = &head[8..12];
    let size = u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as usize;
    // Compatible brands follow the major brand and its minor version.
    let end = if size >= 16 { size.min(head.len()) } else { head.len().min(32) };
    let compat = if end > 16 { head[16..end].as_chunks::<4>().0 } else { &[] };
    let has = |b: &[u8; 4]| major == b || compat.contains(b);
    match major {
        b"qt  " => Format::Mov,
        b"avif" | b"avis" => Format::Avif,
        b"heic" | b"heix" | b"heim" | b"heis" | b"hevm" | b"hevs" => Format::Heic,
        b"mif1" | b"msf1" | b"miaf" => {
            if has(b"avif") || has(b"avis") {
                Format::Avif
            } else {
                Format::Heic
            }
        }
        _ => Format::Mp4,
    }
}

/// An EBML header's DocType: `webm` is WebM, anything else Matroska.
fn sniff_ebml(head: &[u8]) -> Format {
    // Element ids and sizes are variable-length integers: the length is the leading zeros + 1.
    fn vint(b: &[u8], keep_marker: bool) -> Option<(u64, usize)> {
        let first = *b.first()?;
        let len = first.leading_zeros() as usize + 1;
        if len > 8 || b.len() < len {
            return None;
        }
        let mut v = if keep_marker { first as u64 } else { (first as u64) & ((1u64 << (8 - len)) - 1) };
        for x in &b[1..len] {
            v = (v << 8) | *x as u64;
        }
        Some((v, len))
    }
    let Some((_, id_len)) = vint(head, true) else { return Format::Matroska };
    let Some((size, size_len)) = vint(&head[id_len..], false) else { return Format::Matroska };
    let body_start = id_len + size_len;
    let body_end = body_start.saturating_add(size as usize).min(head.len());
    let mut p = body_start;
    while p < body_end {
        let Some((id, il)) = vint(&head[p..body_end], true) else { break };
        let Some((sz, sl)) = vint(&head[p + il..body_end], false) else { break };
        let data = p + il + sl;
        let data_end = data.saturating_add(sz as usize).min(body_end);
        if id == 0x4282 {
            let doc = &head[data..data_end];
            let doc = doc.split(|b| *b == 0).next().unwrap_or(doc);
            return if doc.eq_ignore_ascii_case(b"webm") { Format::WebM } else { Format::Matroska };
        }
        p = data_end;
    }
    Format::Matroska
}

/// 0x47 at every packet start for 188-byte packets, or for 192-byte ones (a 4-byte time stamp
/// before each).
fn is_mpeg_ts(head: &[u8]) -> bool {
    let run = |first: usize, stride: usize| {
        let mut n = 0;
        let mut o = first;
        while o < head.len() {
            if head[o] != 0x47 {
                return false;
            }
            n += 1;
            o += stride;
        }
        // One packet alone is no evidence; two or more at the right distance are.
        n >= 3 || (n >= 2 && head.len() < 3 * stride)
    };
    if run(0, 188) || run(4, 192) {
        return true;
    }
    // junk before the first packet: five sync bytes in a row at a packet distance, within the
    // first few kilobytes
    [(188usize, 0usize), (192, 4), (204, 0)].into_iter().any(|(stride, lead)| {
        (0..TS_SCAN)
            .any(|off| head.len() > off + lead + 4 * stride && (0..5).all(|k| head[off + lead + k * stride] == 0x47))
    })
}

/// How far into a file a transport stream's first packet may be.
pub(crate) const TS_SCAN: usize = 4096;

/// A QuickTime file without `ftyp` starts with one of its top-level atoms.
fn is_quicktime_atoms(head: &[u8]) -> bool {
    if head.len() < 12 {
        return false;
    }
    let size = u32::from_be_bytes([head[0], head[1], head[2], head[3]]);
    let kind = &head[4..8];
    let known = matches!(kind, b"moov" | b"mdat" | b"wide" | b"free" | b"skip" | b"pnot" | b"junk");
    known && (size == 0 || size == 1 || size >= 8)
}

fn is_bmp(head: &[u8]) -> bool {
    if head.len() < 18 {
        return false;
    }
    let dib = u32::from_le_bytes([head[14], head[15], head[16], head[17]]);
    matches!(dib, 12 | 16 | 40 | 52 | 56 | 64 | 108 | 124)
}

/// The size of an ID3v2 tag at the start of `head`, header and footer included.
pub(crate) fn id3v2_len(head: &[u8]) -> Option<usize> {
    if head.len() < 10 || &head[..3] != b"ID3" || head[3] == 0xFF || head[4] == 0xFF {
        return None;
    }
    if head[6..10].iter().any(|b| b & 0x80 != 0) {
        return None;
    }
    let size = head[6..10].iter().fold(0usize, |a, b| (a << 7) | *b as usize);
    let footer = if head[5] & 0x10 != 0 { 10 } else { 0 };
    Some(10 + size + footer)
}

/// Raw audio streams, which have no magic of their own beyond a frame header: FLAC (after a tag),
/// ADTS and MPEG audio.
fn sniff_audio_stream(data: &[u8]) -> Option<Format> {
    if at(data, 0, b"fLaC") {
        return Some(Format::Flac);
    }
    // ADTS first: its layer bits are 00, which MPEG audio reserves, so the two never overlap. A
    // stream starts on a frame, so only offset 0 counts (scanning would find false headers in
    // MP3 data).
    if data.len() >= 7 && data[0] == 0xFF && data[1] & 0xF6 == 0xF0 && adts_chain(data, 0) {
        return Some(Format::Adts);
    }
    let scan = data.len().min(2048);
    for o in 0..scan {
        if data.len() >= o + 4 && data[o] == 0xFF && data[o + 1] & 0xE0 == 0xE0 && mpa_chain(data, o) {
            return Some(Format::Mp3);
        }
    }
    None
}

/// The length of an ADTS frame whose header is at the start of `h`, if it is a valid header.
pub(crate) fn adts_frame_len(h: &[u8]) -> Option<usize> {
    if h.len() < 7 || h[0] != 0xFF || h[1] & 0xF6 != 0xF0 {
        return None;
    }
    let freq = (h[2] >> 2) & 0x0F;
    if freq >= 13 {
        return None;
    }
    let len = (((h[3] & 0x03) as usize) << 11) | ((h[4] as usize) << 3) | ((h[5] as usize) >> 5);
    let header = if h[1] & 1 == 0 { 9 } else { 7 };
    (len >= header).then_some(len)
}

/// Two consecutive valid ADTS headers (one when the data ends right after the first frame).
fn adts_chain(data: &[u8], o: usize) -> bool {
    let Some(l1) = adts_frame_len(&data[o..]) else { return false };
    let next = o + l1;
    if next == data.len() {
        return true;
    }
    if next + 7 > data.len() {
        // The second header is beyond what's been read; the first is the only evidence.
        return true;
    }
    adts_frame_len(&data[next..]).is_some()
}

/// The length of an MPEG audio frame whose header is at the start of `h`, if it is a valid one.
fn mpa_frame_len(h: &[u8]) -> Option<usize> {
    if h.len() < 4 || h[0] != 0xFF || h[1] & 0xE0 != 0xE0 {
        return None;
    }
    let version = (h[1] >> 3) & 3; // 0: 2.5, 1: reserved, 2: MPEG-2, 3: MPEG-1
    let layer = (h[1] >> 1) & 3; // 1: III, 2: II, 3: I, 0: reserved
    let bitrate = (h[2] >> 4) as usize;
    let rate = ((h[2] >> 2) & 3) as usize;
    let pad = ((h[2] >> 1) & 1) as usize;
    if version == 1 || layer == 0 || bitrate == 0 || bitrate == 15 || rate == 3 {
        return None;
    }
    const RATES: [[usize; 3]; 4] = [[11025, 12000, 8000], [0, 0, 0], [22050, 24000, 16000], [44100, 48000, 32000]];
    const V1: [[usize; 15]; 3] = [
        [0, 32, 64, 96, 128, 160, 192, 224, 256, 288, 320, 352, 384, 416, 448],
        [0, 32, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384],
        [0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320],
    ];
    const V2: [[usize; 15]; 2] = [
        [0, 32, 48, 56, 64, 80, 96, 112, 128, 144, 160, 176, 192, 224, 256],
        [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160],
    ];
    let sr = RATES[version as usize][rate];
    let kbps = if version == 3 {
        V1[(3 - layer) as usize][bitrate]
    } else if layer == 3 {
        V2[0][bitrate]
    } else {
        V2[1][bitrate]
    } * 1000;
    Some(match layer {
        3 => (12 * kbps / sr + pad) * 4,
        1 if version != 3 => 72 * kbps / sr + pad,
        _ => 144 * kbps / sr + pad,
    })
}

/// A run of valid MPEG audio frame headers, each where the last one's length says the next
/// starts: three of them, or as many as the data holds if it ends sooner.
fn mpa_chain(data: &[u8], o: usize) -> bool {
    let mut p = o;
    let mut n = 0;
    while n < 3 {
        let Some(l) = mpa_frame_len(&data[p..]) else { return false };
        n += 1;
        p += l;
        if p + 4 > data.len() {
            // Ran out of data after a valid frame: enough if there were two, or the frame ends
            // the data exactly.
            return n >= 2 || p == data.len();
        }
    }
    true
}

/// Reads the start of `src` and sniffs it, looking past a long ID3v2 tag; the position is left
/// wherever reading stopped.
pub fn sniff_source(src: &mut dyn Source) -> Result<Format> {
    let head = read_chunk(src)?;
    if let Some(end) = id3v2_len(&head)
        && end >= head.len()
        && sniff_container(&head).is_none()
    {
        src.seek(SeekFrom::Start(end as u64))?;
        let after = read_chunk(src)?;
        if after.is_empty() {
            return Ok(Format::Mp3);
        }
        return Ok(sniff_container(&after)
            .filter(|f| matches!(f, Format::Flac))
            .or_else(|| sniff_audio_stream(&after))
            .unwrap_or(Format::Mp3));
    }
    Ok(sniff(&head))
}

fn read_chunk(src: &mut dyn Source) -> Result<Vec<u8>> {
    let mut head = vec![0u8; SNIFF_LEN];
    let mut n = 0;
    while n < head.len() {
        let r = src.read(&mut head[n..])?;
        if r == 0 {
            break;
        }
        n += r;
    }
    head.truncate(n);
    Ok(head)
}

/// Sniffs a file by its content.
pub fn sniff_file(path: &Path) -> Result<Format> {
    let mut src = crate::demux::open_file(path)?;
    sniff_source(&mut *src)
}
