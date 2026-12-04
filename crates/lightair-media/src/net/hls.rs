//! HLS (RFC 8216): a master playlist's best variant, media playlists with MPEG-TS, fMP4
//! (`EXT-X-MAP`) and packed-audio segments, live playlists reloaded as they grow.
//!
//! The demuxer joins the segments into one timeline: each segment is read through the demuxer
//! for what it holds, its timestamps counted from its own first sample and placed at the sum of
//! the playlist's segment durations before it, so wraps, restarts and discontinuities in the
//! segments' own clocks never show. The next segment is fetched while the current one plays.
//! Alternate audio renditions in their own playlists and encrypted segments aren't read.

use std::collections::VecDeque;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::demux::mp4::Mp4Demuxer;
use crate::demux::ts::TsDemuxer;
use crate::demux::{self, Demuxer, Metadata, SeekMode};
use crate::net::http::{get_bytes, get_range};
use crate::net::io_err;
use crate::packet::{Packet, Track};
use crate::sniff::Format;
use crate::{Error, Result};

const MAX_PLAYLIST: u64 = 16 << 20;
const MAX_SEGMENT: u64 = 1 << 30;

/// Opens an HLS playlist (a URL or a local path).
pub fn open(location: &str) -> Result<Box<dyn Demuxer>> {
    HlsDemuxer::open(location, Options::default()).map(|d| Box::new(d) as Box<dyn Demuxer>)
}

/// How an HLS source is opened.
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Choose the best variant at or below this bandwidth (bits per second); the best overall
    /// when `None`.
    pub max_bandwidth: Option<u64>,
}

/// Where a playlist or segment is.
#[derive(Debug, Clone)]
enum Loc {
    Url(String),
    File(PathBuf),
}

impl Loc {
    fn parse(s: &str) -> Loc {
        if s.starts_with("http://") || s.starts_with("https://") {
            Loc::Url(s.to_string())
        } else {
            Loc::File(PathBuf::from(s.strip_prefix("file://").unwrap_or(s)))
        }
    }

    /// A reference found in a playlist at this location.
    fn join(&self, rel: &str) -> Loc {
        if rel.starts_with("http://") || rel.starts_with("https://") {
            return Loc::Url(rel.to_string());
        }
        match self {
            Loc::Url(base) => Loc::Url(resolve_url(base, rel)),
            Loc::File(p) => {
                let r = rel.strip_prefix("file://").unwrap_or(rel);
                let rp = Path::new(r);
                if rp.is_absolute() {
                    Loc::File(rp.to_path_buf())
                } else {
                    Loc::File(p.parent().unwrap_or(Path::new(".")).join(rp))
                }
            }
        }
    }

    fn fetch(&self, max: u64) -> Result<Vec<u8>> {
        match self {
            Loc::Url(u) => get_bytes(u, max),
            Loc::File(p) => Ok(std::fs::read(p)?),
        }
    }

    fn fetch_range(&self, start: u64, len: u64) -> Result<Vec<u8>> {
        match self {
            Loc::Url(u) => get_range(u, start, len),
            Loc::File(p) => {
                use std::io::{Read, Seek, SeekFrom};
                let mut f = std::fs::File::open(p)?;
                f.seek(SeekFrom::Start(start))?;
                let mut v = Vec::new();
                f.take(len).read_to_end(&mut v)?;
                Ok(v)
            }
        }
    }
}

/// `rel` against the URL `base` (RFC 3986 §5, enough for playlists).
fn resolve_url(base: &str, rel: &str) -> String {
    let (scheme, rest) = base.split_once("://").unwrap_or(("http", base));
    let (host, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let path = path.split(['?', '#']).next().unwrap_or("/");
    if let Some(r) = rel.strip_prefix("//") {
        return format!("{scheme}://{r}");
    }
    if rel.starts_with('/') {
        return format!("{scheme}://{host}{rel}");
    }
    let dir = &path[..path.rfind('/').map(|i| i + 1).unwrap_or(0)];
    let joined = format!("{dir}{rel}");
    // dot segments in the path part only
    let (p, q) = match joined.find(['?', '#']) {
        Some(i) => (&joined[..i], &joined[i..]),
        None => (&joined[..], ""),
    };
    let mut out: Vec<&str> = vec![];
    for seg in p.split('/') {
        match seg {
            "." => {}
            ".." => {
                if out.len() > 1 {
                    out.pop();
                }
            }
            s => out.push(s),
        }
    }
    format!("{scheme}://{host}{}{q}", out.join("/"))
}

/// `KEY=value` attributes, with quoted values.
fn attrs(s: &str) -> Vec<(String, String)> {
    let mut out = vec![];
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let ks = i;
        while i < b.len() && b[i] != b'=' && b[i] != b',' {
            i += 1;
        }
        let key = s[ks..i].trim().to_string();
        if i >= b.len() || b[i] == b',' {
            i += 1;
            continue;
        }
        i += 1;
        let val = if i < b.len() && b[i] == b'"' {
            i += 1;
            let vs = i;
            while i < b.len() && b[i] != b'"' {
                i += 1;
            }
            let v = s[vs..i.min(b.len())].to_string();
            i += 1;
            v
        } else {
            let vs = i;
            while i < b.len() && b[i] != b',' {
                i += 1;
            }
            s[vs..i].trim().to_string()
        };
        while i < b.len() && b[i] != b',' {
            i += 1;
        }
        i += 1;
        out.push((key, val));
    }
    out
}

fn attr<'a>(a: &'a [(String, String)], k: &str) -> Option<&'a str> {
    a.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str())
}

/// `n[@o]` of a byte range.
fn byterange(s: &str) -> Option<(u64, Option<u64>)> {
    let (n, o) = match s.split_once('@') {
        Some((n, o)) => (n, Some(o.trim().parse().ok()?)),
        None => (s, None),
    };
    Some((n.trim().parse().ok()?, o))
}

#[derive(Debug, Clone)]
struct Variant {
    uri: String,
    bandwidth: u64,
    pixels: u64,
}

#[derive(Debug, Clone)]
struct Map {
    uri: String,
    range: Option<(u64, u64)>,
}

#[derive(Debug, Clone)]
struct Seg {
    uri: String,
    dur: f64,
    range: Option<(u64, u64)>,
    map: Option<Map>,
    seq: u64,
}

#[derive(Debug, Default)]
struct Media {
    target: f64,
    ended: bool,
    segments: Vec<Seg>,
    encrypted: Option<String>,
}

enum Parsed {
    Master(Vec<Variant>),
    Media(Media),
}

fn parse(text: &str) -> Result<Parsed> {
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    if lines.next() != Some("#EXTM3U") && !text.trim_start().starts_with("#EXTM3U") {
        return Err(Error::Invalid("not an HLS playlist".into()));
    }
    let mut variants = vec![];
    let mut media = Media::default();
    let mut seq = 0u64;
    let mut pending_inf: Option<(u64, u64)> = None;
    let mut pending_dur = 0.0f64;
    let mut pending_range: Option<(u64, Option<u64>)> = None;
    let mut map: Option<Map> = None;
    let mut prev_end: Option<(String, u64)> = None;
    let mut have_dur = false;
    for line in text.lines().map(str::trim) {
        if let Some(rest) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            let a = attrs(rest);
            let bw = attr(&a, "AVERAGE-BANDWIDTH").or(attr(&a, "BANDWIDTH")).and_then(|v| v.parse().ok()).unwrap_or(0);
            let max_bw = attr(&a, "BANDWIDTH").and_then(|v| v.parse().ok()).unwrap_or(bw);
            let px = attr(&a, "RESOLUTION")
                .and_then(|r| r.split_once('x'))
                .and_then(|(w, h)| Some(w.parse::<u64>().ok()? * h.parse::<u64>().ok()?))
                .unwrap_or(0);
            pending_inf = Some((max_bw, px));
        } else if let Some(rest) = line.strip_prefix("#EXTINF:") {
            pending_dur = rest.split(',').next().and_then(|d| d.trim().parse().ok()).unwrap_or(0.0);
            have_dur = true;
        } else if let Some(rest) = line.strip_prefix("#EXT-X-TARGETDURATION:") {
            media.target = rest.trim().parse().unwrap_or(0.0);
        } else if let Some(rest) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            seq = rest.trim().parse().unwrap_or(0);
        } else if line.starts_with("#EXT-X-ENDLIST") {
            media.ended = true;
        } else if let Some(rest) = line.strip_prefix("#EXT-X-PLAYLIST-TYPE:") {
            if rest.trim() == "VOD" {
                media.ended = true;
            }
        } else if let Some(rest) = line.strip_prefix("#EXT-X-BYTERANGE:") {
            pending_range = byterange(rest);
        } else if let Some(rest) = line.strip_prefix("#EXT-X-KEY:") {
            let a = attrs(rest);
            let m = attr(&a, "METHOD").unwrap_or("NONE");
            media.encrypted = (m != "NONE").then(|| m.to_string());
        } else if let Some(rest) = line.strip_prefix("#EXT-X-MAP:") {
            let a = attrs(rest);
            if let Some(u) = attr(&a, "URI") {
                map = Some(Map {
                    uri: u.to_string(),
                    range: attr(&a, "BYTERANGE")
                        .and_then(byterange)
                        .map(|(n, o)| (n, o.unwrap_or(0)))
                        .map(|(n, o)| (o, n)),
                });
            }
        } else if !line.starts_with('#') && !line.is_empty() {
            if let Some((bandwidth, pixels)) = pending_inf.take() {
                variants.push(Variant { uri: line.to_string(), bandwidth, pixels });
            } else if have_dur {
                let range = pending_range.take().map(|(n, o)| {
                    let start =
                        o.unwrap_or_else(|| prev_end.as_ref().filter(|(u, _)| u == line).map(|(_, e)| *e).unwrap_or(0));
                    prev_end = Some((line.to_string(), start.saturating_add(n)));
                    (start, n)
                });
                media.segments.push(Seg { uri: line.to_string(), dur: pending_dur, range, map: map.clone(), seq });
                seq += 1;
                have_dur = false;
            }
        }
    }
    if !variants.is_empty() { Ok(Parsed::Master(variants)) } else { Ok(Parsed::Media(media)) }
}

fn best_variant(vs: &[Variant], opts: &Options) -> Option<usize> {
    let ok = |v: &&Variant| opts.max_bandwidth.is_none_or(|m| v.bandwidth <= m);
    let mut idx: Vec<usize> = (0..vs.len()).filter(|i| ok(&&vs[*i])).collect();
    if idx.is_empty() {
        // everything is above the limit: the lowest
        return (0..vs.len()).min_by_key(|i| vs[*i].bandwidth);
    }
    idx.sort_by_key(|i| (vs[*i].bandwidth, vs[*i].pixels));
    idx.last().copied()
}

/// A segment read through its demuxer, timestamps counted from its first sample.
struct Inner {
    d: Box<dyn Demuxer>,
    /// The first sample's time in nanoseconds, in the segment's own clock.
    origin_ns: i64,
    /// Where the segment starts in the joined timeline, in nanoseconds.
    start_ns: i64,
    pending: VecDeque<Packet>,
}

type Fetch = JoinHandle<Result<Vec<u8>>>;

pub struct HlsDemuxer {
    loc: Loc,
    media: Media,
    /// Sequence number of the next segment to open.
    next_seq: u64,
    /// Start of every segment of the list in nanoseconds (the sum of those before it).
    starts: Vec<(u64, i64)>,
    /// Where the next segment starts when it's not in `starts` (live).
    live_cursor_ns: i64,
    tracks: Vec<Track>,
    format: Format,
    selected: Option<Vec<usize>>,
    inner: Option<Inner>,
    prefetch: Option<(u64, Fetch)>,
    duration_ns: Option<i64>,
    warnings: Vec<String>,
    last_change: Instant,
}

impl HlsDemuxer {
    pub fn open(location: &str, opts: Options) -> Result<HlsDemuxer> {
        let mut loc = Loc::parse(location);
        let mut text = String::from_utf8_lossy(&loc.fetch(MAX_PLAYLIST)?).into_owned();
        let mut media = match parse(&text)? {
            Parsed::Media(m) => m,
            Parsed::Master(vs) => {
                let i = best_variant(&vs, &opts)
                    .ok_or_else(|| Error::Invalid("the master playlist lists no stream".into()))?;
                loc = loc.join(&vs[i].uri);
                text = String::from_utf8_lossy(&loc.fetch(MAX_PLAYLIST)?).into_owned();
                match parse(&text)? {
                    Parsed::Media(m) => m,
                    Parsed::Master(_) => return Err(Error::Invalid("a playlist of playlists".into())),
                }
            }
        };
        if let Some(m) = media.encrypted.take() {
            return Err(Error::Invalid(format!("the stream is encrypted ({m}), which Lightair doesn't read")));
        }
        if media.segments.is_empty() {
            return Err(Error::Invalid("the playlist has no segments".into()));
        }
        let mut d = HlsDemuxer {
            loc,
            next_seq: media.segments[0].seq,
            media,
            starts: vec![],
            live_cursor_ns: 0,
            tracks: vec![],
            format: Format::MpegTs,
            selected: None,
            inner: None,
            prefetch: None,
            duration_ns: None,
            warnings: vec![],
            last_change: Instant::now(),
        };
        d.index_starts();
        if d.media.ended {
            d.duration_ns = Some(d.starts.last().map(|(s, st)| d.dur_ns_of(*s) + *st).unwrap_or(0));
        }
        // the first segment tells what the tracks are
        if !d.open_next()? {
            return Err(Error::Invalid("the playlist's first segment can't be read".into()));
        }
        let inner = d.inner.as_ref().expect("opened");
        d.tracks = inner.d.tracks().to_vec();
        d.format = inner.d.format();
        if let Some(total) = d.duration_ns {
            for t in &mut d.tracks {
                t.duration = Some(t.timebase.from_ns(total));
            }
        }
        Ok(d)
    }

    fn warn(&mut self, s: impl Into<String>) {
        let s = s.into();
        if !self.warnings.contains(&s) && self.warnings.len() < 50 {
            tracing::warn!("hls: {s}");
            self.warnings.push(s);
        }
    }

    fn dur_ns_of(&self, seq: u64) -> i64 {
        self.media.segments.iter().find(|s| s.seq == seq).map(|s| (s.dur * 1e9) as i64).unwrap_or(0)
    }

    /// Each listed segment's start in the joined timeline.
    fn index_starts(&mut self) {
        let mut acc = match self.starts.last() {
            Some((s, st)) => *st + self.dur_ns_of(*s),
            None => 0,
        };
        let known = self.starts.last().map(|(s, _)| *s);
        for seg in &self.media.segments {
            if known.is_some_and(|k| seg.seq <= k) {
                continue;
            }
            self.starts.push((seg.seq, acc));
            acc = acc.saturating_add((seg.dur * 1e9) as i64);
        }
        self.live_cursor_ns = acc;
    }

    fn reload(&mut self) -> Result<()> {
        let text = String::from_utf8_lossy(&self.loc.fetch(MAX_PLAYLIST)?).into_owned();
        if let Parsed::Media(m) = parse(&text)? {
            let before = self.media.segments.last().map(|s| s.seq);
            let after = m.segments.last().map(|s| s.seq);
            if m.ended != self.media.ended || before != after {
                self.last_change = Instant::now();
            }
            self.media = m;
            self.index_starts();
        }
        Ok(())
    }

    /// Finds the next segment, waiting on a live playlist for it. False at the end.
    fn next_segment(&mut self) -> Result<Option<(Seg, i64)>> {
        loop {
            let first_seq = self.media.segments.first().map(|s| s.seq);
            if let Some(first) = first_seq
                && self.next_seq < first
            {
                self.warn("the stream moved on faster than it was read; segments were skipped");
                self.next_seq = first;
            }
            if let Some(seg) = self.media.segments.iter().find(|s| s.seq == self.next_seq).cloned() {
                let start =
                    self.starts.iter().find(|(s, _)| *s == seg.seq).map(|(_, st)| *st).unwrap_or(self.live_cursor_ns);
                return Ok(Some((seg, start)));
            }
            if self.media.ended {
                return Ok(None);
            }
            // live: ask again in half a segment's time, for up to a few segments' time
            let wait = Duration::from_secs_f64((self.media.target / 2.0).clamp(0.5, 6.0));
            if self.last_change.elapsed() > Duration::from_secs_f64(self.media.target * 3.0 + 10.0) {
                return Ok(None);
            }
            std::thread::sleep(wait);
            self.reload()?;
        }
    }

    fn segment_bytes(&self, loc: &Loc, seg: &Seg) -> Result<Vec<u8>> {
        let target = loc.join(&seg.uri);
        match seg.range {
            Some((start, len)) => target.fetch_range(start, len),
            None => target.fetch(MAX_SEGMENT),
        }
    }

    fn start_prefetch(&mut self, after_seq: u64) {
        let Some(next) = self.media.segments.iter().find(|s| s.seq == after_seq + 1).cloned() else { return };
        let loc = self.loc.clone();
        let seq = next.seq;
        let h = std::thread::spawn(move || {
            let target = loc.join(&next.uri);
            match next.range {
                Some((start, len)) => target.fetch_range(start, len),
                None => target.fetch(MAX_SEGMENT),
            }
        });
        self.prefetch = Some((seq, h));
    }

    /// Opens the segment with sequence number `seq` (found in the list), at `start_ns`.
    fn open_segment(&mut self, seg: &Seg, start_ns: i64) -> Result<()> {
        let bytes = match self.prefetch.take() {
            Some((s, h)) if s == seg.seq => h.join().map_err(|_| io_err("the fetch thread failed"))??,
            _ => self.segment_bytes(&self.loc.clone(), seg)?,
        };
        self.start_prefetch(seg.seq);
        let d: Box<dyn Demuxer> = if let Some(map) = &seg.map {
            let loc = self.loc.join(&map.uri);
            let mut init = match map.range {
                Some((start, len)) => loc.fetch_range(start, len)?,
                None => loc.fetch(MAX_SEGMENT)?,
            };
            init.extend_from_slice(&bytes);
            Box::new(Mp4Demuxer::open(Box::new(Cursor::new(init)), Format::Mp4)?)
        } else if bytes.len() > 376 && bytes[0] == 0x47 && bytes[188] == 0x47 {
            Box::new(TsDemuxer::open(Box::new(Cursor::new(bytes)), false)?)
        } else {
            demux::open_source(Box::new(Cursor::new(bytes)))?
        };
        let mut inner = Inner { d, origin_ns: 0, start_ns, pending: VecDeque::new() };
        if let Some(sel) = &self.selected {
            inner.d.select(sel);
        }
        // the first sample of each track says where the segment's own clock starts
        let ntracks = inner.d.tracks().len();
        let mut seen = vec![false; ntracks];
        // segments are cut at a video keyframe: the first video sample is where one starts
        // (audio is often muxed a little ahead of it); without video, the earliest sample
        let mut origin: Option<i64> = None;
        let mut video_origin: Option<i64> = None;
        for _ in 0..512 {
            if seen.iter().all(|s| *s) {
                break;
            }
            match inner.d.read()? {
                Some(p) => {
                    if p.track < ntracks && !seen[p.track] {
                        seen[p.track] = true;
                        let t = &inner.d.tracks()[p.track];
                        let ns = t.timebase.to_ns(p.pts);
                        origin = Some(origin.map_or(ns, |o: i64| o.min(ns)));
                        if t.kind == crate::packet::TrackKind::Video && video_origin.is_none() {
                            video_origin = Some(ns);
                        }
                    }
                    inner.pending.push_back(p);
                }
                None => break,
            }
        }
        let origin = video_origin.or(origin);
        inner.origin_ns = origin.unwrap_or(0);
        self.inner = Some(inner);
        self.last_change = Instant::now();
        Ok(())
    }

    /// Opens the next segment. False at the end of the stream.
    fn open_next(&mut self) -> Result<bool> {
        let Some((seg, start)) = self.next_segment()? else { return Ok(false) };
        self.next_seq = seg.seq + 1;
        if !self.starts.iter().any(|(s, _)| *s == seg.seq) {
            self.live_cursor_ns = start.saturating_add((seg.dur * 1e9) as i64);
        }
        match self.open_segment(&seg, start) {
            Ok(()) => Ok(true),
            Err(e) => {
                // a segment that can't be read is skipped
                self.warn(format!("segment {} couldn't be read ({e}); skipped", seg.seq));
                self.inner = None;
                if seg.seq == self.media.segments.first().map(|s| s.seq).unwrap_or(0) && self.tracks.is_empty() {
                    return Err(e);
                }
                self.open_next()
            }
        }
    }

    fn map_packet(&self, mut p: Packet) -> Option<Packet> {
        let inner = self.inner.as_ref()?;
        let tb = self.tracks.get(p.track)?.timebase;
        let shift = tb.from_ns(inner.start_ns).saturating_sub(tb.from_ns(inner.origin_ns));
        p.pts = p.pts.saturating_add(shift);
        p.dts = p.dts.saturating_add(shift);
        Some(p)
    }
}

impl Demuxer for HlsDemuxer {
    fn format(&self) -> Format {
        self.format
    }

    fn tracks(&self) -> &[Track] {
        &self.tracks
    }

    fn duration_ns(&self) -> Option<i64> {
        self.duration_ns
    }

    fn select(&mut self, tracks: &[usize]) {
        self.selected = Some(tracks.to_vec());
        if let Some(i) = self.inner.as_mut() {
            i.d.select(tracks);
            i.pending.retain(|p| tracks.contains(&p.track));
        }
    }

    fn read(&mut self) -> Result<Option<Packet>> {
        loop {
            if self.inner.is_none() && !self.open_next()? {
                return Ok(None);
            }
            let inner = self.inner.as_mut().expect("open");
            let p = match inner.pending.pop_front() {
                Some(p) => Some(p),
                None => match inner.d.read() {
                    Ok(p) => p,
                    Err(e) => {
                        let msg = e.to_string();
                        self.warn(format!("a segment is damaged ({msg}); the rest of it was skipped"));
                        None
                    }
                },
            };
            match p {
                Some(p) => {
                    if let Some(p) = self.map_packet(p) {
                        return Ok(Some(p));
                    }
                }
                None => self.inner = None,
            }
        }
    }

    fn seek(&mut self, track: usize, ts: i64, mode: SeekMode) -> Result<i64> {
        let tb = self.tracks.get(track).ok_or_else(|| Error::Invalid("no such track".into()))?.timebase;
        let target_ns = tb.to_ns(ts);
        // the segment the time falls in
        let mut idx = self.starts.partition_point(|(_, st)| *st <= target_ns).saturating_sub(1);
        loop {
            let (seq, start) = *self.starts.get(idx).ok_or_else(|| Error::Invalid("nothing to seek to".into()))?;
            let Some(seg) = self.media.segments.iter().find(|s| s.seq == seq).cloned() else {
                return Err(Error::Invalid("that part of the stream is no longer available".into()));
            };
            self.prefetch = None;
            self.open_segment(&seg, start)?;
            self.next_seq = seq + 1;
            let inner = self.inner.as_mut().expect("opened");
            let local = tb.from_ns(target_ns.saturating_sub(start).saturating_add(inner.origin_ns));
            inner.pending.clear();
            let landed = inner.d.seek(track, local, mode)?;
            let out = landed.saturating_sub(tb.from_ns(inner.origin_ns)).saturating_add(tb.from_ns(start));
            if mode == SeekMode::SyncAfter && out < ts && idx + 1 < self.starts.len() {
                idx += 1;
                continue;
            }
            return Ok(out);
        }
    }

    fn metadata(&self) -> Metadata {
        Metadata::default()
    }

    fn warnings(&self) -> Vec<String> {
        let mut w = self.warnings.clone();
        if let Some(i) = &self.inner {
            w.extend(i.d.warnings());
        }
        w
    }
}
