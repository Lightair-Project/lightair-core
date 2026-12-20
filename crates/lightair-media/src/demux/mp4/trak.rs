//! One `trak`: its header, media header, handler, sample entry, sample tables and edits.

use bytes::Bytes;

use super::boxes::{Buf, children, find, path};
use super::edits;
use super::entry::{self, Entry};
use super::index::{Chunk, Cts, Index, Sizes, Sync, TimeRun};

/// What a `trak` box says, before it becomes a [`crate::packet::Track`].
#[derive(Debug, Clone)]
pub(super) struct Trak {
    pub id: u32,
    pub enabled: bool,
    /// The `tkhd` matrix's a, b, c, d (16.16).
    pub matrix: [i32; 4],
    /// `tkhd` width and height (16.16 rounded).
    pub tkhd_size: (u32, u32),
    pub timescale: u32,
    pub media_duration: u64,
    pub language: Option<String>,
    pub handler: [u8; 4],
    pub handler_name: Option<String>,
    pub udta_name: Option<String>,
    pub entry: Option<Entry>,
    /// Counts and decode times only (see [`build_index`]).
    pub index: Index,
    /// The sample table box, kept for building the full index when the track is read.
    pub stbl: Option<Bytes>,
    pub edits: Option<Vec<edits::Entry>>,
    /// Track ids this track's `tref/chap` names (its chapter text tracks).
    pub chapters: Vec<u32>,
    /// Audio pre-roll in samples (packets), from `sgpd` `roll`.
    pub roll: Option<u32>,
}

/// Parses a `trak` inside `moov` (`trak` is a slice of it). The sample tables are only counted
/// and timed here; [`build_index`] on [`Trak::stbl`] reads them in full.
pub(super) fn parse(moov: &Bytes, trak: &[u8], qt: bool, warn: &mut dyn FnMut(String)) -> Option<Trak> {
    let tkhd = find(trak, b"tkhd")?;
    let mut b = Buf::new(tkhd);
    let (v, flags) = b.version_flags()?;
    if v == 1 {
        b.skip(16)?;
    } else {
        b.skip(8)?;
    }
    let id = b.u32()?;
    b.skip(4)?;
    b.skip(if v == 1 { 8 } else { 4 })?;
    b.skip(8 + 2 + 2 + 2 + 2)?;
    // the matrix is stored a, b, u, c, d, v, x, y, w: the turn and mirror are a, b, c, d
    let (ma, mb, _u, mc, md) = (b.i32()?, b.i32()?, b.i32()?, b.i32()?, b.i32()?);
    let m = [ma, mb, mc, md];
    b.skip(4 + 3 * 4)?;
    let tw = b.u32().unwrap_or(0);
    let th = b.u32().unwrap_or(0);

    let mdia = find(trak, b"mdia")?;
    let mdhd = find(mdia, b"mdhd")?;
    let mut b = Buf::new(mdhd);
    let (mv, _) = b.version_flags()?;
    b.skip(if mv == 1 { 16 } else { 8 })?;
    let timescale = b.u32()?;
    let media_duration = if mv == 1 { b.u64()? } else { b.u32()? as u64 };
    let language = b.u16().map(language);

    let hdlr = find(mdia, b"hdlr");
    let (handler, handler_name) = hdlr.map(parse_hdlr).unwrap_or(([0; 4], None));
    let stbl = path(mdia, &[b"minf", b"stbl"]);

    let entry = stbl.and_then(|s| find(s, b"stsd")).and_then(|s| entry::parse_stsd(s, handler, qt));
    let index = match stbl {
        Some(s) => build_index(s, true, warn),
        None => Index::empty(),
    };
    let roll = stbl.and_then(roll_distance);

    let edits = path(trak, &[b"edts", b"elst"]).and_then(parse_elst);
    // its name: QuickTime's `name`, else `©nam`, else 3GPP `titl` (an MP4's, as Lightair writes it)
    let udta_name = find(trak, b"udta").and_then(|u| {
        find(u, b"name")
            .and_then(udta_text)
            .or_else(|| find(u, b"\xA9nam").and_then(udta_text))
            .or_else(|| find(u, b"titl").and_then(|t| t.get(6..)).and_then(udta_text))
    });
    let chapters = path(trak, &[b"tref", b"chap"])
        .map(|c| c.as_chunks::<4>().0.iter().map(|x| u32::from_be_bytes(*x)).collect())
        .unwrap_or_default();

    Some(Trak {
        id,
        enabled: flags & 1 != 0,
        matrix: m,
        tkhd_size: ((tw + 0x8000) >> 16, (th + 0x8000) >> 16),
        timescale,
        media_duration,
        language,
        handler,
        handler_name,
        udta_name,
        entry,
        index,
        stbl: stbl.map(|s| moov.slice_ref(s)),
        edits,
        chapters,
        roll,
    })
}

/// ISO 639-2/T packed in 15 bits, or a Macintosh language code below 0x400.
fn language(code: u16) -> String {
    if code == 0x7fff {
        return "und".into();
    }
    if code < 0x400 {
        const MAC: [&str; 34] = [
            "eng", "fra", "deu", "ita", "nld", "swe", "spa", "dan", "por", "nor", "heb", "jpn", "ara", "fin", "ell",
            "isl", "mlt", "tur", "hrv", "zho", "urd", "hin", "tha", "kor", "lit", "pol", "hun", "est", "lav", "smi",
            "fao", "fas", "rus", "zho",
        ];
        return MAC.get(code as usize).copied().unwrap_or("und").into();
    }
    let c = |s: u16| (((code >> s) & 0x1f) as u8 + 0x60) as char;
    let s: String = [c(10), c(5), c(0)].iter().collect();
    if s.chars().all(|ch| ch.is_ascii_lowercase()) { s } else { "und".into() }
}

fn parse_hdlr(d: &[u8]) -> ([u8; 4], Option<String>) {
    let mut b = Buf::new(d);
    let Some(_) = b.version_flags() else { return ([0; 4], None) };
    let _ = b.u32(); // QuickTime component type
    let Some(kind) = b.fourcc() else { return ([0; 4], None) };
    let _ = b.skip(12);
    let name = b.rest();
    // QuickTime writes a Pascal string; ISO a null-terminated one.
    let text = if !name.is_empty() && name[0] as usize == name.len() - 1 && name.len() > 1 { &name[1..] } else { name };
    let text = text.split(|&c| c == 0).next().unwrap_or(&[]);
    let s = String::from_utf8_lossy(text).trim().to_string();
    (kind, (!s.is_empty()).then_some(s))
}

/// A user-data text item: QuickTime's (length, language, text) form, an iTunes-style `data`
/// child, or plain bytes.
pub(super) fn udta_text(d: &[u8]) -> Option<String> {
    if d.len() >= 16 && &d[4..8] == b"data" {
        let s = String::from_utf8_lossy(d.get(16..)?).trim_end_matches('\0').trim().to_string();
        return (!s.is_empty()).then_some(s);
    }
    if d.len() >= 4 {
        let len = u16::from_be_bytes([d[0], d[1]]) as usize;
        if len > 0 && len + 4 <= d.len() && len + 4 >= d.len().saturating_sub(4) {
            let s = String::from_utf8_lossy(&d[4..4 + len]).trim_end_matches('\0').trim().to_string();
            return (!s.is_empty()).then_some(s);
        }
    }
    let s = String::from_utf8_lossy(d).trim_end_matches('\0').trim().to_string();
    (!s.is_empty()).then_some(s)
}

fn parse_elst(d: &[u8]) -> Option<Vec<edits::Entry>> {
    let mut b = Buf::new(d);
    let (v, _) = b.version_flags()?;
    let n = b.u32()? as usize;
    let each = if v == 1 { 20 } else { 12 };
    let n = n.min(b.remaining() / each);
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let (duration, media_time) =
            if v == 1 { (b.u64()?, b.u64()? as i64) } else { (b.u32()? as u64, b.i32()? as i64) };
        let rate = b.i32()?;
        out.push(edits::Entry { duration, media_time, rate });
    }
    Some(out)
}

/// `sgpd` `roll`: the audio pre-roll distance (negative: samples before).
fn roll_distance(stbl: &[u8]) -> Option<u32> {
    for g in children(stbl).filter(|b| &b.kind == b"sgpd") {
        let mut b = Buf::new(g.body);
        let (v, _) = b.version_flags()?;
        if &b.fourcc()? != b"roll" {
            continue;
        }
        if v == 1 {
            b.u32()?; // default_length
        } else if v >= 2 {
            b.u32()?; // default_sample_description_index
        }
        let n = b.u32()?;
        if n == 0 {
            continue;
        }
        if v == 1 {
            // A description length of 0 would put a length before each entry.
            let len = u32::from_be_bytes(g.body.get(8..12)?.try_into().ok()?);
            if len == 0 {
                b.u32()?;
            }
        }
        let d = b.i16()?;
        return Some(d.unsigned_abs() as u32);
    }
    None
}

fn table<'a>(stbl: &'a [u8], kind: &[u8; 4]) -> Option<(u8, Buf<'a>)> {
    let d = find(stbl, kind)?;
    let mut b = Buf::new(d);
    let (v, _) = b.version_flags()?;
    Some((v, b))
}

/// A table's entries of `N` bytes after its count, as many as the count says and the box holds.
fn entries<'a, const N: usize>(b: &mut Buf<'a>) -> &'a [[u8; N]] {
    let count = b.u32().unwrap_or(0) as usize;
    let all = b.rest().as_chunks::<N>().0;
    &all[..count.min(all.len())]
}

fn be32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

/// Builds the index from `stts`, `ctts`, `stss`, `stsc`, `stsz`/`stz2`, `stco`/`co64`, `sdtp`.
/// `light` reads only the sample count and the decode times (enough to describe a track
/// without reading it).
pub(super) fn build_index(stbl: &[u8], light: bool, warn: &mut dyn FnMut(String)) -> Index {
    let mut ix = Index::empty();
    // Sizes.
    let mut count: u32;
    if let Some((_, mut b)) = table(stbl, b"stsz") {
        let size = b.u32().unwrap_or(0);
        if size != 0 {
            count = b.u32().unwrap_or(0);
            ix.sizes = Sizes::Const(size);
        } else {
            let declared = Buf::new(b.rest()).u32().unwrap_or(0);
            let e = entries::<4>(&mut b);
            if e.len() < declared as usize {
                warn("the sample size table is cut short".into());
            }
            count = e.len() as u32;
            if !light {
                ix.sizes = Sizes::Each(e.iter().map(|x| u32::from_be_bytes(*x)).collect());
            }
        }
    } else if let Some((_, mut b)) = table(stbl, b"stz2") {
        let field = b.u32().unwrap_or(0) & 0xff;
        count = b.u32().unwrap_or(0);
        let bits = match field {
            4 | 8 | 16 => field as usize,
            _ => return ix,
        };
        let rest = b.rest();
        let n = (count as usize).min(rest.len() * 8 / bits);
        count = n as u32;
        if !light {
            let v = (0..n)
                .map(|i| match bits {
                    4 => {
                        let byte = rest[i / 2];
                        if i % 2 == 0 { (byte >> 4) as u32 } else { (byte & 0xf) as u32 }
                    }
                    8 => rest[i] as u32,
                    _ => u16::from_be_bytes([rest[2 * i], rest[2 * i + 1]]) as u32,
                })
                .collect();
            ix.sizes = Sizes::Each(v);
        }
    } else {
        return ix;
    }
    if count == 0 {
        return ix;
    }

    // Chunks.
    if !light {
        let mut offsets: Vec<u64> = Vec::new();
        if let Some((_, mut b)) = table(stbl, b"stco") {
            offsets = entries::<4>(&mut b).iter().map(|x| u32::from_be_bytes(*x) as u64).collect();
        } else if let Some((_, mut b)) = table(stbl, b"co64") {
            offsets = entries::<8>(&mut b).iter().map(|x| u64::from_be_bytes(*x)).collect();
        }
        let stsc: Vec<(u32, u32)> = match table(stbl, b"stsc") {
            Some((_, mut b)) => entries::<12>(&mut b).iter().map(|x| (be32(&x[0..]).max(1), be32(&x[4..]))).collect(),
            None => Vec::new(),
        };
        let mut chunks = Vec::with_capacity(offsets.len());
        let mut total: u64 = 0;
        let mut k = 0usize;
        for (c, &off) in offsets.iter().enumerate() {
            if total >= count as u64 {
                break;
            }
            let chunk_no = c as u32 + 1;
            while k + 1 < stsc.len() && stsc[k + 1].0 <= chunk_no {
                k += 1;
            }
            let per = match stsc.get(k) {
                Some(&(first, per)) if first <= chunk_no => per,
                _ => 0,
            };
            if per == 0 {
                continue;
            }
            chunks.push(Chunk { offset: off, first: total as u32 });
            total += per as u64;
        }
        if total < count as u64 {
            if total > 0 || !offsets.is_empty() {
                warn("the chunk tables cover fewer samples than the size table".into());
            }
            count = total as u32;
        }
        ix.chunks = chunks;
    }
    ix.n = count;

    // Decode times.
    let mut dts: i64 = 0;
    let mut i: u32 = 0;
    if let Some((_, mut b)) = table(stbl, b"stts") {
        for x in entries::<8>(&mut b) {
            let c = be32(&x[0..]);
            let delta = be32(&x[4..]);
            if c == 0 || i >= count {
                continue;
            }
            let c = c.min(count - i);
            match ix.times.last() {
                Some(r) if r.delta == delta => {}
                _ => ix.times.push(TimeRun { first: i, delta, dts }),
            }
            dts += c as i64 * delta as i64;
            i += c;
        }
    }
    if i < count {
        // Samples the time table doesn't cover last as long as the last one it does.
        let delta = ix.times.last().map(|r| r.delta).unwrap_or(1);
        if ix.times.last().map(|r| r.delta) != Some(delta) {
            ix.times.push(TimeRun { first: i, delta, dts });
        }
        dts += (count - i) as i64 * delta as i64;
    }
    ix.end_dts = dts;
    if light {
        return ix;
    }

    // Composition offsets.
    if let Some((_, mut b)) = table(stbl, b"ctts") {
        let e = entries::<8>(&mut b);
        let mut runs: Vec<(u32, i32)> = Vec::with_capacity(e.len().min(count as usize));
        let mut i: u32 = 0;
        for x in e {
            let c = be32(&x[0..]);
            let off = be32(&x[4..]) as i32;
            if c == 0 || i >= count {
                continue;
            }
            if runs.last().map(|r| r.1) != Some(off) {
                runs.push((i, off));
            }
            i = i.saturating_add(c).min(count);
        }
        if runs.iter().any(|r| r.1 != 0) {
            ix.cts = if runs.len() as u64 * 2 > count as u64 + 64 {
                let mut dense = vec![0i32; count as usize];
                for (k, &(f, o)) in runs.iter().enumerate() {
                    let end = runs.get(k + 1).map(|x| x.0).unwrap_or(count);
                    dense[f as usize..end as usize].fill(o);
                }
                Cts::Dense(dense)
            } else {
                Cts::Runs(runs)
            };
        }
    }

    // Sync samples.
    if let Some((_, mut b)) = table(stbl, b"stss") {
        let mut v: Vec<u32> = entries::<4>(&mut b)
            .iter()
            .map(|x| u32::from_be_bytes(*x))
            .filter(|&s| s >= 1 && s <= count)
            .map(|s| s - 1)
            .collect();
        if !v.is_sorted() {
            v.sort_unstable();
        }
        v.dedup();
        ix.sync = Sync::List(v);
    } else if let Some((_, b)) = table(stbl, b"sdtp") {
        // Without `stss` every sample is a sync sample, unless `sdtp` says some depend on others.
        let d = b.rest();
        if d.iter().take(count as usize).any(|&f| (f >> 4) & 3 == 1) {
            let v = (0..count.min(d.len() as u32)).filter(|&i| (d[i as usize] >> 4) & 3 != 1).collect();
            ix.sync = Sync::List(v);
        }
    }
    ix
}
