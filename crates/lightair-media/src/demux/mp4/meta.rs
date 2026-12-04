//! File-level metadata: `udta` items (QuickTime's `©nam`-style text), `meta`/`ilst` (iTunes
//! style, and QuickTime's `keys` form that phones write), Nero chapters (`chpl`), and the
//! `iTunSMPB` gapless numbers.

use super::boxes::{Buf, children, find};
use super::trak::udta_text;
use crate::demux::Metadata;

/// What the movie-level boxes say.
#[derive(Debug, Clone, Default)]
pub(super) struct MovieMeta {
    pub meta: Metadata,
    /// `iTunSMPB`: priming, padding and original length in samples.
    pub itun_smpb: Option<(u32, u32, u64)>,
}

/// Reads `moov/udta` and `moov/meta` (and `udta/meta`); `creation` is `mvhd`'s creation time,
/// used when no item gives a date. Chapter times come out in nanoseconds.
pub(super) fn parse(moov: &[u8], creation: Option<u64>) -> MovieMeta {
    let mut m = MovieMeta::default();
    if let Some(udta) = find(moov, b"udta") {
        for b in children(udta) {
            match &b.kind {
                b"\xa9nam" => set(&mut m.meta.title, udta_text(b.body)),
                b"\xa9ART" | b"\xa9aut" => set(&mut m.meta.artist, udta_text(b.body)),
                b"\xa9too" | b"\xa9swr" | b"\xa9enc" => set(&mut m.meta.encoder, udta_text(b.body)),
                b"\xa9day" => set(&mut m.meta.created, udta_text(b.body)),
                b"meta" => ilst(b.body, &mut m),
                b"chpl" => chpl(b.body, &mut m.meta.chapters),
                _ => {}
            }
        }
    }
    if let Some(meta) = find(moov, b"meta") {
        ilst(meta, &mut m);
    }
    if m.meta.created.is_none()
        && let Some(secs) = creation.filter(|&s| s > 0)
    {
        m.meta.created = Some(iso8601_from_1904(secs));
    }
    m
}

fn set(slot: &mut Option<String>, v: Option<String>) {
    if slot.is_none() {
        *slot = v;
    }
}

/// A `meta` box: ISO's is a full box, QuickTime's isn't.
fn meta_children(meta: &[u8]) -> &[u8] {
    if meta.len() >= 8 && &meta[4..8] == b"hdlr" { meta } else { meta.get(4..).unwrap_or(&[]) }
}

fn ilst(meta: &[u8], m: &mut MovieMeta) {
    let body = meta_children(meta);
    let keys: Vec<String> = find(body, b"keys")
        .map(|k| {
            let mut b = Buf::new(k);
            let mut out = Vec::new();
            if b.version_flags().is_none() {
                return out;
            }
            let n = b.u32().unwrap_or(0);
            for _ in 0..n {
                let Some(size) = b.u32() else { break };
                let Some(_ns) = b.u32() else { break };
                let Some(name) = b.bytes((size as usize).saturating_sub(8)) else { break };
                out.push(String::from_utf8_lossy(name).into_owned());
            }
            out
        })
        .unwrap_or_default();
    let Some(list) = find(body, b"ilst") else { return };
    for item in children(list) {
        let value = item_value(item.body);
        let kind = item.kind;
        let key_index = u32::from_be_bytes(kind) as usize;
        if !keys.is_empty() && key_index >= 1 && key_index <= keys.len() {
            let key = keys[key_index - 1].as_str();
            match key {
                "com.apple.quicktime.title" | "title" => set(&mut m.meta.title, value),
                "com.apple.quicktime.artist" | "com.apple.quicktime.author" | "artist" => {
                    set(&mut m.meta.artist, value)
                }
                "com.apple.quicktime.software" | "encoder" => set(&mut m.meta.encoder, value),
                "com.apple.quicktime.creationdate" => m.meta.created = value.or(m.meta.created.take()),
                _ => {}
            }
            continue;
        }
        match &kind {
            b"\xa9nam" => set(&mut m.meta.title, value),
            b"\xa9ART" | b"aART" => set(&mut m.meta.artist, value),
            b"\xa9too" | b"\xa9enc" | b"\xa9swr" => set(&mut m.meta.encoder, value),
            b"\xa9day" => set(&mut m.meta.created, value),
            b"----" => {
                let name = find(item.body, b"name").and_then(|n| n.get(4..)).map(String::from_utf8_lossy);
                if name.as_deref() == Some("iTunSMPB")
                    && let Some(v) = value
                {
                    m.itun_smpb = parse_smpb(&v);
                }
            }
            _ => {}
        }
    }
}

/// The text of an `ilst` item's `data` box.
fn item_value(item: &[u8]) -> Option<String> {
    let data = find(item, b"data")?;
    let mut b = Buf::new(data);
    let kind = b.u32()? & 0xff_ffff;
    b.u32()?; // locale
    let raw = b.rest();
    let s = match kind {
        2 => {
            let units: Vec<u16> = raw.as_chunks::<2>().0.iter().map(|c| u16::from_be_bytes(*c)).collect();
            String::from_utf16_lossy(&units)
        }
        1 | 0 | 4 => String::from_utf8_lossy(raw).into_owned(),
        _ => return None,
    };
    let s = s.trim_end_matches('\0').trim().to_string();
    (!s.is_empty()).then_some(s)
}

/// `iTunSMPB`: " 00000000 PPPPPPPP QQQQQQQQ LLLLLLLLLLLLLLLL …" (hex: priming, padding, length).
fn parse_smpb(v: &str) -> Option<(u32, u32, u64)> {
    let f: Vec<&str> = v.split_whitespace().collect();
    let priming = u32::from_str_radix(f.get(1)?, 16).ok()?;
    let padding = u32::from_str_radix(f.get(2)?, 16).ok()?;
    let length = u64::from_str_radix(f.get(3)?, 16).ok()?;
    Some((priming, padding, length))
}

/// Nero chapters: a full box, (version 1: 4 more bytes), a count, then 100 ns start times and
/// Pascal-string titles.
fn chpl(d: &[u8], out: &mut Vec<(i64, String)>) {
    let mut b = Buf::new(d);
    let Some((v, _)) = b.version_flags() else { return };
    if v == 1 {
        let _ = b.skip(4);
    }
    let Some(n) = b.u8() else { return };
    for _ in 0..n {
        let (Some(t), Some(len)) = (b.u64(), b.u8()) else { break };
        let Some(title) = b.bytes(len as usize) else { break };
        let ns = (t.min(i64::MAX as u64 / 100) as i64) * 100;
        out.push((ns, String::from_utf8_lossy(title).into_owned()));
    }
}

/// Seconds since 1904-01-01 (MP4 times) as an ISO 8601 UTC date and time.
pub(super) fn iso8601_from_1904(secs: u64) -> String {
    // 1904-01-01 to 1970-01-01.
    let unix = secs as i64 - 2_082_844_800;
    let days = unix.div_euclid(86_400);
    let rem = unix.rem_euclid(86_400);
    let (y, mo, d) = civil_from_days(days);
    format!("{y:04}-{mo:02}-{d:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem / 60 % 60, rem % 60)
}

/// Days since 1970-01-01 to a proleptic Gregorian date.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}
