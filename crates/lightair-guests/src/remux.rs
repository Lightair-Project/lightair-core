//! A guest's own recording made proper once its pieces are joined, before anyone reads it.
//!
//! Browsers record with MediaRecorder, whose files are written for streaming, not editing:
//!
//! - **WebM** (Chrome, Edge, Firefox): the segment and every cluster have an unknown size, there's
//!   no duration, no seek index (cues) and no frame rate. Rewritten here at the level of its
//!   elements (RFC 9559, the WebM profile): the clusters' bytes copied as they are (every frame
//!   keeps its timestamp), each with its real size; the duration from the last frame's end; cues
//!   at each cluster's first keyframe; a seek head pointing at the headers and the cues; the
//!   picture track's `DefaultDuration` from its frames' usual spacing, so its constant rate is
//!   known (the frames' own timestamps still say when each one is). A cluster cut off at the end
//!   (the tab closed mid-write) is kept up to its last whole frame.
//! - **MP4** (Safari): fragmented (`moof` after `moof`). Checked box by box: a box cut off at the
//!   end is taken off; when it has no random-access index (`mfra`), one is added with an entry
//!   for each fragment of each track, so a reader finds any time and the end at once.
//! - **WAV** (lossless sound, Music and Max quality): kept exactly as joined.
//!
//! Nothing here comes from other projects' code; the formats are read from their specifications.

use std::fs::{File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// Makes the joined file at `path` (a `container` of the protocol: `webm`, `mp4` or `pcm`)
/// proper, in place. On an error the file is left as it was (still playable, only slower to
/// seek).
pub(crate) fn finish(path: &Path, container: &str) -> io::Result<()> {
    match container {
        "webm" => webm(path),
        "mp4" => mp4(path),
        _ => Ok(()),
    }
}

// ---------------------------------------------------------------- WebM

const SEGMENT: u32 = 0x1853_8067;
const SEEK_HEAD: u32 = 0x114D_9B74;
const SEEK: u32 = 0x4DBB;
const SEEK_ID: u32 = 0x53AB;
const SEEK_POSITION: u32 = 0x53AC;
const INFO: u32 = 0x1549_A966;
const TIMESTAMP_SCALE: u32 = 0x2A_D7B1;
const DURATION: u32 = 0x4489;
const TRACKS: u32 = 0x1654_AE6B;
const TRACK_ENTRY: u32 = 0xAE;
const TRACK_NUMBER: u32 = 0xD7;
const TRACK_TYPE: u32 = 0x83;
const DEFAULT_DURATION: u32 = 0x23_E383;
const CLUSTER: u32 = 0x1F43_B675;
const TIMESTAMP: u32 = 0xE7;
const SIMPLE_BLOCK: u32 = 0xA3;
const BLOCK_GROUP: u32 = 0xA0;
const BLOCK: u32 = 0xA1;
const BLOCK_DURATION: u32 = 0x9B;
const REFERENCE_BLOCK: u32 = 0xFB;
const CUES: u32 = 0x1C53_BB6B;
const CUE_POINT: u32 = 0xBB;
const CUE_TIME: u32 = 0xB3;
const CUE_TRACK_POSITIONS: u32 = 0xB7;
const CUE_TRACK: u32 = 0xF7;
const CUE_CLUSTER_POSITION: u32 = 0xF1;
const TAGS: u32 = 0x1254_C367;
const CHAPTERS: u32 = 0x1043_A770;
const ATTACHMENTS: u32 = 0x1941_A469;
const VOID: u32 = 0xEC;
const CRC32: u32 = 0xBF;

/// Elements that sit directly in the segment: one of them ends a cluster of unknown size.
const TOP_LEVEL: [u32; 8] = [CLUSTER, CUES, TAGS, CHAPTERS, ATTACHMENTS, SEEK_HEAD, INFO, TRACKS];

/// The most a header element (Info, Tracks, Tags…) is read into memory.
const MOST_HEADER: u64 = 4 << 20;

/// An element's header: its id, its body's size (`None`: unknown) and where its body starts.
struct Head {
    id: u32,
    size: Option<u64>,
    body: u64,
}

/// Reads an element's header at the reader's position (`None` at the end of the file).
fn head<R: Read + Seek>(r: &mut R) -> io::Result<Option<Head>> {
    let mut first = [0u8; 1];
    if r.read(&mut first)? == 0 {
        return Ok(None);
    }
    let n = first[0].leading_zeros() as usize + 1;
    if n > 4 {
        return Err(bad("an element id longer than 4 bytes"));
    }
    let mut id = first[0] as u32;
    for _ in 1..n {
        let mut b = [0u8; 1];
        r.read_exact(&mut b)?;
        id = id << 8 | b[0] as u32;
    }
    let mut s = [0u8; 1];
    r.read_exact(&mut s)?;
    let len = s[0].leading_zeros() as usize + 1;
    if len > 8 {
        return Err(bad("a size longer than 8 bytes"));
    }
    let mut size = (s[0] as u64) & (0xFF >> len);
    let mut all_ones = size == (0xFF >> len) as u64;
    for _ in 1..len {
        let mut b = [0u8; 1];
        r.read_exact(&mut b)?;
        size = size << 8 | b[0] as u64;
        all_ones &= b[0] == 0xFF;
    }
    let body = r.stream_position()?;
    Ok(Some(Head { id, size: (!all_ones).then_some(size), body }))
}

/// A variable-length integer at the start of `d` (a block's track number): its value and length.
fn vint(d: &[u8]) -> Option<(u64, usize)> {
    let first = *d.first()?;
    let len = first.leading_zeros() as usize + 1;
    if len > 8 || d.len() < len {
        return None;
    }
    let mut v = (first as u64) & (0xFF >> len);
    for b in &d[1..len] {
        v = v << 8 | *b as u64;
    }
    Some((v, len))
}

fn bad(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what.to_string())
}

/// The children of an element's body held in memory: (id, body).
fn children(mut d: &[u8]) -> Vec<(u32, &[u8])> {
    let mut out = Vec::new();
    while !d.is_empty() {
        let mut c = io::Cursor::new(d);
        let Ok(Some(h)) = head(&mut c) else { break };
        let start = h.body as usize;
        let Some(size) = h.size.map(|s| s as usize).filter(|s| start + s <= d.len()) else { break };
        out.push((h.id, &d[start..start + size]));
        d = &d[start + size..];
    }
    out
}

fn uint_of(d: &[u8]) -> u64 {
    d.iter().take(8).fold(0, |v, b| v << 8 | *b as u64)
}

fn put_id(out: &mut Vec<u8>, id: u32) {
    let bytes = id.to_be_bytes();
    let skip = bytes.iter().position(|&b| b != 0).unwrap_or(3);
    out.extend_from_slice(&bytes[skip..]);
}

fn put_size(out: &mut Vec<u8>, size: u64) {
    let n = (1..=8).find(|&n| size < (1u64 << (7 * n)) - 1).unwrap_or(8);
    let v = size | (1u64 << (7 * n));
    out.extend_from_slice(&v.to_be_bytes()[8 - n..]);
}

fn element(out: &mut Vec<u8>, id: u32, body: &[u8]) {
    put_id(out, id);
    put_size(out, body.len() as u64);
    out.extend_from_slice(body);
}

fn uint(out: &mut Vec<u8>, id: u32, v: u64) {
    let n = (1..=8).find(|&n| n == 8 || v < (1u64 << (8 * n))).unwrap_or(8);
    element(out, id, &v.to_be_bytes()[8 - n..]);
}

/// An unsigned integer always 8 bytes long (the seek head's positions: its size never changes).
fn uint8(out: &mut Vec<u8>, id: u32, v: u64) {
    element(out, id, &v.to_be_bytes());
}

/// A frame (block) of a track.
#[derive(Clone, Copy)]
struct Frame {
    track: u64,
    /// In the segment's ticks.
    time: i64,
    key: bool,
    duration: Option<u64>,
}

/// A cluster of the source: where its children's bytes are, and its frames.
struct Cluster {
    from: u64,
    len: u64,
    frames: Vec<Frame>,
}

/// What a pass over the source found.
#[derive(Default)]
struct Found {
    ebml: Vec<u8>,
    info: Vec<u8>,
    tracks: Vec<u8>,
    /// Other headers kept as they are (tags, chapters, attachments, unknown elements): their
    /// whole bytes' place in the source.
    kept: Vec<(u32, u64, u64)>,
    clusters: Vec<Cluster>,
}

fn webm(path: &Path) -> io::Result<()> {
    let found = read_webm(path)?;
    if found.clusters.is_empty() {
        return Err(bad("no clusters"));
    }
    let tmp = sibling(path, "remux");
    let r = write_webm(path, &tmp, &found);
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
        return r;
    }
    std::fs::rename(&tmp, path)
}

fn sibling(path: &Path, ext: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{ext}"));
    path.with_file_name(name)
}

fn read_webm(path: &Path) -> io::Result<Found> {
    let file = File::open(path)?;
    let end = file.metadata()?.len();
    let mut r = BufReader::with_capacity(64 << 10, file);
    let mut found = Found::default();
    // the EBML header, as it is
    let h = head(&mut r)?.ok_or_else(|| bad("empty"))?;
    if h.id != 0x1A45_DFA3 {
        return Err(bad("not a WebM file"));
    }
    let size = h.size.filter(|s| *s < 4096).ok_or_else(|| bad("an EBML header of no size"))?;
    let mut ebml = vec![0u8; h.body as usize + size as usize];
    r.seek(SeekFrom::Start(0))?;
    r.read_exact(&mut ebml)?;
    found.ebml = ebml;
    let seg = head(&mut r)?.ok_or_else(|| bad("no segment"))?;
    if seg.id != SEGMENT {
        return Err(bad("no segment"));
    }
    let seg_end = seg.size.map_or(end, |s| (seg.body + s).min(end));
    let mut at = seg.body;
    while at < seg_end {
        r.seek(SeekFrom::Start(at))?;
        let Some(h) = head(&mut r).ok().flatten() else { break };
        match h.id {
            CLUSTER => {
                let limit = h.size.map_or(seg_end, |s| (h.body + s).min(seg_end));
                let (cluster, next) = read_cluster(&mut r, h.body, limit)?;
                if !cluster.frames.is_empty() {
                    found.clusters.push(cluster);
                }
                if next <= at {
                    break;
                }
                at = next;
            }
            _ => {
                // anything else has a size (an unknown one here ends the file's readable part)
                let Some(size) = h.size.filter(|s| h.body + s <= seg_end) else { break };
                let next = h.body + size;
                match h.id {
                    INFO | TRACKS if size <= MOST_HEADER => {
                        let mut body = vec![0u8; size as usize];
                        r.read_exact(&mut body)?;
                        if h.id == INFO {
                            found.info = body;
                        } else {
                            found.tracks = body;
                        }
                    }
                    // written again here
                    SEEK_HEAD | CUES | VOID | CRC32 => {}
                    _ => found.kept.push((h.id, at, next - at)),
                }
                at = next;
            }
        }
    }
    if found.tracks.is_empty() {
        return Err(bad("no tracks"));
    }
    Ok(found)
}

/// A cluster's children from `from` up to `limit` (its end, or the segment's for an unknown
/// size, where the next top-level element ends it): its frames, and where the next element is.
fn read_cluster<R: Read + Seek>(r: &mut R, from: u64, limit: u64) -> io::Result<(Cluster, u64)> {
    let mut cluster = Cluster { from, len: 0, frames: Vec::new() };
    let mut time: i64 = 0;
    let mut at = from;
    while at < limit {
        r.seek(SeekFrom::Start(at))?;
        let Some(h) = head(r).ok().flatten() else { break };
        if TOP_LEVEL.contains(&h.id) {
            break;
        }
        // a child cut off by the file's end: the cluster ends before it
        let Some(size) = h.size.filter(|s| h.body + s <= limit) else { break };
        match h.id {
            TIMESTAMP => {
                let mut b = vec![0u8; size.min(8) as usize];
                r.read_exact(&mut b)?;
                time = uint_of(&b) as i64;
            }
            SIMPLE_BLOCK => {
                let mut b = [0u8; 12];
                let n = r.read(&mut b[..size.min(12) as usize])?;
                if let Some(bh) = block_head(&b[..n], time) {
                    // a SimpleBlock: the track number, a 16-bit time, then its flags (0x80: a keyframe)
                    let key = b.get(bh.track_len + 2).is_some_and(|flags| flags & 0x80 != 0);
                    cluster.frames.push(Frame { key, ..bh.frame });
                }
            }
            BLOCK_GROUP if size <= MOST_HEADER => {
                let mut body = vec![0u8; size as usize];
                r.read_exact(&mut body)?;
                let kids = children(&body);
                let referenced = kids.iter().any(|(id, _)| *id == REFERENCE_BLOCK);
                let duration = kids.iter().find(|(id, _)| *id == BLOCK_DURATION).map(|(_, d)| uint_of(d));
                if let Some((_, b)) = kids.iter().find(|(id, _)| *id == BLOCK)
                    && let Some(f) = block_head(b, time)
                {
                    cluster.frames.push(Frame { key: !referenced, duration, ..f.frame });
                }
            }
            _ => {}
        }
        at = h.body + size;
        cluster.len = at - from;
    }
    let next = at.max(from + cluster.len);
    Ok((cluster, next))
}

struct BlockHead {
    frame: Frame,
    track_len: usize,
}

/// A block's track and time (from the start of its bytes).
fn block_head(d: &[u8], cluster_time: i64) -> Option<BlockHead> {
    let (track, len) = vint(d)?;
    let rel = i16::from_be_bytes([*d.get(len)?, *d.get(len + 1)?]) as i64;
    Some(BlockHead { frame: Frame { track, time: cluster_time + rel, key: false, duration: None }, track_len: len })
}

/// A track's number and type (1 video, 2 audio), and its DefaultDuration if it has one.
fn track_facts(entry: &[u8]) -> (u64, u64, Option<u64>) {
    let mut number = 0;
    let mut kind = 0;
    let mut default = None;
    for (id, d) in children(entry) {
        match id {
            TRACK_NUMBER => number = uint_of(d),
            TRACK_TYPE => kind = uint_of(d),
            DEFAULT_DURATION => default = Some(uint_of(d)),
            _ => {}
        }
    }
    (number, kind, default)
}

/// The usual spacing of a track's frames (ns), from the middle of their spacings.
fn usual_spacing(times: &mut [i64], scale: u64) -> Option<u64> {
    times.sort_unstable();
    let mut gaps: Vec<i64> = times.windows(2).map(|w| w[1] - w[0]).filter(|g| *g > 0).collect();
    if gaps.len() < 2 {
        return None;
    }
    let mid = gaps.len() / 2;
    let (_, g, _) = gaps.select_nth_unstable(mid);
    Some(*g as u64 * scale)
}

fn write_webm(src: &Path, out: &Path, found: &Found) -> io::Result<()> {
    // the segment's ticks in ns
    let info_kids = children(&found.info);
    let scale = info_kids.iter().find(|(id, _)| *id == TIMESTAMP_SCALE).map_or(1_000_000, |(_, d)| uint_of(d).max(1));
    let frames = || found.clusters.iter().flat_map(|c| c.frames.iter());
    // each track: its type and how long its frames usually last
    let entries: Vec<&[u8]> =
        children(&found.tracks).into_iter().filter(|(id, _)| *id == TRACK_ENTRY).map(|(_, d)| d).collect();
    let facts: Vec<(u64, u64, Option<u64>)> = entries.iter().map(|e| track_facts(e)).collect();
    let spacing = |track: u64| {
        let mut times: Vec<i64> = frames().filter(|f| f.track == track).map(|f| f.time).collect();
        usual_spacing(&mut times, scale)
    };
    let spacings: Vec<Option<u64>> = facts.iter().map(|(n, _, d)| d.or_else(|| spacing(*n))).collect();
    // the picture's rate: its DefaultDuration (ns), added where it isn't said
    let mut tracks = Vec::new();
    for (i, entry) in entries.iter().enumerate() {
        let (_, kind, had) = facts[i];
        let mut body = entry.to_vec();
        if kind == 1
            && had.is_none()
            && let Some(ns) = spacings[i]
        {
            uint(&mut body, DEFAULT_DURATION, ns);
        }
        element(&mut tracks, TRACK_ENTRY, &body);
    }
    // the duration: the end of the last frame (its own duration, else its track's usual one)
    let end_ticks = frames()
        .map(|f| {
            let i = facts.iter().position(|(n, _, _)| *n == f.track);
            let own = f.duration.map(|d| d as i64);
            let usual = i.and_then(|i| spacings[i]).map(|ns| (ns / scale) as i64);
            f.time + own.or(usual).unwrap_or(0)
        })
        .max()
        .unwrap_or(0)
        .max(0);
    let mut info = Vec::new();
    for (id, d) in &info_kids {
        if *id != DURATION {
            element(&mut info, *id, d);
        }
    }
    element(&mut info, DURATION, &(end_ticks as f64).to_be_bytes());
    let mut info_el = Vec::new();
    element(&mut info_el, INFO, &info);
    let mut tracks_el = Vec::new();
    element(&mut tracks_el, TRACKS, &tracks);
    // the cues: the picture track's keyframes (else the first track's first frame), one per cluster
    let picture = facts.iter().find(|(_, k, _)| *k == 1).map(|(n, _, _)| *n);
    let cue_track = picture.or_else(|| facts.first().map(|(n, _, _)| *n)).unwrap_or(1);
    // the seek head, its size fixed (8-byte positions): Info, Tracks, Cues, Tags
    let seek_ids: Vec<u32> = [INFO, TRACKS, CUES]
        .into_iter()
        .chain(found.kept.iter().map(|k| k.0).filter(|id| *id == TAGS).take(1))
        .collect();
    let seek_head = |positions: &[u64]| {
        let mut body = Vec::new();
        for (id, pos) in seek_ids.iter().zip(positions) {
            let mut seek = Vec::new();
            let mut idb = Vec::new();
            put_id(&mut idb, *id);
            element(&mut seek, SEEK_ID, &idb);
            uint8(&mut seek, SEEK_POSITION, *pos);
            element(&mut body, SEEK, &seek);
        }
        let mut el = Vec::new();
        element(&mut el, SEEK_HEAD, &body);
        el
    };
    let seek_len = seek_head(&vec![0; seek_ids.len()]).len() as u64;
    // where everything goes (positions from the segment's data)
    let info_at = seek_len;
    let tracks_at = info_at + info_el.len() as u64;
    let mut at = tracks_at + tracks_el.len() as u64;
    let mut kept_at = Vec::new();
    for (_, _, len) in &found.kept {
        kept_at.push(at);
        at += len;
    }
    // each cluster: its id (4), an 8-byte size, its children as they were
    let mut cluster_at = Vec::new();
    for c in &found.clusters {
        cluster_at.push(at);
        at += 4 + 8 + c.len;
    }
    let cues_at = at;
    let mut cues = Vec::new();
    for (c, pos) in found.clusters.iter().zip(&cluster_at) {
        let first = c.frames.iter().find(|f| f.track == cue_track && (f.key || picture.is_none()));
        if let Some(f) = first {
            let mut positions = Vec::new();
            uint(&mut positions, CUE_TRACK, cue_track);
            uint(&mut positions, CUE_CLUSTER_POSITION, *pos);
            let mut point = Vec::new();
            uint(&mut point, CUE_TIME, f.time.max(0) as u64);
            element(&mut point, CUE_TRACK_POSITIONS, &positions);
            element(&mut cues, CUE_POINT, &point);
        }
    }
    let mut cues_el = Vec::new();
    element(&mut cues_el, CUES, &cues);
    let seg_len = cues_at + cues_el.len() as u64;
    let mut positions = vec![info_at, tracks_at, cues_at];
    if seek_ids.len() > 3
        && let Some(i) = found.kept.iter().position(|k| k.0 == TAGS)
    {
        positions.push(kept_at[i]);
    }
    // written
    let mut w = BufWriter::with_capacity(1 << 20, File::create(out)?);
    let mut r = File::open(src)?;
    w.write_all(&found.ebml)?;
    put_seg(&mut w, seg_len)?;
    w.write_all(&seek_head(&positions))?;
    w.write_all(&info_el)?;
    w.write_all(&tracks_el)?;
    for (_, from, len) in &found.kept {
        copy(&mut r, &mut w, *from, *len)?;
    }
    for c in &found.clusters {
        w.write_all(&CLUSTER.to_be_bytes())?;
        w.write_all(&(c.len | (1u64 << 56)).to_be_bytes())?;
        copy(&mut r, &mut w, c.from, c.len)?;
    }
    w.write_all(&cues_el)?;
    w.flush()?;
    w.get_ref().sync_all()
}

fn put_seg(w: &mut impl Write, len: u64) -> io::Result<()> {
    w.write_all(&SEGMENT.to_be_bytes())?;
    w.write_all(&(len | (1u64 << 56)).to_be_bytes())
}

fn copy(r: &mut File, w: &mut impl Write, from: u64, len: u64) -> io::Result<()> {
    r.seek(SeekFrom::Start(from))?;
    let n = io::copy(&mut r.take(len), w)?;
    if n != len { Err(bad("the file changed while it was rewritten")) } else { Ok(()) }
}

// ---------------------------------------------------------------- MP4

/// A box's type, where it starts and its whole size.
struct Mp4Box {
    kind: [u8; 4],
    at: u64,
    size: u64,
}

fn mp4_boxes(file: &mut File, end: u64) -> io::Result<(Vec<Mp4Box>, u64)> {
    let mut out = Vec::new();
    let mut at = 0;
    while at + 8 <= end {
        file.seek(SeekFrom::Start(at))?;
        let mut h = [0u8; 16];
        file.read_exact(&mut h[..8])?;
        let mut size = u32::from_be_bytes([h[0], h[1], h[2], h[3]]) as u64;
        let kind = [h[4], h[5], h[6], h[7]];
        if size == 1 {
            if at + 16 > end {
                break;
            }
            file.read_exact(&mut h[8..16])?;
            size = u64::from_be_bytes(h[8..16].try_into().unwrap_or_default());
        } else if size == 0 {
            size = end - at;
        }
        if size < 8 || at + size > end {
            // cut off: the file ends before it does
            break;
        }
        out.push(Mp4Box { kind, at, size });
        at += size;
    }
    Ok((out, at))
}

/// The boxes inside `d` (a container's body): (type, body).
fn mp4_children(mut d: &[u8]) -> Vec<([u8; 4], &[u8])> {
    let mut out = Vec::new();
    while d.len() >= 8 {
        let size = u32::from_be_bytes([d[0], d[1], d[2], d[3]]) as usize;
        if size < 8 || size > d.len() {
            break;
        }
        out.push(([d[4], d[5], d[6], d[7]], &d[8..size]));
        d = &d[size..];
    }
    out
}

fn mp4(path: &Path) -> io::Result<()> {
    let mut file = OpenOptions::new().read(true).write(true).open(path)?;
    let end = file.metadata()?.len();
    let (mut boxes, mut whole) = mp4_boxes(&mut file, end)?;
    if !boxes.iter().any(|b| &b.kind == b"ftyp") || !boxes.iter().any(|b| &b.kind == b"moov") {
        return Err(bad("not an MP4 recording"));
    }
    // a last fragment whose media didn't make it: its moof goes too
    if boxes.last().is_some_and(|b| &b.kind == b"moof") {
        whole = boxes.pop().map_or(whole, |b| b.at);
    }
    if whole < end {
        tracing::info!("guests: a guest's MP4 ended in the middle of a box; kept up to the last whole one");
        file.set_len(whole)?;
    }
    if boxes.iter().any(|b| &b.kind == b"mfra") {
        return Ok(());
    }
    // each fragment of each track: its first decode time and where its moof is
    let mut entries: std::collections::BTreeMap<u32, Vec<(u64, u64, u32)>> = Default::default();
    for b in boxes.iter().filter(|b| &b.kind == b"moof") {
        if b.size > MOST_HEADER {
            continue;
        }
        let mut d = vec![0u8; b.size as usize];
        file.seek(SeekFrom::Start(b.at))?;
        file.read_exact(&mut d)?;
        for (n, (_, traf)) in mp4_children(&d[8..]).into_iter().filter(|(k, _)| k == b"traf").enumerate() {
            let kids = mp4_children(traf);
            let track = kids
                .iter()
                .find(|(k, _)| k == b"tfhd")
                .and_then(|(_, t)| t.get(4..8))
                .map(|t| u32::from_be_bytes(t.try_into().unwrap_or_default()));
            let time = kids.iter().find(|(k, _)| k == b"tfdt").and_then(|(_, t)| match t.first() {
                Some(1) => t.get(4..12).map(|x| u64::from_be_bytes(x.try_into().unwrap_or_default())),
                Some(_) => t.get(4..8).map(|x| u32::from_be_bytes(x.try_into().unwrap_or_default()) as u64),
                None => None,
            });
            if let (Some(track), Some(time)) = (track, time) {
                entries.entry(track).or_default().push((time, b.at, n as u32 + 1));
            }
        }
    }
    if entries.is_empty() {
        // not fragmented: an ordinary MP4 already has its index in its moov
        return Ok(());
    }
    // mfra: a tfra per track (version 1: 64-bit times and places; 4-byte numbers), then mfro
    let mut body = Vec::new();
    for (track, list) in &entries {
        let mut tfra = Vec::new();
        tfra.extend_from_slice(&[1, 0, 0, 0]);
        tfra.extend_from_slice(&track.to_be_bytes());
        tfra.extend_from_slice(&0b11_11_11u32.to_be_bytes());
        tfra.extend_from_slice(&(list.len() as u32).to_be_bytes());
        for (time, moof, traf) in list {
            tfra.extend_from_slice(&time.to_be_bytes());
            tfra.extend_from_slice(&moof.to_be_bytes());
            tfra.extend_from_slice(&traf.to_be_bytes());
            tfra.extend_from_slice(&1u32.to_be_bytes());
            tfra.extend_from_slice(&1u32.to_be_bytes());
        }
        body.extend_from_slice(&(8 + tfra.len() as u32).to_be_bytes());
        body.extend_from_slice(b"tfra");
        body.extend_from_slice(&tfra);
    }
    let total = 8 + body.len() as u32 + 16;
    body.extend_from_slice(&16u32.to_be_bytes());
    body.extend_from_slice(b"mfro");
    body.extend_from_slice(&[0, 0, 0, 0]);
    body.extend_from_slice(&total.to_be_bytes());
    let mut mfra = Vec::new();
    mfra.extend_from_slice(&total.to_be_bytes());
    mfra.extend_from_slice(b"mfra");
    mfra.extend_from_slice(&body);
    file.seek(SeekFrom::Start(whole))?;
    file.write_all(&mfra)?;
    file.sync_all()
}
