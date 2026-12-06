//! Matroska and WebM, from RFC 9559 and the WebM specification.
//!
//! An own EBML reader walks the Segment: tracks, the index (Cues, or one built by a pass over
//! the clusters when the file has none), chapters and tags are read up front; clusters are
//! read as packets are asked for. Blocks come out as packets in the segment's timebase with
//! lacing split, `BlockAdditions` id 1 carried as the VP9 alpha plane, Opus's `CodecDelay`
//! taken off the timestamps, and decode timestamps rebuilt (Matroska stores none) from the
//! codec's reorder depth. A damaged file is read on: after garbage the reader scans for the
//! next Cluster and says so.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, VecDeque};

use bytes::Bytes;

use crate::demux::io::Window;
use crate::demux::ogg::{VorbisTiming, flac_frame_samples, opus_packet_samples, xiph_unlace};
use crate::demux::{Demuxer, Metadata, SeekMode, Source};
use crate::headers;
use crate::packet::{
    AudioInfo, Codec, Colour, Packet, PcmFormat, ProResKind, Rotation, TextFormat, Track, TrackKind, VideoInfo,
};
use crate::sniff::Format;
use crate::time::{Rational, Timebase};
use crate::{Error, Result};

mod id {
    pub const EBML: u32 = 0x1A45_DFA3;
    pub const DOC_TYPE: u32 = 0x4282;
    pub const SEGMENT: u32 = 0x1853_8067;
    pub const SEEK_HEAD: u32 = 0x114D_9B74;
    pub const SEEK: u32 = 0x4DBB;
    pub const SEEK_ID: u32 = 0x53AB;
    pub const SEEK_POSITION: u32 = 0x53AC;
    pub const INFO: u32 = 0x1549_A966;
    pub const TIMESTAMP_SCALE: u32 = 0x2A_D7B1;
    pub const DURATION: u32 = 0x4489;
    pub const TITLE: u32 = 0x7BA9;
    pub const MUXING_APP: u32 = 0x4D80;
    pub const WRITING_APP: u32 = 0x5741;
    pub const DATE_UTC: u32 = 0x4461;
    pub const TRACKS: u32 = 0x1654_AE6B;
    pub const TRACK_ENTRY: u32 = 0xAE;
    pub const TRACK_NUMBER: u32 = 0xD7;
    pub const TRACK_TYPE: u32 = 0x83;
    pub const FLAG_ENABLED: u32 = 0xB9;
    pub const FLAG_DEFAULT: u32 = 0x88;
    pub const DEFAULT_DURATION: u32 = 0x23_E383;
    pub const NAME: u32 = 0x536E;
    pub const LANGUAGE: u32 = 0x22_B59C;
    pub const LANGUAGE_BCP47: u32 = 0x22_B59D;
    pub const CODEC_ID: u32 = 0x86;
    pub const CODEC_PRIVATE: u32 = 0x63A2;
    pub const CODEC_DELAY: u32 = 0x56AA;
    pub const SEEK_PRE_ROLL: u32 = 0x56BB;
    pub const VIDEO: u32 = 0xE0;
    pub const PIXEL_WIDTH: u32 = 0xB0;
    pub const PIXEL_HEIGHT: u32 = 0xBA;
    pub const DISPLAY_WIDTH: u32 = 0x54B0;
    pub const DISPLAY_HEIGHT: u32 = 0x54BA;
    pub const DISPLAY_UNIT: u32 = 0x54B2;
    pub const ALPHA_MODE: u32 = 0x53C0;
    pub const COLOUR: u32 = 0x55B0;
    pub const MATRIX: u32 = 0x55B1;
    pub const BITS_PER_CHANNEL: u32 = 0x55B2;
    pub const CHROMA_SUB_H: u32 = 0x55B3;
    pub const CHROMA_SUB_V: u32 = 0x55B4;
    pub const RANGE: u32 = 0x55B9;
    pub const TRANSFER: u32 = 0x55BA;
    pub const PRIMARIES: u32 = 0x55BB;
    pub const AUDIO: u32 = 0xE1;
    pub const SAMPLING_FREQUENCY: u32 = 0xB5;
    pub const OUTPUT_SAMPLING_FREQUENCY: u32 = 0x78B5;
    pub const CHANNELS: u32 = 0x9F;
    pub const BIT_DEPTH: u32 = 0x6264;
    pub const CONTENT_ENCODINGS: u32 = 0x6D80;
    pub const CONTENT_ENCODING: u32 = 0x6240;
    pub const CONTENT_ENCODING_TYPE: u32 = 0x5033;
    pub const CONTENT_COMPRESSION: u32 = 0x5034;
    pub const CONTENT_COMP_ALGO: u32 = 0x4254;
    pub const CONTENT_COMP_SETTINGS: u32 = 0x4255;
    pub const CUES: u32 = 0x1C53_BB6B;
    pub const CUE_POINT: u32 = 0xBB;
    pub const CUE_TIME: u32 = 0xB3;
    pub const CUE_TRACK_POSITIONS: u32 = 0xB7;
    pub const CUE_TRACK: u32 = 0xF7;
    pub const CUE_CLUSTER_POSITION: u32 = 0xF1;
    pub const CUE_RELATIVE_POSITION: u32 = 0xF0;
    pub const CLUSTER: u32 = 0x1F43_B675;
    pub const TIMESTAMP: u32 = 0xE7;
    pub const SIMPLE_BLOCK: u32 = 0xA3;
    pub const BLOCK_GROUP: u32 = 0xA0;
    pub const BLOCK: u32 = 0xA1;
    pub const BLOCK_DURATION: u32 = 0x9B;
    pub const REFERENCE_BLOCK: u32 = 0xFB;
    pub const BLOCK_ADDITIONS: u32 = 0x75A1;
    pub const BLOCK_MORE: u32 = 0xA6;
    pub const BLOCK_ADD_ID: u32 = 0xEE;
    pub const BLOCK_ADDITIONAL: u32 = 0xA5;
    pub const POSITION: u32 = 0xA7;
    pub const PREV_SIZE: u32 = 0xAB;
    pub const SILENT_TRACKS: u32 = 0x5854;
    pub const ENCRYPTED_BLOCK: u32 = 0xAF;
    pub const CHAPTERS: u32 = 0x1043_A770;
    pub const EDITION_ENTRY: u32 = 0x45B9;
    pub const CHAPTER_ATOM: u32 = 0xB6;
    pub const CHAPTER_TIME_START: u32 = 0x91;
    pub const CHAPTER_DISPLAY: u32 = 0x80;
    pub const CHAP_STRING: u32 = 0x85;
    pub const CHAPTER_FLAG_ENABLED: u32 = 0x4598;
    pub const TAGS: u32 = 0x1254_C367;
    pub const TAG: u32 = 0x7373;
    pub const SIMPLE_TAG: u32 = 0x67C8;
    pub const TAG_NAME: u32 = 0x45A3;
    pub const TAG_STRING: u32 = 0x4487;
    pub const ATTACHMENTS: u32 = 0x1941_A469;
    pub const VOID: u32 = 0xEC;
    pub const CRC32: u32 = 0xBF;
}

/// Elements that sit directly in the Segment: one of them ends a Cluster of unknown size.
fn is_level1(i: u32) -> bool {
    matches!(
        i,
        id::CLUSTER | id::CUES | id::TAGS | id::CHAPTERS | id::SEEK_HEAD | id::INFO | id::TRACKS | id::ATTACHMENTS
    )
}

fn is_cluster_child(i: u32) -> bool {
    matches!(
        i,
        id::TIMESTAMP
            | id::SIMPLE_BLOCK
            | id::BLOCK_GROUP
            | id::POSITION
            | id::PREV_SIZE
            | id::SILENT_TRACKS
            | id::ENCRYPTED_BLOCK
            | id::VOID
            | id::CRC32
    )
}

/// The most a header structure (Tracks, Cues, Tags…) is read into memory.
const MAX_STRUCT: u64 = 256 << 20;

fn invalid(s: impl Into<String>) -> Error {
    Error::Invalid(s.into())
}

fn is_eof(e: &Error) -> bool {
    matches!(e, Error::Io(e) if e.kind() == std::io::ErrorKind::UnexpectedEof)
}

#[derive(Clone, Copy, Debug)]
struct Elem {
    id: u32,
    size: Option<u64>,
    /// Where the element (its ID) starts and where its data starts.
    pos: u64,
    data: u64,
}

impl Elem {
    fn end(&self) -> Option<u64> {
        self.size.map(|s| self.data.saturating_add(s))
    }
}

enum Hdr {
    Elem(Elem),
    Eof,
    Bad,
}

/// Reads an element header at the window's position and moves to its data.
fn read_elem(w: &mut Window) -> Result<Hdr> {
    let pos = w.pos();
    let mut head = [0u8; 16];
    let got = w.peek(16)?;
    let n = got.len();
    head[..n].copy_from_slice(got);
    if n == 0 {
        return Ok(Hdr::Eof);
    }
    let b0 = head[0];
    if b0 == 0 {
        return Ok(Hdr::Bad);
    }
    let idlen = b0.leading_zeros() as usize + 1;
    if idlen > 4 {
        return Ok(Hdr::Bad);
    }
    if n < idlen + 1 {
        return Ok(Hdr::Eof);
    }
    let mut eid = 0u32;
    for &b in &head[..idlen] {
        eid = (eid << 8) | b as u32;
    }
    let s0 = head[idlen];
    if s0 == 0 {
        return Ok(Hdr::Bad);
    }
    let slen = s0.leading_zeros() as usize + 1;
    if n < idlen + slen {
        return Ok(Hdr::Eof);
    }
    let mut v = (s0 as u64) & ((1u64 << (8 - slen)) - 1);
    for &b in &head[idlen + 1..idlen + slen] {
        v = (v << 8) | b as u64;
    }
    let unknown = v == (1u64 << (7 * slen)) - 1;
    let data = pos + (idlen + slen) as u64;
    w.seek(data);
    Ok(Hdr::Elem(Elem { id: eid, size: if unknown { None } else { Some(v) }, pos, data }))
}

/// A VINT in a slice: (value with the marker removed, length, all ones).
fn vint(d: &[u8]) -> Option<(u64, usize, bool)> {
    let b0 = *d.first()?;
    if b0 == 0 {
        return None;
    }
    let len = b0.leading_zeros() as usize + 1;
    let mut v = (b0 as u64) & ((1u64 << (8 - len)) - 1);
    for &b in d.get(1..len)? {
        v = (v << 8) | b as u64;
    }
    Some((v, len, v == (1u64 << (7 * len)) - 1))
}

/// The child elements of a master element's data.
struct Kids<'a> {
    d: &'a [u8],
    p: usize,
}

fn kids(d: &[u8]) -> Kids<'_> {
    Kids { d, p: 0 }
}

impl<'a> Iterator for Kids<'a> {
    type Item = (u32, &'a [u8]);

    fn next(&mut self) -> Option<Self::Item> {
        let d = self.d.get(self.p..)?;
        let b0 = *d.first()?;
        if b0 == 0 {
            return None;
        }
        let idlen = b0.leading_zeros() as usize + 1;
        if idlen > 4 {
            return None;
        }
        let mut eid = 0u32;
        for &b in d.get(..idlen)? {
            eid = (eid << 8) | b as u32;
        }
        let (size, slen, unknown) = vint(d.get(idlen..)?)?;
        let start = idlen + slen;
        let rest = d.len() - start;
        let take = if unknown || size as usize > rest || size > rest as u64 { rest } else { size as usize };
        self.p += start + take;
        Some((eid, &d[start..start + take]))
    }
}

fn uint(d: &[u8]) -> u64 {
    d.iter().take(8).fold(0u64, |a, b| (a << 8) | *b as u64)
}

fn sint(d: &[u8]) -> i64 {
    if d.is_empty() {
        return 0;
    }
    let mut v = if d[0] & 0x80 != 0 { -1i64 } else { 0 };
    for &b in d.iter().take(8) {
        v = (v << 8) | b as i64;
    }
    v
}

fn float(d: &[u8]) -> f64 {
    match d.len() {
        4 => f32::from_be_bytes([d[0], d[1], d[2], d[3]]) as f64,
        8 => f64::from_be_bytes(d[..8].try_into().expect("8 bytes")),
        _ => 0.0,
    }
}

fn string(d: &[u8]) -> String {
    let end = d.iter().position(|b| *b == 0).unwrap_or(d.len());
    String::from_utf8_lossy(&d[..end]).into_owned()
}

fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a.max(1)
}

/// One entry of the index: a keyframe (or a cluster) and where to find it.
/// A `Colour` element: the colour, bits per channel and chroma subsampling it states.
type ColourEl = (Colour, Option<u64>, Option<u64>, Option<u64>);

#[derive(Clone, Copy, Debug)]
struct Cue {
    /// Block time in timestamp ticks.
    time: i64,
    /// The track number (0: any track).
    track: u64,
    /// The cluster's position in the file.
    cluster: u64,
    /// The block's position in the cluster's data, when the file says.
    rel: Option<u64>,
}

/// Where reading continues inside a cluster.
#[derive(Clone, Copy, Debug)]
struct Resume {
    pos: u64,
    cluster_time: i64,
    cluster_end: Option<u64>,
}

/// A block, as read from a cluster.
struct Blk {
    track: u64,
    /// Absolute time in timestamp ticks.
    time: i64,
    keyframe: bool,
    lacing: u8,
    /// The frames' bytes after the block header (the lacing header included); empty when not
    /// asked for.
    data: Bytes,
    duration: Option<u64>,
    alpha: Option<Bytes>,
    resume: Resume,
}

#[derive(Clone, Copy)]
enum Scan {
    /// Selected tracks, with their data.
    Read,
    /// One track's blocks, headers only.
    Track(u64),
    /// Every block, headers only.
    Any,
}

/// Rebuilds decode timestamps from presentation ones: the packet `k` of a stream that
/// reorders `depth` pictures decodes when the `k - depth`th smallest timestamp shows.
struct Stage {
    depth: usize,
    k: usize,
    heap: BinaryHeap<Reverse<i64>>,
    pending: Vec<Packet>,
}

impl Stage {
    fn new(depth: usize) -> Stage {
        Stage { depth, k: 0, heap: BinaryHeap::new(), pending: Vec::new() }
    }

    fn reset(&mut self) {
        self.k = 0;
        self.heap.clear();
        self.pending.clear();
    }

    fn release(&mut self, min: i64, dur: i64, out: &mut VecDeque<Packet>) {
        let d = self.depth as i64;
        for (j, mut p) in std::mem::take(&mut self.pending).into_iter().enumerate() {
            p.dts = min.saturating_sub((d - j as i64).saturating_mul(dur));
            out.push_back(p);
        }
    }

    fn push(&mut self, mut p: Packet, dur: i64, out: &mut VecDeque<Packet>) {
        if self.depth == 0 {
            p.dts = p.pts;
            out.push_back(p);
            return;
        }
        self.heap.push(Reverse(p.pts));
        if self.k < self.depth {
            self.k += 1;
            self.pending.push(p);
            return;
        }
        let Reverse(min) = self.heap.pop().expect("just pushed");
        if self.k == self.depth {
            let mut dur = dur;
            if dur <= 0 {
                let mut v: Vec<i64> = self.pending.iter().map(|q| q.pts).chain(std::iter::once(p.pts)).collect();
                v.sort_unstable();
                dur = v.windows(2).map(|w| w[1] - w[0]).filter(|d| *d > 0).min().unwrap_or(1);
            }
            self.release(min, dur, out);
        }
        self.k += 1;
        p.dts = min;
        out.push_back(p);
    }

    fn flush(&mut self, dur: i64, out: &mut VecDeque<Packet>) {
        if self.pending.is_empty() {
            return;
        }
        let min = self.heap.peek().map(|r| r.0).unwrap_or(0);
        let mut dur = dur;
        if dur <= 0 {
            let mut v: Vec<i64> = self.pending.iter().map(|q| q.pts).collect();
            v.sort_unstable();
            dur = v.windows(2).map(|w| w[1] - w[0]).filter(|d| *d > 0).min().unwrap_or(1);
        }
        self.release(min, dur, out);
        self.heap.clear();
    }
}

struct TrackSt {
    t: Track,
    number: u64,
    /// A frame's length in ticks when the file says (`DefaultDuration`).
    default_dur: Option<i64>,
    /// `CodecDelay` and `SeekPreRoll` in ticks.
    delay: i64,
    preroll: i64,
    /// `CodecDelay` as the file gives it.
    delay_ns: u64,
    /// The sound's rate when its packets come out timed in samples rather than ticks: a
    /// `CodecDelay` that isn't a whole tick (Opus's 6.5 ms, AC-3's 5.33 ms against 1 ms ticks)
    /// is taken off exactly, as an MP4's or Ogg's priming is. 0: in ticks.
    exact_rate: u32,
    /// Bytes put back in front of every frame (header-stripping compression).
    strip: Option<Vec<u8>>,
    stage: Stage,
    selected: bool,
    est_dur: i64,
    last_pts: Option<i64>,
    vorbis: Option<VorbisTiming>,
    mp3_rate: u32,
    video: bool,
    video_codec_reorders: bool,
}

/// Opens a Matroska or WebM file.
pub fn open(src: Box<dyn Source>, _format: Format) -> Result<Box<dyn Demuxer>> {
    MkvDemuxer::open(src).map(|d| Box::new(d) as Box<dyn Demuxer>)
}

pub struct MkvDemuxer {
    w: Window,
    format: Format,
    seg_data: u64,
    seg_end: Option<u64>,
    /// Nanoseconds per tick.
    scale: u64,
    tb: Timebase,
    duration_ticks: Option<i64>,
    first_cluster: Option<u64>,
    tracks: Vec<TrackSt>,
    infos: Vec<Track>,
    by_number: HashMap<u64, usize>,
    cues: Vec<Cue>,
    index_built: bool,
    meta: Metadata,
    warnings: Vec<String>,
    out: VecDeque<Packet>,
    // reading position
    in_cluster: bool,
    cluster_time: i64,
    cluster_end: Option<u64>,
    done: bool,
}

#[derive(Default)]
struct SeekEntries {
    cues: Option<u64>,
    chapters: Option<u64>,
    tags: Option<u64>,
    tracks: Option<u64>,
    info: Option<u64>,
}

impl MkvDemuxer {
    pub fn open(src: Box<dyn Source>) -> Result<MkvDemuxer> {
        let mut w = Window::new(src);
        // the EBML header
        let e = match read_elem(&mut w)? {
            Hdr::Elem(e) if e.id == id::EBML => e,
            _ => return Err(invalid("not a Matroska file")),
        };
        let size = e.size.ok_or_else(|| invalid("the EBML header has no size"))?;
        let head = w.read_vec(size.min(1 << 20))?;
        w.seek(e.data + size);
        let doc_type = kids(&head).find(|(i, _)| *i == id::DOC_TYPE).map(|(_, v)| string(v)).unwrap_or_default();
        let format = if doc_type == "webm" { Format::WebM } else { Format::Matroska };

        // the Segment
        let seg = loop {
            match read_elem(&mut w)? {
                Hdr::Elem(e) if e.id == id::SEGMENT => break e,
                Hdr::Elem(e) => match e.end() {
                    Some(end) => w.seek(end),
                    None => return Err(invalid("no Segment in the file")),
                },
                _ => return Err(invalid("no Segment in the file")),
            }
        };
        let mut d = MkvDemuxer {
            w,
            format,
            seg_data: seg.data,
            seg_end: seg.end(),
            scale: 1_000_000,
            tb: Timebase::new(1, 1000),
            duration_ticks: None,
            first_cluster: None,
            tracks: vec![],
            infos: vec![],
            by_number: HashMap::new(),
            cues: vec![],
            index_built: false,
            meta: Metadata::default(),
            warnings: vec![],
            out: VecDeque::new(),
            in_cluster: false,
            cluster_time: 0,
            cluster_end: None,
            done: false,
        };
        d.read_headers()?;
        d.finish_tracks();
        d.reset_position();
        if d.tracks.is_empty() {
            return Err(invalid("the file has no tracks"));
        }
        // the length: from Info, or from the last cluster
        if d.duration_ticks.is_none_or(|t| t <= 0) {
            d.duration_ticks = d.tail_duration();
        }
        if let Some(dt) = d.duration_ticks {
            for i in 0..d.tracks.len() {
                let t = &d.tracks[i];
                let end = d.out_time(t, (dt - t.delay).max(0)).max(0);
                d.tracks[i].t.duration = Some(end);
            }
        }
        d.sync_infos();
        Ok(d)
    }

    fn warn(&mut self, s: impl Into<String>) {
        let s = s.into();
        if !self.warnings.contains(&s) && self.warnings.len() < 50 {
            tracing::warn!("matroska: {s}");
            self.warnings.push(s);
        }
    }

    fn sync_infos(&mut self) {
        self.infos = self.tracks.iter().map(|t| t.t.clone()).collect();
    }

    fn reset_position(&mut self) {
        self.in_cluster = false;
        self.cluster_end = None;
        self.cluster_time = 0;
        self.out.clear();
        self.done = false;
        for t in &mut self.tracks {
            t.stage.reset();
            t.last_pts = None;
            if let Some(v) = t.vorbis.as_mut() {
                v.reset();
            }
        }
        self.w.seek(self.first_cluster.unwrap_or(self.seg_data));
    }

    fn ns_to_ticks(&self, ns: i64) -> i64 {
        let s = self.scale as i64;
        if ns >= 0 { (ns + s / 2) / s } else { -((-ns + s / 2) / s) }
    }

    /// Reads a header structure whole.
    fn read_struct(&mut self, e: &Elem) -> Result<Option<Vec<u8>>> {
        let Some(size) = e.size else { return Ok(None) };
        if size > MAX_STRUCT {
            self.warn(format!("a very large element (0x{:X}) was skipped", e.id));
            return Ok(None);
        }
        self.w.seek(e.data);
        match self.w.read_vec(size) {
            Ok(v) => Ok(Some(v)),
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                self.warn("the file is truncated");
                Ok(None)
            }
            Err(e) => Err(e.into()),
        }
    }

    fn read_headers(&mut self) -> Result<()> {
        let mut pos = self.seg_data;
        let mut seek = SeekEntries::default();
        let mut have_tracks = false;
        let mut have_info = false;
        let mut have_cues = false;
        let mut have_chapters = false;
        let mut have_tags = false;
        let mut info_data: Option<Vec<u8>> = None;
        let mut tracks_data: Option<Vec<u8>> = None;
        let mut limit = 0;
        loop {
            self.w.seek(pos);
            let e = match read_elem(&mut self.w) {
                Ok(Hdr::Elem(e)) => e,
                Ok(Hdr::Eof) => break,
                Ok(Hdr::Bad) => {
                    self.warn("damaged data between the headers");
                    if !self.resync()? {
                        break;
                    }
                    pos = self.w.pos();
                    continue;
                }
                Err(e) if is_eof(&e) => break,
                Err(e) => return Err(e),
            };
            limit += 1;
            if limit > 10_000 {
                break;
            }
            match e.id {
                id::SEEK_HEAD => {
                    if let Some(d) = self.read_struct(&e)? {
                        for (i, s) in kids(&d) {
                            if i != id::SEEK {
                                continue;
                            }
                            let mut sid = 0u64;
                            let mut sp = None;
                            for (k, v) in kids(s) {
                                match k {
                                    id::SEEK_ID => sid = uint(v),
                                    id::SEEK_POSITION => sp = Some(uint(v)),
                                    _ => {}
                                }
                            }
                            let Some(p) = sp.and_then(|p| p.checked_add(self.seg_data)) else { continue };
                            match sid as u32 {
                                id::CUES => seek.cues = Some(p),
                                id::CHAPTERS => seek.chapters = Some(p),
                                id::TAGS => seek.tags = Some(p),
                                id::TRACKS => seek.tracks = Some(p),
                                id::INFO => seek.info = Some(p),
                                _ => {}
                            }
                        }
                    }
                }
                id::INFO if !have_info => {
                    info_data = self.read_struct(&e)?;
                    have_info = info_data.is_some();
                }
                id::TRACKS if !have_tracks => {
                    tracks_data = self.read_struct(&e)?;
                    have_tracks = tracks_data.is_some();
                }
                id::CUES if !have_cues => {
                    if let Some(d) = self.read_struct(&e)? {
                        self.cues = parse_cues(&d, self.seg_data);
                        have_cues = true;
                    }
                }
                id::CHAPTERS if !have_chapters => {
                    if let Some(d) = self.read_struct(&e)? {
                        self.parse_chapters(&d);
                        have_chapters = true;
                    }
                }
                id::TAGS if !have_tags => {
                    if let Some(d) = self.read_struct(&e)? {
                        self.parse_tags(&d);
                        have_tags = true;
                    }
                }
                id::CLUSTER => {
                    if self.first_cluster.is_none() {
                        self.first_cluster = Some(e.pos);
                    }
                    if have_tracks && have_info {
                        break;
                    }
                    // Tracks after the clusters: look where the SeekHead says
                    match e.end() {
                        Some(end) => {
                            pos = end;
                            continue;
                        }
                        None => break,
                    }
                }
                _ => {}
            }
            match e.end() {
                Some(end) => pos = end,
                None => break,
            }
            if let Some(end) = self.seg_end
                && pos >= end
            {
                break;
            }
        }
        // what the SeekHead knows and the walk didn't reach
        if !have_tracks
            && let Some(p) = seek.tracks
            && let Some(d) = self.read_at(p, id::TRACKS)?
        {
            tracks_data = Some(d);
        }
        if !have_info
            && let Some(p) = seek.info
            && let Some(d) = self.read_at(p, id::INFO)?
        {
            info_data = Some(d);
        }
        if let Some(d) = info_data {
            self.parse_info(&d);
        }
        let Some(td) = tracks_data else { return Err(invalid("the file has no Tracks")) };
        self.parse_tracks(&td);
        if !have_cues
            && let Some(p) = seek.cues
            && let Some(d) = self.read_at(p, id::CUES)?
        {
            self.cues = parse_cues(&d, self.seg_data);
        }
        if !have_chapters
            && let Some(p) = seek.chapters
            && let Some(d) = self.read_at(p, id::CHAPTERS)?
        {
            self.parse_chapters(&d);
        }
        if !have_tags
            && let Some(p) = seek.tags
            && let Some(d) = self.read_at(p, id::TAGS)?
        {
            self.parse_tags(&d);
        }
        if self.first_cluster.is_none() {
            // no cluster seen on the way: find one
            self.w.seek(self.seg_data);
            if self.resync().unwrap_or(false) {
                self.first_cluster = Some(self.w.pos());
            }
        }
        self.cues.sort_by_key(|c| c.time);
        Ok(())
    }

    /// The data of the element `want` at `pos`, if it's there.
    fn read_at(&mut self, pos: u64, want: u32) -> Result<Option<Vec<u8>>> {
        if self.w.len().is_some_and(|l| pos >= l) {
            return Ok(None);
        }
        self.w.seek(pos);
        match read_elem(&mut self.w) {
            Ok(Hdr::Elem(e)) if e.id == want => self.read_struct(&e),
            Ok(_) => Ok(None),
            Err(e) if is_eof(&e) => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn parse_info(&mut self, d: &[u8]) {
        let mut duration = None;
        for (i, v) in kids(d) {
            match i {
                id::TIMESTAMP_SCALE => {
                    let s = uint(v);
                    if (1..=1_000_000_000).contains(&s) {
                        self.scale = s;
                    } else {
                        self.warn("an unusual TimestampScale was ignored");
                    }
                }
                id::DURATION => duration = Some(float(v)),
                id::TITLE => self.meta.title = Some(string(v)),
                id::WRITING_APP => {
                    if self.meta.encoder.is_none() {
                        self.meta.encoder = Some(string(v));
                    }
                }
                id::MUXING_APP => {
                    if self.meta.encoder.is_none() {
                        self.meta.encoder = Some(string(v));
                    }
                }
                id::DATE_UTC => self.meta.created = Some(iso_date(sint(v))),
                _ => {}
            }
        }
        let g = gcd(self.scale, 1_000_000_000);
        self.tb = Timebase::new((self.scale / g) as u32, (1_000_000_000 / g) as u32);
        self.duration_ticks = duration.filter(|d| d.is_finite() && *d > 0.0 && *d < 9e18).map(|d| d.round() as i64);
    }

    fn parse_chapters(&mut self, d: &[u8]) {
        fn atoms(d: &[u8], out: &mut Vec<(i64, String)>, depth: usize) {
            for (i, v) in kids(d) {
                if i != id::CHAPTER_ATOM || depth > 8 {
                    continue;
                }
                let mut start = None;
                let mut name = String::new();
                let mut enabled = true;
                for (k, x) in kids(v) {
                    match k {
                        id::CHAPTER_TIME_START => start = Some(uint(x) as i64),
                        id::CHAPTER_FLAG_ENABLED => enabled = uint(x) != 0,
                        id::CHAPTER_DISPLAY if name.is_empty() => {
                            if let Some((_, s)) = kids(x).find(|(i, _)| *i == id::CHAP_STRING) {
                                name = string(s);
                            }
                        }
                        _ => {}
                    }
                }
                if let (Some(s), true) = (start, enabled) {
                    out.push((s, name));
                }
                atoms(v, out, depth + 1);
            }
        }
        let mut out = vec![];
        if let Some((_, ed)) = kids(d).find(|(i, _)| *i == id::EDITION_ENTRY) {
            atoms(ed, &mut out, 0);
        }
        out.sort_by_key(|c| c.0);
        self.meta.chapters = out;
    }

    fn parse_tags(&mut self, d: &[u8]) {
        fn simple(d: &[u8], f: &mut dyn FnMut(&str, &str), depth: usize) {
            for (i, v) in kids(d) {
                if i != id::SIMPLE_TAG || depth > 4 {
                    continue;
                }
                let mut name = String::new();
                let mut val = String::new();
                for (k, x) in kids(v) {
                    match k {
                        id::TAG_NAME => name = string(x),
                        id::TAG_STRING => val = string(x),
                        _ => {}
                    }
                }
                f(&name, &val);
                simple(v, f, depth + 1);
            }
        }
        let mut title = None;
        let mut artist = None;
        let mut encoder = None;
        for (i, tag) in kids(d) {
            if i != id::TAG {
                continue;
            }
            simple(
                tag,
                &mut |n, v| match n.to_ascii_uppercase().as_str() {
                    "TITLE" if title.is_none() => title = Some(v.to_string()),
                    "ARTIST" if artist.is_none() => artist = Some(v.to_string()),
                    "ENCODER" if encoder.is_none() => encoder = Some(v.to_string()),
                    _ => {}
                },
                0,
            );
        }
        if let Some(t) = title {
            self.meta.title = Some(t);
        }
        if artist.is_some() {
            self.meta.artist = artist;
        }
        if encoder.is_some() {
            self.meta.encoder = encoder;
        }
    }

    fn parse_tracks(&mut self, d: &[u8]) {
        for (i, v) in kids(d) {
            if i == id::TRACK_ENTRY
                && let Some(t) = self.parse_track(v)
            {
                self.by_number.insert(t.number, self.tracks.len());
                self.tracks.push(t);
            }
        }
    }

    fn ns_to_ticks_u(&self, ns: u64) -> i64 {
        self.ns_to_ticks(ns.min(i64::MAX as u64 / 2) as i64)
    }

    fn parse_track(&mut self, d: &[u8]) -> Option<TrackSt> {
        let mut number = 0u64;
        let mut ty = 0u64;
        let mut enabled = true;
        let mut default = true;
        let mut default_ns = None;
        let mut name = None;
        let mut language: Option<String> = None;
        let mut bcp47: Option<String> = None;
        let mut codec_id = String::new();
        let mut private: &[u8] = &[];
        let mut delay_ns = 0u64;
        let mut preroll_ns = 0u64;
        let mut video: Option<&[u8]> = None;
        let mut audio: Option<&[u8]> = None;
        let mut encodings: Option<&[u8]> = None;
        for (i, v) in kids(d) {
            match i {
                id::TRACK_NUMBER => number = uint(v),
                id::TRACK_TYPE => ty = uint(v),
                id::FLAG_ENABLED => enabled = uint(v) != 0,
                id::FLAG_DEFAULT => default = uint(v) != 0,
                id::DEFAULT_DURATION => default_ns = Some(uint(v)),
                id::NAME => name = Some(string(v)).filter(|s| !s.is_empty()),
                id::LANGUAGE => language = Some(string(v)),
                id::LANGUAGE_BCP47 => bcp47 = Some(string(v)),
                id::CODEC_ID => codec_id = string(v),
                id::CODEC_PRIVATE => private = v,
                id::CODEC_DELAY => delay_ns = uint(v),
                id::SEEK_PRE_ROLL => preroll_ns = uint(v),
                id::VIDEO => video = Some(v),
                id::AUDIO => audio = Some(v),
                id::CONTENT_ENCODINGS => encodings = Some(v),
                _ => {}
            }
        }
        if number == 0 {
            return None;
        }
        // content encodings: only header stripping is undone
        let mut strip = None;
        let mut unsupported = false;
        if let Some(enc) = encodings {
            for (i, e) in kids(enc) {
                if i != id::CONTENT_ENCODING {
                    continue;
                }
                let ty = kids(e).find(|(i, _)| *i == id::CONTENT_ENCODING_TYPE).map(|(_, v)| uint(v)).unwrap_or(0);
                if ty != 0 {
                    unsupported = true;
                    continue;
                }
                match kids(e).find(|(i, _)| *i == id::CONTENT_COMPRESSION) {
                    Some((_, c)) => {
                        let algo =
                            kids(c).find(|(i, _)| *i == id::CONTENT_COMP_ALGO).map(|(_, v)| uint(v)).unwrap_or(0);
                        if algo == 3 {
                            strip = Some(
                                kids(c)
                                    .find(|(i, _)| *i == id::CONTENT_COMP_SETTINGS)
                                    .map(|(_, v)| v.to_vec())
                                    .unwrap_or_default(),
                            );
                        } else {
                            unsupported = true;
                        }
                    }
                    None => unsupported = true,
                }
            }
        }
        let kind = match ty {
            1 => TrackKind::Video,
            2 => TrackKind::Audio,
            0x11 => TrackKind::Subtitle,
            _ => TrackKind::Data,
        };

        // audio and video elements
        let mut a_rate = 8000.0f64;
        let mut a_out: Option<f64> = None;
        let mut a_ch = 1u64;
        let mut a_bits = 0u64;
        if let Some(a) = audio {
            for (i, v) in kids(a) {
                match i {
                    id::SAMPLING_FREQUENCY => a_rate = float(v),
                    id::OUTPUT_SAMPLING_FREQUENCY => a_out = Some(float(v)),
                    id::CHANNELS => a_ch = uint(v),
                    id::BIT_DEPTH => a_bits = uint(v),
                    _ => {}
                }
            }
        }
        let (mut width, mut height) = (0u64, 0u64);
        let (mut dw, mut dh, mut dunit) = (0u64, 0u64, 0u64);
        let mut alpha_mode = 0u64;
        let mut colour: Option<ColourEl> = None;
        if let Some(vd) = video {
            for (i, v) in kids(vd) {
                match i {
                    id::PIXEL_WIDTH => width = uint(v),
                    id::PIXEL_HEIGHT => height = uint(v),
                    id::DISPLAY_WIDTH => dw = uint(v),
                    id::DISPLAY_HEIGHT => dh = uint(v),
                    id::DISPLAY_UNIT => dunit = uint(v),
                    id::ALPHA_MODE => alpha_mode = uint(v),
                    id::COLOUR => {
                        let mut c = Colour::UNSPECIFIED;
                        let (mut bits, mut sh, mut sv) = (None, None, None);
                        for (k, x) in kids(v) {
                            match k {
                                id::MATRIX => c.matrix = uint(x).min(255) as u8,
                                id::TRANSFER => c.transfer = uint(x).min(255) as u8,
                                id::PRIMARIES => c.primaries = uint(x).min(255) as u8,
                                id::RANGE => c.full_range = uint(x) == 2,
                                id::BITS_PER_CHANNEL => bits = Some(uint(x)),
                                id::CHROMA_SUB_H => sh = Some(uint(x)),
                                id::CHROMA_SUB_V => sv = Some(uint(x)),
                                _ => {}
                            }
                        }
                        colour = Some((c, bits, sh, sv));
                    }
                    _ => {}
                }
            }
        }

        // the codec
        let (mut codec, mut config) = map_codec(&codec_id, private, a_bits, a_rate, a_out, a_ch);
        if unsupported {
            codec = Codec::Unknown(format!("{codec_id} (encrypted or compressed)"));
            config = Vec::new();
        }
        let mut t = Track {
            index: self.tracks.len(),
            id: number,
            kind,
            codec: codec.clone(),
            config: Bytes::new(),
            alpha_config: None,
            timebase: self.tb,
            duration: None,
            samples: None,
            video: None,
            audio: None,
            language: Some(
                language
                    .or_else(|| bcp47.map(|b| b.split('-').next().unwrap_or("").to_string()))
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "eng".into()),
            ),
            title: name,
            default: default && enabled,
        };
        let default_dur = default_ns.filter(|n| *n > 0).map(|n| self.ns_to_ticks_u(n));
        let delay = self.ns_to_ticks_u(delay_ns);
        let mut depth = 0usize;
        let mut reorders = false;
        let mut mp3_rate = 0;

        match kind {
            TrackKind::Video => {
                let params = headers::video_params(&codec, &config);
                if matches!(codec, Codec::H264 | Codec::Hevc | Codec::Mpeg2 | Codec::Mpeg4Part2) {
                    reorders = true;
                    depth = params.as_ref().and_then(|p| p.reorder_depth).unwrap_or(0) as usize;
                }
                let mut w = width as u32;
                let mut h = height as u32;
                if (w == 0 || h == 0)
                    && let Some((pw, ph)) = params.as_ref().and_then(|p| p.size)
                {
                    w = pw;
                    h = ph;
                }
                let mut par = Rational::new(1, 1);
                if dunit == 0 && dw > 0 && dh > 0 && w > 0 && h > 0 {
                    let num = dw.saturating_mul(h as u64);
                    let den = dh.saturating_mul(w as u64);
                    par = headers::reduce(num, den);
                } else if let Some(p) = params.as_ref().and_then(|p| p.sample_aspect) {
                    par = p;
                }
                let mut col = params.as_ref().and_then(|p| p.colour).unwrap_or(Colour::UNSPECIFIED);
                let mut depth_bits = params.as_ref().map(|p| p.bit_depth).unwrap_or(0);
                let mut shift = params.as_ref().map(|p| p.chroma_shift);
                if let Some((c, bits, sh, sv)) = colour {
                    let pick = |from_file: u8, from_stream: u8| if from_file != 2 { from_file } else { from_stream };
                    col = Colour {
                        primaries: pick(c.primaries, col.primaries),
                        transfer: pick(c.transfer, col.transfer),
                        matrix: pick(c.matrix, col.matrix),
                        full_range: c.full_range || col.full_range,
                    };
                    if depth_bits == 0
                        && let Some(b) = bits
                    {
                        depth_bits = b.min(16) as u8;
                    }
                    if shift.is_none()
                        && let (Some(sh), Some(sv)) = (sh, sv)
                    {
                        shift = Some((sh.min(1) as u8, sv.min(1) as u8));
                    }
                }
                let alpha = alpha_mode == 1;
                t.video = Some(VideoInfo {
                    width: w,
                    height: h,
                    rotation: Rotation::None,
                    flip: false,
                    pixel_aspect: par,
                    colour: col,
                    frame_rate: default_dur
                        .and(default_ns)
                        .filter(|n| *n > 0)
                        .map(|n| headers::reduce(1_000_000_000, n)),
                    bit_depth: if depth_bits == 0 { 8 } else { depth_bits },
                    chroma_shift: shift.unwrap_or((1, 1)),
                    alpha,
                });
            }
            TrackKind::Audio => {
                let params = headers::audio_params(&codec, &config);
                let mut rate = a_out.unwrap_or(a_rate).round() as u32;
                let mut channels = a_ch.min(255) as u16;
                let mut bits = 0u16;
                let mut frame_samples = 0;
                let mut priming = 0;
                match &codec {
                    Codec::Opus => {
                        rate = 48000;
                        priming = params
                            .as_ref()
                            .map(|p| p.pre_skip)
                            .unwrap_or_else(|| (delay_ns as u128 * 48000 / 1_000_000_000).min(u32::MAX as u128) as u32);
                    }
                    Codec::Aac => frame_samples = 1024,
                    Codec::Mp3 => {
                        mp3_rate = rate;
                        frame_samples = if rate < 32000 { 576 } else { 1152 };
                    }
                    Codec::Ac3 => frame_samples = 1536,
                    Codec::Pcm(p) => bits = p.bits,
                    _ => {}
                }
                if let Some(p) = &params {
                    rate = p.rate;
                    if p.channels > 0 {
                        channels = p.channels;
                    }
                    if p.bits > 0 {
                        bits = p.bits;
                    }
                    if p.frame_samples > 0 {
                        frame_samples = p.frame_samples;
                    }
                }
                t.audio = Some(AudioInfo { rate, channels, bits, frame_samples, priming });
            }
            _ => {}
        }
        t.config = Bytes::from(config);

        // pass durations by what the codec says
        let vorbis = if codec == Codec::Vorbis {
            xiph_unlace(&t.config).filter(|p| p.len() == 3).and_then(|p| VorbisTiming::from_headers(p[0], p[2]))
        } else {
            None
        };
        Some(TrackSt {
            number,
            default_dur,
            delay,
            preroll: self.ns_to_ticks_u(preroll_ns),
            delay_ns,
            exact_rate: 0,
            strip,
            stage: Stage::new(depth),
            selected: true,
            est_dur: 0,
            last_pts: None,
            vorbis,
            mp3_rate,
            video: kind == TrackKind::Video,
            video_codec_reorders: reorders,
            t,
        })
    }

    /// After the headers: the reorder depth of streams that don't say (a short pass over their
    /// first blocks).
    fn finish_tracks(&mut self) {
        for i in 0..self.tracks.len() {
            if !self.tracks[i].video_codec_reorders {
                continue;
            }
            let number = self.tracks[i].number;
            let found = self.prescan_depth(number);
            let t = &mut self.tracks[i];
            if found > t.stage.depth {
                t.stage = Stage::new(found.min(16));
            }
        }
        let (tb, scale) = (self.tb, self.scale);
        for t in &mut self.tracks {
            t.t.timebase = tb;
            let rate = t.t.audio.as_ref().map_or(0, |a| a.rate);
            if rate > 0 && t.delay_ns % scale != 0 {
                t.exact_rate = rate;
                t.t.timebase = Timebase::new(1, rate);
            }
        }
    }

    /// A time in ticks with the track's delay taken off, in the track's own timebase.
    fn out_time(&self, t: &TrackSt, ticks: i64) -> i64 {
        if t.exact_rate == 0 {
            return ticks;
        }
        let rate = t.exact_rate as i128;
        let raw_ns = ticks.saturating_add(t.delay) as i128 * self.scale as i128;
        let samples = |ns: i128| (ns * rate + 500_000_000).div_euclid(1_000_000_000);
        (samples(raw_ns) - samples(t.delay_ns as i128)).clamp(i64::MIN as i128 / 2, i64::MAX as i128 / 2) as i64
    }

    /// A length in ticks, in the track's own timebase.
    fn out_len(&self, t: &TrackSt, ticks: i64) -> i64 {
        if t.exact_rate == 0 {
            return ticks;
        }
        let ns = ticks as i128 * self.scale as i128;
        ((ns * t.exact_rate as i128 + 500_000_000) / 1_000_000_000).clamp(0, i64::MAX as i128 / 2) as i64
    }

    /// A time in the track's own timebase as ticks with its delay taken off.
    fn in_time(&self, t: &TrackSt, time: i64) -> i64 {
        if t.exact_rate == 0 {
            return time;
        }
        let rate = t.exact_rate as i128;
        let delay = (t.delay_ns as i128 * rate + 500_000_000).div_euclid(1_000_000_000);
        let raw_ns = (time as i128 + delay) * 1_000_000_000 / rate;
        self.ns_to_ticks(raw_ns.clamp(i64::MIN as i128 / 2, i64::MAX as i128 / 2) as i64).saturating_sub(t.delay)
    }

    /// The most pictures any one has that were decoded before it and show after it, among the
    /// first blocks of a track.
    fn prescan_depth(&mut self, number: u64) -> usize {
        let Some(first) = self.first_cluster else { return 0 };
        let saved = (self.w.pos(), self.in_cluster, self.cluster_time, self.cluster_end);
        self.w.seek(first);
        self.in_cluster = false;
        let mut times: Vec<i64> = vec![];
        while times.len() < 48 && self.w.pos() < first.saturating_add(32 << 20) {
            match self.next_block(Scan::Track(number)) {
                Ok(Some(b)) => times.push(b.time),
                _ => break,
            }
        }
        self.w.seek(saved.0);
        (self.in_cluster, self.cluster_time, self.cluster_end) = (saved.1, saved.2, saved.3);
        let mut depth = 0;
        for i in 0..times.len() {
            let ahead = times[..i].iter().filter(|t| **t > times[i]).count();
            depth = depth.max(ahead);
        }
        depth
    }

    /// Reads on from garbage to the next Cluster; false when there isn't one.
    fn resync(&mut self) -> Result<bool> {
        let start = self.w.pos();
        let mut p = start + 1;
        const CID: [u8; 4] = [0x1F, 0x43, 0xB6, 0x75];
        loop {
            self.w.seek(p);
            let (found, advance) = {
                let buf = self.w.peek(64 << 10)?;
                if buf.len() < 4 {
                    return Ok(false);
                }
                match buf.windows(4).position(|w| w == CID) {
                    Some(i) => (Some(i), i),
                    None => (None, buf.len() - 3),
                }
            };
            match found {
                Some(i) => {
                    let cand = p + i as u64;
                    self.w.seek(cand);
                    if self.plausible_cluster()? {
                        self.w.seek(cand);
                        self.in_cluster = false;
                        return Ok(true);
                    }
                    p = cand + 1;
                }
                None => p += advance as u64,
            }
        }
    }

    fn plausible_cluster(&mut self) -> Result<bool> {
        let Hdr::Elem(c) = read_elem(&mut self.w)? else { return Ok(false) };
        if c.id != id::CLUSTER {
            return Ok(false);
        }
        if let (Some(end), Some(len)) = (c.size, self.w.len())
            && c.data.saturating_add(end) > len.saturating_add(1 << 30)
        {
            return Ok(false);
        }
        // a cluster is empty or starts with something that belongs in one
        if c.size == Some(0) {
            return Ok(true);
        }
        match read_elem(&mut self.w)? {
            Hdr::Elem(k) => Ok(is_cluster_child(k.id) && k.size.is_none_or(|s| c.size.is_none_or(|cs| s <= cs))),
            _ => Ok(false),
        }
    }

    /// The next block of the asked-for tracks.
    fn next_block(&mut self, scan: Scan) -> Result<Option<Blk>> {
        match self.next_block_inner(scan) {
            Err(e) if is_eof(&e) => {
                self.warn("the file is truncated");
                Ok(None)
            }
            r => r,
        }
    }

    fn wanted(&self, number: u64, scan: Scan) -> bool {
        match scan {
            Scan::Read => self.by_number.get(&number).is_some_and(|i| self.tracks[*i].selected),
            Scan::Track(n) => n == number,
            Scan::Any => true,
        }
    }

    fn next_block_inner(&mut self, scan: Scan) -> Result<Option<Blk>> {
        loop {
            if self.in_cluster
                && let Some(end) = self.cluster_end
                && self.w.pos() >= end
            {
                self.in_cluster = false;
            }
            if let Some(end) = self.seg_end
                && !self.in_cluster
                && self.w.pos() >= end
            {
                return Ok(None);
            }
            let e = match read_elem(&mut self.w)? {
                Hdr::Elem(e) => e,
                Hdr::Eof => return Ok(None),
                Hdr::Bad => {
                    let at = self.w.pos();
                    self.warn(format!("damaged data skipped at byte {at}"));
                    if !self.resync()? {
                        return Ok(None);
                    }
                    continue;
                }
            };
            // sizes that can't be right
            if let (Some(end), Some(len)) = (e.end(), self.w.len())
                && end > len
                && e.id != id::CLUSTER
            {
                // the end of a truncated file
                if is_cluster_child(e.id) || is_level1(e.id) {
                    self.warn("the file is truncated");
                    return Ok(None);
                }
            }
            if self.in_cluster
                && let (Some(end), Some(cend)) = (e.end(), self.cluster_end)
                && end > cend
                && !is_level1(e.id)
            {
                self.warn(format!("a damaged element at byte {} was skipped", e.pos));
                self.w.seek(e.pos);
                if !self.resync()? {
                    return Ok(None);
                }
                continue;
            }
            match e.id {
                id::CLUSTER => {
                    self.in_cluster = true;
                    self.cluster_time = 0;
                    self.cluster_end = e.end();
                    if self.first_cluster.is_none() {
                        self.first_cluster = Some(e.pos);
                    }
                }
                x if is_level1(x) => {
                    self.in_cluster = false;
                    match e.end() {
                        Some(end) => self.w.seek(end),
                        None => {
                            if !self.resync()? {
                                return Ok(None);
                            }
                        }
                    }
                }
                _ if !self.in_cluster => match e.end() {
                    // something between the clusters (Void, CRC, unknown elements)
                    Some(end) if self.known_id(e.id) => self.w.seek(end),
                    _ => {
                        self.w.seek(e.pos);
                        let at = e.pos;
                        self.warn(format!("damaged data skipped at byte {at}"));
                        if !self.resync()? {
                            return Ok(None);
                        }
                    }
                },
                id::TIMESTAMP => {
                    let size = e.size.unwrap_or(0).min(8);
                    let v = self.w.read_vec(size)?;
                    self.cluster_time = uint(&v) as i64;
                    if let Some(end) = e.end() {
                        self.w.seek(end);
                    }
                }
                id::SIMPLE_BLOCK => {
                    if let Some(b) = self.simple_block(&e, scan)? {
                        return Ok(Some(b));
                    }
                }
                id::BLOCK_GROUP => {
                    if let Some(b) = self.block_group(&e, scan)? {
                        return Ok(Some(b));
                    }
                }
                _ => match e.end() {
                    Some(end) => self.w.seek(end),
                    None => {
                        self.w.seek(e.pos);
                        if !self.resync()? {
                            return Ok(None);
                        }
                    }
                },
            }
        }
    }

    fn known_id(&self, i: u32) -> bool {
        matches!(i, id::VOID | id::CRC32 | id::EBML | id::SEGMENT) || is_cluster_child(i)
    }

    fn resume_for(&self, e: &Elem) -> Resume {
        Resume { pos: e.pos, cluster_time: self.cluster_time, cluster_end: self.cluster_end }
    }

    fn simple_block(&mut self, e: &Elem, scan: Scan) -> Result<Option<Blk>> {
        let Some(size) = e.size else {
            return Err(invalid("a block of unknown size"));
        };
        let end = e.data + size;
        let mut head = [0u8; 16];
        let got = self.w.peek(16)?;
        let n = got.len().min(16);
        head[..n].copy_from_slice(&got[..n]);
        let Some((track, tl, _)) = vint(&head[..n]) else {
            self.w.seek(end);
            return Ok(None);
        };
        if !self.wanted(track, scan) || n < tl + 3 {
            self.w.seek(end);
            return Ok(None);
        }
        let rel = i16::from_be_bytes([head[tl], head[tl + 1]]) as i64;
        let flags = head[tl + 2];
        let hdr = tl as u64 + 3;
        let data = if matches!(scan, Scan::Read) {
            if size < hdr {
                self.w.seek(end);
                return Ok(None);
            }
            self.w.seek(e.data + hdr);
            self.w.read_bytes(size - hdr)?
        } else {
            self.w.seek(end);
            Bytes::new()
        };
        self.w.seek(end);
        Ok(Some(Blk {
            track,
            time: self.cluster_time.saturating_add(rel),
            keyframe: flags & 0x80 != 0,
            lacing: (flags >> 1) & 3,
            data,
            duration: None,
            alpha: None,
            resume: self.resume_for(e),
        }))
    }

    fn block_group(&mut self, e: &Elem, scan: Scan) -> Result<Option<Blk>> {
        let Some(size) = e.size else {
            return Err(invalid("a block group of unknown size"));
        };
        let end = e.data + size;
        let mut blk: Option<Blk> = None;
        let mut reference = false;
        let mut duration = None;
        let mut alpha = None;
        loop {
            if self.w.pos() >= end {
                break;
            }
            let k = match read_elem(&mut self.w)? {
                Hdr::Elem(k) => k,
                _ => break,
            };
            let Some(ksize) = k.size else { break };
            let kend = k.data + ksize;
            if kend > end {
                break;
            }
            match k.id {
                id::BLOCK => {
                    let mut head = [0u8; 16];
                    let got = self.w.peek(16)?;
                    let n = got.len().min(16);
                    head[..n].copy_from_slice(&got[..n]);
                    let Some((track, tl, _)) = vint(&head[..n]) else { break };
                    if !self.wanted(track, scan) || n < tl + 3 {
                        self.w.seek(end);
                        return Ok(None);
                    }
                    let rel = i16::from_be_bytes([head[tl], head[tl + 1]]) as i64;
                    let flags = head[tl + 2];
                    let hdr = tl as u64 + 3;
                    let data = if matches!(scan, Scan::Read) && ksize >= hdr {
                        self.w.seek(k.data + hdr);
                        self.w.read_bytes(ksize - hdr)?
                    } else {
                        Bytes::new()
                    };
                    blk = Some(Blk {
                        track,
                        time: self.cluster_time.saturating_add(rel),
                        keyframe: true,
                        lacing: (flags >> 1) & 3,
                        data,
                        duration: None,
                        alpha: None,
                        resume: self.resume_for(e),
                    });
                }
                id::BLOCK_DURATION => duration = Some(uint(&self.w.read_vec(ksize.min(8))?)),
                id::REFERENCE_BLOCK => reference = true,
                id::BLOCK_ADDITIONS if matches!(scan, Scan::Read) => {
                    let d = self.w.read_vec(ksize)?;
                    for (i, more) in kids(&d) {
                        if i != id::BLOCK_MORE {
                            continue;
                        }
                        let mut add_id = 1;
                        let mut payload = None;
                        for (j, v) in kids(more) {
                            match j {
                                id::BLOCK_ADD_ID => add_id = uint(v),
                                id::BLOCK_ADDITIONAL => payload = Some(v),
                                _ => {}
                            }
                        }
                        if add_id == 1
                            && let Some(p) = payload
                        {
                            alpha = Some(Bytes::copy_from_slice(p));
                        }
                    }
                }
                _ => {}
            }
            self.w.seek(kend);
        }
        self.w.seek(end);
        Ok(blk.map(|mut b| {
            b.keyframe = !reference;
            b.duration = duration;
            b.alpha = alpha;
            b
        }))
    }

    fn set_resume(&mut self, r: Resume) {
        self.w.seek(r.pos);
        self.in_cluster = true;
        self.cluster_time = r.cluster_time;
        self.cluster_end = r.cluster_end;
    }

    /// Enters the cluster at `pos` and finds where its blocks start (or the block the index
    /// points at). False when there is no cluster there.
    fn enter_cluster(&mut self, pos: u64, rel: Option<u64>) -> Result<bool> {
        self.w.seek(pos);
        let c = match read_elem(&mut self.w) {
            Ok(Hdr::Elem(c)) if c.id == id::CLUSTER => c,
            Ok(_) => return Ok(false),
            Err(e) if is_eof(&e) => return Ok(false),
            Err(e) => return Err(e),
        };
        self.in_cluster = true;
        self.cluster_end = c.end();
        self.cluster_time = 0;
        let mut first_block = c.data;
        for _ in 0..16 {
            let at = self.w.pos();
            match read_elem(&mut self.w) {
                Ok(Hdr::Elem(k)) => match k.id {
                    id::TIMESTAMP => {
                        let v = self.w.read_vec(k.size.unwrap_or(0).min(8))?;
                        self.cluster_time = uint(&v) as i64;
                        first_block = k.end().unwrap_or(self.w.pos());
                        self.w.seek(first_block);
                        break;
                    }
                    id::SIMPLE_BLOCK | id::BLOCK_GROUP => {
                        first_block = at;
                        break;
                    }
                    _ => match k.end() {
                        Some(end) => {
                            first_block = end;
                            self.w.seek(end);
                        }
                        None => break,
                    },
                },
                _ => break,
            }
        }
        let mut start = first_block;
        if let Some(r) = rel {
            let p = c.data.saturating_add(r);
            let inside = self.cluster_end.is_none_or(|e| p < e) && self.w.len().is_none_or(|l| p < l);
            if inside && p >= first_block {
                self.w.seek(p);
                if let Ok(Hdr::Elem(k)) = read_elem(&mut self.w)
                    && matches!(k.id, id::SIMPLE_BLOCK | id::BLOCK_GROUP)
                {
                    start = p;
                }
            }
        }
        self.w.seek(start);
        Ok(true)
    }

    /// Builds the index by walking the clusters: one entry per cluster.
    fn build_index(&mut self) -> Result<()> {
        self.warn("the file has no index; one was built by reading it through");
        let mut cues = vec![];
        let mut pos = self.first_cluster.unwrap_or(self.seg_data);
        let mut guard = 0u64;
        loop {
            guard += 1;
            if guard > 50_000_000 {
                break;
            }
            self.w.seek(pos);
            let e = match read_elem(&mut self.w) {
                Ok(Hdr::Elem(e)) => e,
                Ok(Hdr::Eof) => break,
                Ok(Hdr::Bad) => {
                    if !self.resync()? {
                        break;
                    }
                    pos = self.w.pos();
                    continue;
                }
                Err(e) if is_eof(&e) => break,
                Err(e) => return Err(e),
            };
            if e.id != id::CLUSTER {
                match e.end() {
                    Some(end) if is_level1(e.id) || self.known_id(e.id) => {
                        pos = end;
                        continue;
                    }
                    _ => {
                        self.w.seek(e.pos);
                        if !self.resync()? {
                            break;
                        }
                        pos = self.w.pos();
                        continue;
                    }
                }
            }
            // its timestamp
            let mut time = 0;
            let mut p = e.data;
            for _ in 0..8 {
                self.w.seek(p);
                match read_elem(&mut self.w) {
                    Ok(Hdr::Elem(k)) if k.id == id::TIMESTAMP => {
                        time = uint(&self.w.read_vec(k.size.unwrap_or(0).min(8))?) as i64;
                        break;
                    }
                    Ok(Hdr::Elem(k))
                        if is_cluster_child(k.id) && k.id != id::SIMPLE_BLOCK && k.id != id::BLOCK_GROUP =>
                    {
                        match k.end() {
                            Some(end) => p = end,
                            None => break,
                        }
                    }
                    _ => break,
                }
            }
            cues.push(Cue { time, track: 0, cluster: e.pos, rel: None });
            match e.end() {
                Some(end) if self.w.len().is_none_or(|l| end <= l) => pos = end,
                Some(_) => break,
                None => {
                    // unknown size: step through its children to the next top-level element
                    let mut p = e.data;
                    loop {
                        self.w.seek(p);
                        match read_elem(&mut self.w) {
                            Ok(Hdr::Elem(k)) => {
                                if is_level1(k.id) {
                                    break;
                                }
                                match k.end() {
                                    Some(end) => p = end,
                                    None => break,
                                }
                            }
                            _ => break,
                        }
                    }
                    if p <= e.data {
                        break;
                    }
                    pos = p;
                }
            }
        }
        cues.sort_by_key(|c| c.time);
        self.cues = cues;
        self.index_built = true;
        Ok(())
    }

    /// The timestamp of the last block, for files that don't say how long they are.
    fn tail_duration(&mut self) -> Option<i64> {
        let len = self.w.len()?;
        let saved = (self.w.pos(), self.in_cluster, self.cluster_time, self.cluster_end);
        let from = len.saturating_sub(4 << 20).max(self.seg_data);
        // the last cluster in the tail
        let mut last = None;
        self.w.seek(from);
        while let Ok(true) = self.resync() {
            let p = self.w.pos();
            last = Some(p);
            self.w.seek(p + 1);
            if p + 4 >= len {
                break;
            }
        }
        let mut best = None;
        if let Some(p) = last
            && let Ok(true) = self.enter_cluster(p, None)
        {
            let mut max = None::<i64>;
            while let Ok(Some(b)) = self.next_block(Scan::Any) {
                let dur = b.duration.map(|d| d as i64).unwrap_or(0);
                max = Some(max.unwrap_or(0).max(b.time.saturating_add(dur)));
            }
            best = max;
        }
        self.w.seek(saved.0);
        (self.in_cluster, self.cluster_time, self.cluster_end) = (saved.1, saved.2, saved.3);
        best
    }

    /// A frame's length in ticks.
    fn frame_ticks(&mut self, ti: usize, data: &[u8]) -> i64 {
        let scale = self.scale as i128;
        let samples_to_ticks = |samples: i64, rate: u32| -> i64 {
            if rate == 0 {
                return 0;
            }
            ((samples as i128 * 1_000_000_000 + (rate as i128 * scale) / 2) / (rate as i128 * scale)) as i64
        };
        let t = &mut self.tracks[ti];
        if let Some(d) = t.default_dur {
            return d;
        }
        let rate = t.t.audio.as_ref().map(|a| a.rate).unwrap_or(0);
        match &t.t.codec {
            Codec::Opus => opus_packet_samples(data).map(|s| samples_to_ticks(s as i64, 48000)).unwrap_or(0),
            Codec::Vorbis => match t.vorbis.as_mut() {
                Some(v) => samples_to_ticks(v.packet_samples(data) as i64, v.rate),
                None => 0,
            },
            Codec::Flac => {
                let fixed = t.t.audio.as_ref().map(|a| a.frame_samples).unwrap_or(0);
                flac_frame_samples(data)
                    .or((fixed > 0).then_some(fixed))
                    .map(|s| samples_to_ticks(s as i64, rate))
                    .unwrap_or(0)
            }
            Codec::Aac | Codec::Ac3 => {
                let fs = t.t.audio.as_ref().map(|a| a.frame_samples).unwrap_or(0);
                samples_to_ticks(fs as i64, rate)
            }
            Codec::Mp3 => {
                let fs = t.t.audio.as_ref().map(|a| a.frame_samples).unwrap_or(0);
                samples_to_ticks(fs as i64, if t.mp3_rate > 0 { t.mp3_rate } else { rate })
            }
            Codec::Pcm(p) => {
                let ch = t.t.audio.as_ref().map(|a| a.channels).unwrap_or(1).max(1) as usize;
                let bytes = (p.bits as usize / 8).max(1) * ch;
                samples_to_ticks((data.len() / bytes) as i64, rate)
            }
            _ => t.est_dur,
        }
    }

    /// Turns a block into packets and sends them through their track's decode-time stage.
    fn emit(&mut self, b: Blk) {
        let Some(&ti) = self.by_number.get(&b.track) else { return };
        let frames = match split_lacing(&b.data, b.lacing) {
            Some(f) => f,
            None => {
                self.warn("a block with damaged lacing was skipped");
                return;
            }
        };
        let mut offset = 0i64;
        let count = frames.len();
        for (n, f) in frames.into_iter().enumerate() {
            let data = match &self.tracks[ti].strip {
                Some(s) if !s.is_empty() => {
                    let mut v = Vec::with_capacity(s.len() + f.len());
                    v.extend_from_slice(s);
                    v.extend_from_slice(&f);
                    Bytes::from(v)
                }
                _ => f,
            };
            let mut dur = match (count, b.duration) {
                (1, Some(d)) => d as i64,
                _ => self.frame_ticks(ti, &data),
            };
            let t = &mut self.tracks[ti];
            let pts_raw = b.time.saturating_add(offset);
            if dur == 0 && t.video {
                dur = t.est_dur;
            }
            if t.video
                && let Some(prev) = t.last_pts
            {
                let d = pts_raw - prev;
                if d > 0 && (t.est_dur == 0 || d < t.est_dur) && t.default_dur.is_none() {
                    t.est_dur = d;
                }
            }
            t.last_pts = Some(pts_raw);
            offset = offset.saturating_add(dur);
            let pts = pts_raw.saturating_sub(t.delay);
            let keyframe = if t.video { b.keyframe && n == 0 } else { true };
            let p = Packet {
                track: ti,
                pts,
                dts: pts,
                duration: dur,
                keyframe,
                data,
                alpha: if n == 0 { b.alpha.clone() } else { None },
            };
            let est = t.default_dur.unwrap_or(t.est_dur);
            let mut out = std::mem::take(&mut self.out);
            self.tracks[ti].stage.push(p, est, &mut out);
            self.out = out;
        }
    }

    fn flush_stages(&mut self) {
        let mut out = std::mem::take(&mut self.out);
        for t in &mut self.tracks {
            let est = t.default_dur.unwrap_or(t.est_dur);
            t.stage.flush(est, &mut out);
        }
        self.out = out;
    }

    fn scan_sync(
        &mut self,
        from: Option<Cue>,
        number: u64,
        video: bool,
        target: i64,
        mode: SeekMode,
    ) -> Result<Option<Blk>> {
        match from {
            Some(c) => {
                if !self.enter_cluster(c.cluster, c.rel)? {
                    return Ok(None);
                }
            }
            None => {
                let Some(first) = self.first_cluster else { return Ok(None) };
                if !self.enter_cluster(first, None)? {
                    return Ok(None);
                }
            }
        }
        let mut best: Option<Blk> = None;
        while let Some(b) = self.next_block(Scan::Track(number))? {
            if video && !b.keyframe {
                continue;
            }
            match mode {
                SeekMode::SyncBefore => {
                    if b.time <= target {
                        best = Some(b);
                    } else {
                        break;
                    }
                }
                SeekMode::SyncAfter => {
                    if b.time >= target {
                        return Ok(Some(b));
                    }
                    best = Some(b);
                }
            }
        }
        Ok(best)
    }
}

/// Splits a block's frames by its lacing (0 none, 1 Xiph, 2 fixed-size, 3 EBML).
fn split_lacing(d: &Bytes, lacing: u8) -> Option<Vec<Bytes>> {
    if lacing == 0 {
        return Some(vec![d.clone()]);
    }
    let n = *d.first()? as usize + 1;
    if n == 1 {
        return Some(vec![d.slice(1..)]);
    }
    let mut p = 1usize;
    let mut sizes: Vec<usize> = Vec::with_capacity(n);
    match lacing {
        1 => {
            for _ in 0..n - 1 {
                let mut s = 0usize;
                loop {
                    let b = *d.get(p)?;
                    p += 1;
                    s = s.checked_add(b as usize)?;
                    if b != 255 {
                        break;
                    }
                }
                sizes.push(s);
            }
        }
        3 => {
            let (first, len, _) = vint(d.get(p..)?)?;
            p += len;
            let mut cur = first as i64;
            sizes.push(usize::try_from(cur).ok()?);
            for _ in 1..n - 1 {
                let (raw, len, _) = vint(d.get(p..)?)?;
                p += len;
                let bias = (1i64 << (7 * len - 1)) - 1;
                cur = cur.checked_add(raw as i64 - bias)?;
                sizes.push(usize::try_from(cur).ok()?);
            }
        }
        2 => {
            let rest = d.len().checked_sub(p)?;
            if rest % n != 0 {
                return None;
            }
            sizes = vec![rest / n; n - 1];
        }
        _ => return None,
    }
    let mut out = Vec::with_capacity(n);
    for s in sizes {
        out.push(d.slice(p..p.checked_add(s).filter(|e| *e <= d.len())?));
        p += s;
    }
    out.push(d.slice(p..));
    Some(out)
}

fn parse_cues(d: &[u8], seg: u64) -> Vec<Cue> {
    let mut out = vec![];
    for (i, cp) in kids(d) {
        if i != id::CUE_POINT {
            continue;
        }
        let mut time = 0i64;
        let mut positions = vec![];
        for (k, v) in kids(cp) {
            match k {
                id::CUE_TIME => time = uint(v).min(i64::MAX as u64) as i64,
                id::CUE_TRACK_POSITIONS => {
                    let (mut track, mut cluster, mut rel) = (0, None, None);
                    for (j, x) in kids(v) {
                        match j {
                            id::CUE_TRACK => track = uint(x),
                            id::CUE_CLUSTER_POSITION => cluster = Some(uint(x)),
                            id::CUE_RELATIVE_POSITION => rel = Some(uint(x)),
                            _ => {}
                        }
                    }
                    if let Some(c) = cluster.and_then(|c| c.checked_add(seg)) {
                        positions.push((track, c, rel));
                    }
                }
                _ => {}
            }
        }
        for (track, cluster, rel) in positions {
            out.push(Cue { time, track, cluster, rel });
        }
    }
    out
}

/// The codec and its configuration record for a Matroska codec id.
fn map_codec(
    codec_id: &str,
    private: &[u8],
    bits: u64,
    rate: f64,
    out_rate: Option<f64>,
    channels: u64,
) -> (Codec, Vec<u8>) {
    let p = private.to_vec();
    match codec_id {
        "V_MPEG4/ISO/AVC" => (Codec::H264, p),
        "V_MPEGH/ISO/HEVC" => (Codec::Hevc, p),
        "V_VP8" => (Codec::Vp8, vec![]),
        "V_VP9" => (Codec::Vp9, vpcc_from_private(private)),
        "V_AV1" => (Codec::Av1, p),
        "V_PRORES" => {
            let kind = match private.get(..4) {
                Some(b"apco") => ProResKind::Proxy,
                Some(b"apcs") => ProResKind::Lt,
                Some(b"apch") => ProResKind::Hq,
                Some(b"ap4h") => ProResKind::P4444,
                Some(b"ap4x") => ProResKind::P4444Xq,
                _ => ProResKind::Standard,
            };
            (Codec::ProRes(kind), vec![])
        }
        "V_MJPEG" => (Codec::Mjpeg, vec![]),
        "V_FFV1" => (Codec::Ffv1, p),
        "V_MPEG2" | "V_MPEG1" => (Codec::Mpeg2, p),
        "V_MPEG4/ISO/ASP" | "V_MPEG4/ISO/SP" | "V_MPEG4/ISO/AP" => (Codec::Mpeg4Part2, p),
        "A_OPUS" => (Codec::Opus, p),
        "A_VORBIS" => (Codec::Vorbis, p),
        "A_FLAC" => {
            let mut c = p;
            if !c.starts_with(b"fLaC") {
                let mut v = b"fLaC".to_vec();
                v.extend_from_slice(&c);
                c = v;
            }
            (Codec::Flac, c)
        }
        "A_MPEG/L3" => (Codec::Mp3, vec![]),
        "A_AC3" | "A_AC3/BSID9" | "A_AC3/BSID10" => (Codec::Ac3, vec![]),
        "A_EAC3" => (Codec::Eac3, vec![]),
        "A_PCM/INT/LIT" | "A_PCM/INT/BIG" => {
            let b = if bits == 0 { 16 } else { bits.min(64) as u16 };
            (
                Codec::Pcm(PcmFormat { bits: b, float: false, big_endian: codec_id.ends_with("BIG"), signed: b != 8 }),
                vec![],
            )
        }
        "A_PCM/FLOAT/IEEE" => {
            let b = if bits == 0 { 32 } else { bits.min(64) as u16 };
            (Codec::Pcm(PcmFormat { bits: b, float: true, big_endian: false, signed: true }), vec![])
        }
        "S_TEXT/UTF8" => (Codec::Text(TextFormat::Utf8), vec![]),
        "S_TEXT/WEBVTT" | "D_WEBVTT/SUBTITLES" | "D_WEBVTT/CAPTIONS" => (Codec::Text(TextFormat::WebVtt), p),
        s if s == "A_AAC" || s.starts_with("A_AAC/") => {
            if !private.is_empty() {
                return (Codec::Aac, p);
            }
            // the legacy ids: object type and SBR in the name, the rest from the audio element
            let object = if s.contains("MAIN") {
                1
            } else if s.contains("SSR") {
                3
            } else if s.contains("LTP") {
                4
            } else {
                2
            };
            let sbr = s.ends_with("/SBR");
            let core = rate.round() as u32;
            let asc = if sbr {
                let out = out_rate.map(|r| r.round() as u32).filter(|r| *r > core).unwrap_or(core.saturating_mul(2));
                crate::demux::conf::build_asc(object, core, channels.min(15) as u8, Some(out))
            } else {
                crate::demux::conf::build_asc(object, core, channels.min(15) as u8, None)
            };
            (Codec::Aac, asc)
        }
        other => (Codec::Unknown(other.to_string()), p),
    }
}

/// A `vpcC` record from Matroska's VP9 `CodecPrivate` (a list of id, length, value triples).
fn vpcc_from_private(private: &[u8]) -> Vec<u8> {
    if private.is_empty() {
        return vec![];
    }
    let (mut profile, mut level, mut depth, mut chroma) = (0u8, 10u8, 8u8, 1u8);
    let mut any = false;
    let mut p = 0;
    while p + 2 <= private.len() {
        let (idn, l) = (private[p], private[p + 1] as usize);
        let Some(v) = private.get(p + 2..p + 2 + l) else { break };
        if l == 1 {
            any = true;
            match idn {
                1 => profile = v[0],
                2 => level = v[0],
                3 => depth = v[0],
                4 => chroma = v[0],
                _ => {}
            }
        }
        p += 2 + l;
    }
    if !any {
        return vec![];
    }
    let mut out = vec![1, 0, 0, 0, profile, level, (depth << 4) | ((chroma & 7) << 1), 2, 2, 2];
    out.extend_from_slice(&[0, 0]);
    out
}

/// An ISO 8601 date from nanoseconds since 2001-01-01.
fn iso_date(ns: i64) -> String {
    let secs = ns.div_euclid(1_000_000_000) + 978_307_200;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    // civil date from days since 1970-01-01
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60)
}

impl Demuxer for MkvDemuxer {
    fn format(&self) -> Format {
        self.format
    }

    fn tracks(&self) -> &[Track] {
        &self.infos
    }

    fn duration_ns(&self) -> Option<i64> {
        self.duration_ticks.map(|t| self.tb.to_ns(t))
    }

    fn select(&mut self, tracks: &[usize]) {
        for (i, t) in self.tracks.iter_mut().enumerate() {
            t.selected = tracks.contains(&i);
        }
        self.out.retain(|p| tracks.contains(&p.track));
    }

    fn read(&mut self) -> Result<Option<Packet>> {
        loop {
            if let Some(mut p) = self.out.pop_front() {
                if let Some(t) = self.tracks.get(p.track).filter(|t| t.exact_rate > 0) {
                    (p.pts, p.dts, p.duration) =
                        (self.out_time(t, p.pts), self.out_time(t, p.dts), self.out_len(t, p.duration));
                }
                return Ok(Some(p));
            }
            if self.done {
                return Ok(None);
            }
            match self.next_block(Scan::Read)? {
                Some(b) => self.emit(b),
                None => {
                    self.done = true;
                    self.flush_stages();
                }
            }
        }
    }

    fn seek(&mut self, track: usize, ts: i64, mode: SeekMode) -> Result<i64> {
        let t = self.tracks.get(track).ok_or_else(|| invalid("no such track"))?;
        let ts = self.in_time(t, ts);
        let (number, delay, video) = (t.number, t.delay, t.video);
        let roll = if t.t.kind == TrackKind::Audio { t.preroll } else { 0 };
        let target = ts.saturating_add(delay).saturating_sub(roll);
        if self.cues.is_empty() && !self.index_built {
            self.build_index()?;
        }
        let mut attempt = 0;
        loop {
            let mut pool: Vec<Cue> = self.cues.iter().filter(|c| c.track == number).copied().collect();
            if pool.is_empty() {
                pool = self.cues.clone();
            }
            let mut i = pool.partition_point(|c| c.time <= target).saturating_sub(1);
            let mut found = None;
            if !pool.is_empty() {
                loop {
                    if let Some(b) = self.scan_sync(Some(pool[i]), number, video, target, mode)? {
                        found = Some(b);
                        break;
                    }
                    if i == 0 {
                        break;
                    }
                    i -= 1;
                }
            }
            if found.is_none() {
                // before the first sync sample the index knows: take the first one in the file
                found = self.scan_sync(None, number, video, i64::MIN, SeekMode::SyncAfter)?;
            }
            match found {
                Some(b) => {
                    self.out.clear();
                    self.done = false;
                    for t in &mut self.tracks {
                        t.stage.reset();
                        t.last_pts = None;
                        if let Some(v) = t.vorbis.as_mut() {
                            v.reset();
                        }
                    }
                    self.set_resume(b.resume);
                    return Ok(self.out_time(&self.tracks[track], b.time.saturating_sub(delay)));
                }
                None if attempt == 0 && !self.index_built => {
                    attempt += 1;
                    self.build_index()?;
                }
                None => return Err(invalid("no sync sample to seek to")),
            }
        }
    }

    fn metadata(&self) -> Metadata {
        self.meta.clone()
    }

    fn warnings(&self) -> Vec<String> {
        self.warnings.clone()
    }
}
